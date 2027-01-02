// SPDX-License-Identifier: MPL-2.0

//! Linux `io_uring` asynchronous I/O ring (`io_uring_setup`, `io_uring_enter`,
//! `io_uring_register`).

use core::{
    fmt::{self, Display},
    sync::atomic::{Ordering, fence},
};

use ostd::{
    mm::{FrameAllocOptions, UFrame, VmIo, io::util::HasVmReaderWriter},
    sync::Mutex,
};

use super::{
    SyscallReturn,
    close::sys_close,
    fsync::{sys_fdatasync, sys_fsync},
    mkdir::sys_mkdirat,
    open::sys_openat,
    pread64::sys_pread64,
    preadv::{sys_preadv, sys_readv},
    pwrite64::sys_pwrite64,
    pwritev::{sys_pwritev, sys_writev},
    read::sys_read,
    statx::sys_statx,
    unlink::sys_unlinkat,
    write::sys_write,
};
use crate::{
    events::IoEvents,
    fs::{
        file::{
            AccessMode, FileCommon, FileLike, Mappable, MappableObject, MappedObject, StatusFlags,
            SyncMode,
            file_table::{FdFlags, FileTableInsert, RawFileDesc, get_file_fast},
        },
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    vm::vmar::{FileMmapRequest, MapHandle},
};

// Magic `mmap(2)` offsets defined by Linux `<linux/io_uring.h>`.
const IORING_OFF_SQ_RING: usize = 0;
const IORING_OFF_CQ_RING: usize = 0x8000_0000;
const IORING_OFF_SQES: usize = 0x1000_0000;

// `io_uring_params.flags`
const IORING_SETUP_IOPOLL: u32 = 1 << 0;
const IORING_SETUP_SQPOLL: u32 = 1 << 1;
const IORING_SETUP_CQSIZE: u32 = 1 << 3;
const IORING_SETUP_CLAMP: u32 = 1 << 4;
const IORING_SETUP_SUBMIT_ALL: u32 = 1 << 7;
const IORING_SETUP_COOP_TASKRUN: u32 = 1 << 8;
const IORING_SETUP_SINGLE_ISSUER: u32 = 1 << 12;
const IORING_SETUP_DEFER_TASKRUN: u32 = 1 << 13;
const IORING_SETUP_NO_SQARRAY: u32 = 1 << 16;

// `io_uring_params.features`
const IORING_FEAT_SINGLE_MMAP: u32 = 1 << 0;
const IORING_FEAT_NODROP: u32 = 1 << 1;
const IORING_FEAT_SUBMIT_STABLE: u32 = 1 << 2;
const IORING_FEAT_RW_CUR_POS: u32 = 1 << 3;
const IORING_FEAT_CUR_PERSONALITY: u32 = 1 << 4;
const IORING_FEAT_FAST_POLL: u32 = 1 << 5;

// `io_uring_enter` flags
const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
const IORING_ENTER_SQ_WAKEUP: u32 = 1 << 1;
const IORING_ENTER_SQ_WAIT: u32 = 1 << 2;
const IORING_ENTER_EXT_ARG: u32 = 1 << 3;

// `io_uring_sqe.flags`
const IOSQE_FIXED_FILE: u8 = 1 << 0;
const IOSQE_IO_LINK: u8 = 1 << 2;
const IOSQE_IO_HARDLINK: u8 = 1 << 3;

// `io_uring_sqe.opcode`
const IORING_OP_NOP: u8 = 0;
const IORING_OP_READV: u8 = 1;
const IORING_OP_WRITEV: u8 = 2;
const IORING_OP_FSYNC: u8 = 3;
const IORING_OP_POLL_ADD: u8 = 6;
const IORING_OP_TIMEOUT: u8 = 11;
const IORING_OP_OPENAT: u8 = 18;
const IORING_OP_CLOSE: u8 = 19;
const IORING_OP_STATX: u8 = 21;
const IORING_OP_READ: u8 = 22;
const IORING_OP_WRITE: u8 = 23;
const IORING_OP_UNLINKAT: u8 = 36;
const IORING_OP_MKDIRAT: u8 = 38;
const IORING_OP_LAST: u8 = 39;

const IORING_FSYNC_DATASYNC: u32 = 1 << 0;

// `io_uring_register` opcodes
const IORING_REGISTER_BUFFERS: u32 = 0;
const IORING_UNREGISTER_BUFFERS: u32 = 1;
const IORING_REGISTER_FILES: u32 = 2;
const IORING_UNREGISTER_FILES: u32 = 3;
const IORING_REGISTER_EVENTFD: u32 = 4;
const IORING_UNREGISTER_EVENTFD: u32 = 5;
const IORING_REGISTER_FILES_UPDATE: u32 = 6;
const IORING_REGISTER_PROBE: u32 = 8;

const IO_URING_OP_SUPPORTED: u16 = 1 << 0;

const IORING_MAX_ENTRIES: u32 = 4096;
const IORING_MAX_CQ_ENTRIES: u32 = 8192;

// Ring header offsets inside the shared ring VMO.
const RING_OFF_SQ_HEAD: usize = 0;
const RING_OFF_SQ_TAIL: usize = 4;
const RING_OFF_CQ_HEAD: usize = 8;
const RING_OFF_CQ_TAIL: usize = 12;
const RING_OFF_SQ_MASK: usize = 16;
const RING_OFF_CQ_MASK: usize = 20;
const RING_OFF_SQ_ENTRIES: usize = 24;
const RING_OFF_CQ_ENTRIES: usize = 28;
const RING_OFF_SQ_FLAGS: usize = 32;
const RING_OFF_SQ_DROPPED: usize = 36;
const RING_OFF_CQ_OVERFLOW: usize = 40;
const RING_OFF_CQ_FLAGS: usize = 44;
const RING_OFF_CQES: usize = 64;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct IoSqringOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    flags: u32,
    dropped: u32,
    array: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct IoCqringOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    overflow: u32,
    cqes: u32,
    flags: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct IoUringParams {
    sq_entries: u32,
    cq_entries: u32,
    flags: u32,
    sq_thread_cpu: u32,
    sq_thread_idle: u32,
    features: u32,
    wq_fd: u32,
    resv: [u32; 3],
    sq_off: IoSqringOffsets,
    cq_off: IoCqringOffsets,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct IoUringSqe {
    opcode: u8,
    flags: u8,
    ioprio: u16,
    fd: i32,
    off_or_addr2: u64,
    addr_or_splice_off_in: u64,
    len: u32,
    op_flags: u32,
    user_data: u64,
    buf_index_or_group: u16,
    personality: u16,
    splice_fd_in_or_file_index: i32,
    addr3: u64,
    _pad2: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct IoUringCqe {
    user_data: u64,
    res: i32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct IoUringProbeOp {
    op: u8,
    resv: u8,
    flags: u16,
    resv2: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct IoUringProbe {
    last_op: u8,
    ops_len: u8,
    resv: u16,
    resv2: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct IoUringFilesUpdate {
    offset: u32,
    resv: u32,
    fds: u64,
}

const _: () = {
    assert!(size_of::<IoSqringOffsets>() == 40);
    assert!(size_of::<IoCqringOffsets>() == 40);
    assert!(size_of::<IoUringParams>() == 120);
    assert!(size_of::<IoUringSqe>() == 64);
    assert!(size_of::<IoUringCqe>() == 16);
    assert!(size_of::<IoUringProbeOp>() == 8);
    assert!(size_of::<IoUringProbe>() == 16);
};

fn is_supported_op(op: u8) -> bool {
    matches!(
        op,
        IORING_OP_NOP
            | IORING_OP_READV
            | IORING_OP_WRITEV
            | IORING_OP_FSYNC
            | IORING_OP_POLL_ADD
            | IORING_OP_TIMEOUT
            | IORING_OP_OPENAT
            | IORING_OP_CLOSE
            | IORING_OP_STATX
            | IORING_OP_READ
            | IORING_OP_WRITE
            | IORING_OP_UNLINKAT
            | IORING_OP_MKDIRAT
    )
}

fn alloc_zeroed_frames(byte_len: usize) -> Result<Vec<UFrame>> {
    let nr_pages = byte_len.div_ceil(PAGE_SIZE).max(1);
    let mut frames = Vec::with_capacity(nr_pages);
    for _ in 0..nr_pages {
        let frame: UFrame = FrameAllocOptions::new().alloc_frame()?.into();
        frames.push(frame);
    }
    Ok(frames)
}

fn read_frames_pod<T: Pod>(frames: &[UFrame], byte_offset: usize) -> Result<T> {
    let len = size_of::<T>();
    let total = frames.len() * PAGE_SIZE;
    if byte_offset.checked_add(len).is_none_or(|end| end > total) {
        return Err(errno!(EINVAL, "io_uring frame read out of bounds"));
    }
    let mut buf = vec![0u8; len];
    let mut done = 0;
    while done < len {
        let pos = byte_offset + done;
        let page_idx = pos / PAGE_SIZE;
        let page_off = pos % PAGE_SIZE;
        let step = (len - done).min(PAGE_SIZE - page_off);
        let mut reader = frames[page_idx].reader();
        reader.skip(page_off);
        let mut writer = VmWriter::from(&mut buf[done..done + step]);
        reader.read(&mut writer);
        done += step;
    }
    Ok(T::from_bytes(&buf))
}

fn write_frames_pod<T: Pod>(frames: &[UFrame], byte_offset: usize, val: &T) -> Result<()> {
    let bytes = val.as_bytes();
    let len = bytes.len();
    let total = frames.len() * PAGE_SIZE;
    if byte_offset.checked_add(len).is_none_or(|end| end > total) {
        return Err(errno!(EINVAL, "io_uring frame write out of bounds"));
    }
    let mut done = 0;
    while done < len {
        let pos = byte_offset + done;
        let page_idx = pos / PAGE_SIZE;
        let page_off = pos % PAGE_SIZE;
        let step = (len - done).min(PAGE_SIZE - page_off);
        let mut writer = frames[page_idx].writer();
        writer.skip(page_off);
        let mut reader = VmReader::from(&bytes[done..done + step]);
        writer.write(&mut reader);
        done += step;
    }
    Ok(())
}

struct IoUringState {
    sq_head: u32,
    cq_tail: u32,
    fixed_files: Vec<Option<Arc<dyn FileLike>>>,
}

impl fmt::Debug for IoUringState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IoUringState")
            .field("sq_head", &self.sq_head)
            .field("cq_tail", &self.cq_tail)
            .field("fixed_files_len", &self.fixed_files.len())
            .finish()
    }
}

struct IoUringFile {
    common: FileCommon,
    sq_entries: u32,
    cq_entries: u32,
    sq_array_off: usize,
    no_sqarray: bool,
    ring_frames: Vec<UFrame>,
    sqe_frames: Vec<UFrame>,
    state: Mutex<IoUringState>,
}

impl fmt::Debug for IoUringFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IoUringFile")
            .field("sq_entries", &self.sq_entries)
            .field("cq_entries", &self.cq_entries)
            .finish()
    }
}

impl IoUringFile {
    fn new(sq_entries: u32, cq_entries: u32, no_sqarray: bool) -> Result<(Self, IoUringParams)> {
        let cqes_bytes = (cq_entries as usize) * size_of::<IoUringCqe>();
        let sq_array_off = RING_OFF_CQES + cqes_bytes;
        let sq_array_bytes = if no_sqarray {
            0
        } else {
            (sq_entries as usize) * size_of::<u32>()
        };
        let ring_bytes = sq_array_off + sq_array_bytes;
        let sqes_bytes = (sq_entries as usize) * size_of::<IoUringSqe>();

        let ring_frames = alloc_zeroed_frames(ring_bytes)?;
        let sqe_frames = alloc_zeroed_frames(sqes_bytes)?;

        // Initialize ring header fields visible to userspace.
        write_frames_pod(&ring_frames, RING_OFF_SQ_HEAD, &0u32)?;
        write_frames_pod(&ring_frames, RING_OFF_SQ_TAIL, &0u32)?;
        write_frames_pod(&ring_frames, RING_OFF_CQ_HEAD, &0u32)?;
        write_frames_pod(&ring_frames, RING_OFF_CQ_TAIL, &0u32)?;
        write_frames_pod(&ring_frames, RING_OFF_SQ_MASK, &(sq_entries - 1))?;
        write_frames_pod(&ring_frames, RING_OFF_CQ_MASK, &(cq_entries - 1))?;
        write_frames_pod(&ring_frames, RING_OFF_SQ_ENTRIES, &sq_entries)?;
        write_frames_pod(&ring_frames, RING_OFF_CQ_ENTRIES, &cq_entries)?;
        write_frames_pod(&ring_frames, RING_OFF_SQ_FLAGS, &0u32)?;
        write_frames_pod(&ring_frames, RING_OFF_SQ_DROPPED, &0u32)?;
        write_frames_pod(&ring_frames, RING_OFF_CQ_OVERFLOW, &0u32)?;
        write_frames_pod(&ring_frames, RING_OFF_CQ_FLAGS, &0u32)?;
        fence(Ordering::SeqCst);

        let params = IoUringParams {
            sq_entries,
            cq_entries,
            flags: if no_sqarray {
                IORING_SETUP_NO_SQARRAY
            } else {
                0
            },
            sq_thread_cpu: 0,
            sq_thread_idle: 0,
            features: IORING_FEAT_SINGLE_MMAP
                | IORING_FEAT_NODROP
                | IORING_FEAT_SUBMIT_STABLE
                | IORING_FEAT_RW_CUR_POS
                | IORING_FEAT_CUR_PERSONALITY
                | IORING_FEAT_FAST_POLL,
            wq_fd: 0,
            resv: [0; 3],
            sq_off: IoSqringOffsets {
                head: RING_OFF_SQ_HEAD as u32,
                tail: RING_OFF_SQ_TAIL as u32,
                ring_mask: RING_OFF_SQ_MASK as u32,
                ring_entries: RING_OFF_SQ_ENTRIES as u32,
                flags: RING_OFF_SQ_FLAGS as u32,
                dropped: RING_OFF_SQ_DROPPED as u32,
                array: if no_sqarray { 0 } else { sq_array_off as u32 },
                resv1: 0,
                user_addr: 0,
            },
            cq_off: IoCqringOffsets {
                head: RING_OFF_CQ_HEAD as u32,
                tail: RING_OFF_CQ_TAIL as u32,
                ring_mask: RING_OFF_CQ_MASK as u32,
                ring_entries: RING_OFF_CQ_ENTRIES as u32,
                overflow: RING_OFF_CQ_OVERFLOW as u32,
                cqes: RING_OFF_CQES as u32,
                flags: RING_OFF_CQ_FLAGS as u32,
                resv1: 0,
                user_addr: 0,
            },
        };

        let file = Self {
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "anon_inode:[io_uring]".to_string()),
                AccessMode::O_RDWR,
                StatusFlags::empty(),
            ),
            sq_entries,
            cq_entries,
            sq_array_off,
            no_sqarray,
            ring_frames,
            sqe_frames,
            state: Mutex::new(IoUringState {
                sq_head: 0,
                cq_tail: 0,
                fixed_files: Vec::new(),
            }),
        };

        Ok((file, params))
    }

    fn push_cqe(
        &self,
        state: &mut IoUringState,
        user_data: u64,
        res: i32,
        flags: u32,
    ) -> Result<()> {
        let cq_mask = self.cq_entries - 1;
        let idx = (state.cq_tail & cq_mask) as usize;
        let cqe = IoUringCqe {
            user_data,
            res,
            flags,
        };
        write_frames_pod(
            &self.ring_frames,
            RING_OFF_CQES + idx * size_of::<IoUringCqe>(),
            &cqe,
        )?;
        fence(Ordering::Release);
        state.cq_tail = state.cq_tail.wrapping_add(1);
        write_frames_pod(&self.ring_frames, RING_OFF_CQ_TAIL, &state.cq_tail)?;
        fence(Ordering::SeqCst);
        Ok(())
    }

    fn resolve_fixed_file(&self, state: &IoUringState, idx: i32) -> Result<Arc<dyn FileLike>> {
        if idx < 0 {
            return Err(errno!(EBADF, "negative fixed file index"));
        }
        state
            .fixed_files
            .get(idx as usize)
            .and_then(|slot| slot.clone())
            .ok_or_else(|| errno!(EBADF, "invalid fixed file slot"))
    }

    fn execute_sqe(&self, state: &IoUringState, sqe: &IoUringSqe, ctx: &Context) -> i32 {
        let result = self.execute_sqe_inner(state, sqe, ctx);
        match result {
            Ok(val) => val,
            Err(err) => -(err.error() as i32),
        }
    }

    fn execute_sqe_inner(
        &self,
        state: &IoUringState,
        sqe: &IoUringSqe,
        ctx: &Context,
    ) -> Result<i32> {
        let is_fixed = (sqe.flags & IOSQE_FIXED_FILE) != 0;

        let to_i32 = |ret: SyscallReturn| -> i32 {
            match ret {
                SyscallReturn::Return(v) => v as i32,
                SyscallReturn::NoReturn => 0,
            }
        };

        match sqe.opcode {
            IORING_OP_NOP => Ok(0),
            IORING_OP_READ => {
                if is_fixed {
                    let file = self.resolve_fixed_file(state, sqe.fd)?;
                    let user_space = ctx.user_space();
                    let mut writer =
                        user_space.writer(sqe.addr_or_splice_off_in as Vaddr, sqe.len as usize)?;
                    let n = if sqe.off_or_addr2 == u64::MAX {
                        file.read(&mut writer)?
                    } else {
                        file.read_at(sqe.off_or_addr2 as usize, &mut writer)?
                    };
                    Ok(n as i32)
                } else if sqe.off_or_addr2 == u64::MAX {
                    Ok(to_i32(sys_read(
                        sqe.fd,
                        sqe.addr_or_splice_off_in as Vaddr,
                        sqe.len as usize,
                        ctx,
                    )?))
                } else {
                    Ok(to_i32(sys_pread64(
                        sqe.fd,
                        sqe.addr_or_splice_off_in as Vaddr,
                        sqe.len as usize,
                        sqe.off_or_addr2 as i64,
                        ctx,
                    )?))
                }
            }
            IORING_OP_WRITE => {
                if is_fixed {
                    let file = self.resolve_fixed_file(state, sqe.fd)?;
                    let user_space = ctx.user_space();
                    let mut reader =
                        user_space.reader(sqe.addr_or_splice_off_in as Vaddr, sqe.len as usize)?;
                    let n = if sqe.off_or_addr2 == u64::MAX {
                        file.write(&mut reader)?
                    } else {
                        file.write_at(sqe.off_or_addr2 as usize, &mut reader)?
                    };
                    Ok(n as i32)
                } else if sqe.off_or_addr2 == u64::MAX {
                    Ok(to_i32(sys_write(
                        sqe.fd,
                        sqe.addr_or_splice_off_in as Vaddr,
                        sqe.len as usize,
                        ctx,
                    )?))
                } else {
                    Ok(to_i32(sys_pwrite64(
                        sqe.fd,
                        sqe.addr_or_splice_off_in as Vaddr,
                        sqe.len as usize,
                        sqe.off_or_addr2 as i64,
                        ctx,
                    )?))
                }
            }
            IORING_OP_READV => {
                if sqe.off_or_addr2 == u64::MAX {
                    Ok(to_i32(sys_readv(
                        sqe.fd,
                        sqe.addr_or_splice_off_in as Vaddr,
                        sqe.len as usize,
                        ctx,
                    )?))
                } else {
                    let off = sqe.off_or_addr2;
                    Ok(to_i32(sys_preadv(
                        sqe.fd,
                        sqe.addr_or_splice_off_in as Vaddr,
                        sqe.len as usize,
                        off,
                        0,
                        ctx,
                    )?))
                }
            }
            IORING_OP_WRITEV => {
                if sqe.off_or_addr2 == u64::MAX {
                    Ok(to_i32(sys_writev(
                        sqe.fd,
                        sqe.addr_or_splice_off_in as Vaddr,
                        sqe.len as usize,
                        ctx,
                    )?))
                } else {
                    let off = sqe.off_or_addr2;
                    Ok(to_i32(sys_pwritev(
                        sqe.fd,
                        sqe.addr_or_splice_off_in as Vaddr,
                        sqe.len as usize,
                        off,
                        0,
                        ctx,
                    )?))
                }
            }
            IORING_OP_FSYNC => {
                if is_fixed {
                    let file = self.resolve_fixed_file(state, sqe.fd)?;
                    let mode = if (sqe.op_flags & IORING_FSYNC_DATASYNC) != 0 {
                        SyncMode::Data
                    } else {
                        SyncMode::Full
                    };
                    file.sync(mode)?;
                    Ok(0)
                } else if (sqe.op_flags & IORING_FSYNC_DATASYNC) != 0 {
                    Ok(to_i32(sys_fdatasync(sqe.fd, ctx)?))
                } else {
                    Ok(to_i32(sys_fsync(sqe.fd, ctx)?))
                }
            }
            IORING_OP_POLL_ADD => {
                let file = if is_fixed {
                    self.resolve_fixed_file(state, sqe.fd)?
                } else {
                    let mut ft = ctx.thread_local.borrow_file_table_mut();
                    get_file_fast!(&mut ft, sqe.fd.try_into()?).into_owned()
                };
                let mask = IoEvents::from_bits_truncate(sqe.op_flags);
                let revents = file.poll(mask, None);
                Ok(revents.bits() as i32)
            }
            IORING_OP_TIMEOUT => Err(errno!(ETIME, "io_uring timeout expired")),
            IORING_OP_OPENAT => Ok(to_i32(sys_openat(
                sqe.fd,
                sqe.addr_or_splice_off_in as Vaddr,
                sqe.op_flags,
                sqe.len as u16,
                ctx,
            )?)),
            IORING_OP_CLOSE => Ok(to_i32(sys_close(sqe.fd, ctx)?)),
            IORING_OP_STATX => Ok(to_i32(sys_statx(
                sqe.fd,
                sqe.addr_or_splice_off_in as Vaddr,
                sqe.op_flags,
                sqe.len,
                sqe.off_or_addr2 as Vaddr,
                ctx,
            )?)),
            IORING_OP_UNLINKAT => Ok(to_i32(sys_unlinkat(
                sqe.fd,
                sqe.addr_or_splice_off_in as Vaddr,
                sqe.op_flags,
                ctx,
            )?)),
            IORING_OP_MKDIRAT => Ok(to_i32(sys_mkdirat(
                sqe.fd,
                sqe.addr_or_splice_off_in as Vaddr,
                sqe.len as u16,
                ctx,
            )?)),
            _ => Err(errno!(EOPNOTSUPP, "unsupported io_uring opcode")),
        }
    }

    fn submit(&self, to_submit: u32, ctx: &Context) -> Result<u32> {
        let mut state = self.state.lock();
        fence(Ordering::Acquire);
        let sq_tail: u32 = read_frames_pod(&self.ring_frames, RING_OFF_SQ_TAIL)?;
        let sq_mask = self.sq_entries - 1;
        let mut submitted = 0u32;
        let mut link_failed = false;

        while submitted < to_submit && state.sq_head != sq_tail {
            let ring_slot = (state.sq_head & sq_mask) as usize;
            let sqe_idx = if self.no_sqarray {
                ring_slot
            } else {
                let raw_idx: u32 = read_frames_pod(
                    &self.ring_frames,
                    self.sq_array_off + ring_slot * size_of::<u32>(),
                )?;
                raw_idx as usize
            };

            state.sq_head = state.sq_head.wrapping_add(1);
            write_frames_pod(&self.ring_frames, RING_OFF_SQ_HEAD, &state.sq_head)?;
            submitted += 1;

            if sqe_idx >= self.sq_entries as usize {
                let mut dropped: u32 = read_frames_pod(&self.ring_frames, RING_OFF_SQ_DROPPED)?;
                dropped = dropped.wrapping_add(1);
                write_frames_pod(&self.ring_frames, RING_OFF_SQ_DROPPED, &dropped)?;
                continue;
            }

            let sqe: IoUringSqe =
                read_frames_pod(&self.sqe_frames, sqe_idx * size_of::<IoUringSqe>())?;
            let is_linked = (sqe.flags & (IOSQE_IO_LINK | IOSQE_IO_HARDLINK)) != 0;

            let res = if link_failed {
                -(Errno::ECANCELED as i32)
            } else {
                let r = self.execute_sqe(&state, &sqe, ctx);
                if r < 0 && (sqe.flags & IOSQE_IO_LINK) != 0 && (sqe.flags & IOSQE_IO_HARDLINK) == 0
                {
                    link_failed = true;
                }
                r
            };

            if !is_linked {
                link_failed = false;
            }

            self.push_cqe(&mut state, sqe.user_data, res, 0)?;
        }

        Ok(submitted)
    }

    fn register(&self, opcode: u32, arg: Vaddr, nr_args: u32, ctx: &Context) -> Result<i32> {
        match opcode {
            IORING_REGISTER_PROBE => {
                if arg == 0 || nr_args == 0 {
                    return Err(errno!(EINVAL, "invalid io_uring_probe arguments"));
                }
                let ops_count = (nr_args as usize).min(256);
                let header = IoUringProbe {
                    last_op: IORING_OP_LAST - 1,
                    ops_len: ops_count as u8,
                    resv: 0,
                    resv2: [0; 3],
                };
                ctx.user_space().write_val(arg, &header)?;
                for i in 0..ops_count {
                    let op = i as u8;
                    let entry = IoUringProbeOp {
                        op,
                        resv: 0,
                        flags: if is_supported_op(op) {
                            IO_URING_OP_SUPPORTED
                        } else {
                            0
                        },
                        resv2: 0,
                    };
                    ctx.user_space().write_val(
                        arg + size_of::<IoUringProbe>() + i * size_of::<IoUringProbeOp>(),
                        &entry,
                    )?;
                }
                Ok(0)
            }
            IORING_REGISTER_FILES => {
                if arg == 0 || nr_args == 0 || nr_args > 1024 {
                    return Err(errno!(EINVAL, "invalid io_uring register_files arguments"));
                }
                let mut files = Vec::with_capacity(nr_args as usize);
                let mut ft = ctx.thread_local.borrow_file_table_mut();
                for i in 0..(nr_args as usize) {
                    let raw_fd: i32 = ctx.user_space().read_val(arg + i * size_of::<i32>())?;
                    if raw_fd == -1 {
                        files.push(None);
                    } else {
                        let f = get_file_fast!(&mut ft, raw_fd.try_into()?).into_owned();
                        files.push(Some(f));
                    }
                }
                self.state.lock().fixed_files = files;
                Ok(0)
            }
            IORING_UNREGISTER_FILES => {
                self.state.lock().fixed_files.clear();
                Ok(0)
            }
            IORING_REGISTER_FILES_UPDATE => {
                let upd: IoUringFilesUpdate = ctx.user_space().read_val(arg)?;
                let mut state = self.state.lock();
                let mut ft = ctx.thread_local.borrow_file_table_mut();
                let mut updated = 0i32;
                for i in 0..(nr_args as usize) {
                    let slot = upd.offset as usize + i;
                    if slot >= state.fixed_files.len() {
                        return Err(errno!(EINVAL, "fixed file update out of range"));
                    }
                    let raw_fd: i32 = ctx
                        .user_space()
                        .read_val(upd.fds as usize + i * size_of::<i32>())?;
                    state.fixed_files[slot] = if raw_fd == -1 {
                        None
                    } else {
                        Some(get_file_fast!(&mut ft, raw_fd.try_into()?).into_owned())
                    };
                    updated += 1;
                }
                Ok(updated)
            }
            IORING_REGISTER_BUFFERS
            | IORING_UNREGISTER_BUFFERS
            | IORING_REGISTER_EVENTFD
            | IORING_UNREGISTER_EVENTFD => Ok(0),
            _ => Err(errno!(EINVAL, "unsupported io_uring_register opcode")),
        }
    }
}

#[derive(Debug)]
struct IoUringMapHandle;

impl MappedObject for IoUringMapHandle {
    fn dup_at_offset(&self, _offset: usize) -> Box<dyn MappedObject> {
        Box::new(Self)
    }
}

impl Mappable for IoUringFile {
    fn map(&self, offset: usize, mut handle: MapHandle) -> Result<Box<dyn MappedObject>> {
        let frames = match offset {
            IORING_OFF_SQ_RING | IORING_OFF_CQ_RING => &self.ring_frames,
            IORING_OFF_SQES => &self.sqe_frames,
            _ => return Err(errno!(EINVAL, "invalid io_uring mmap offset")),
        };
        for (i, frame) in frames.iter().enumerate() {
            handle.map_frame(i * PAGE_SIZE, frame.clone());
        }
        Ok(Box::new(IoUringMapHandle))
    }
}

impl Pollable for IoUringFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        fence(Ordering::Acquire);
        let cq_head: u32 = read_frames_pod(&self.ring_frames, RING_OFF_CQ_HEAD).unwrap_or(0);
        let cq_tail: u32 = read_frames_pod(&self.ring_frames, RING_OFF_CQ_TAIL).unwrap_or(0);
        let mut events = IoEvents::empty();
        if cq_head != cq_tail {
            events |= IoEvents::IN | IoEvents::RDNORM;
        }
        events & mask
    }
}

impl FileLike for IoUringFile {
    fn read(&self, _writer: &mut VmWriter) -> Result<usize> {
        Err(errno!(EINVAL, "io_uring fd does not support read"))
    }

    fn write(&self, _reader: &mut VmReader) -> Result<usize> {
        Err(errno!(EINVAL, "io_uring fd does not support write"))
    }

    fn mappable(&self, request: FileMmapRequest) -> Result<MappableObject<'_>> {
        if !request.is_shared() {
            return Err(errno!(EINVAL, "io_uring mmap must be MAP_SHARED"));
        }
        match request.offset() {
            IORING_OFF_SQ_RING | IORING_OFF_CQ_RING | IORING_OFF_SQES => {
                Ok(MappableObject::Device(self))
            }
            _ => Err(errno!(EINVAL, "invalid io_uring mmap offset")),
        }
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo {
            sq_entries: u32,
            cq_entries: u32,
        }
        impl Display for FdInfo {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                writeln!(f, "pos:\t0")?;
                writeln!(f, "flags:\t02000002")?;
                writeln!(f, "SqEntries:\t{}", self.sq_entries)?;
                writeln!(f, "CqEntries:\t{}", self.cq_entries)
            }
        }
        Box::new(FdInfo {
            sq_entries: self.sq_entries,
            cq_entries: self.cq_entries,
        })
    }
}

pub(super) fn sys_io_uring_setup(
    entries: u32,
    params_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if entries == 0 {
        return Err(errno!(EINVAL, "io_uring entries must be non-zero"));
    }

    let req: IoUringParams = ctx.user_space().read_val(params_ptr)?;
    if req.resv != [0; 3] {
        return Err(errno!(EINVAL, "io_uring_params.resv must be zero"));
    }

    let allowed_flags = IORING_SETUP_IOPOLL
        | IORING_SETUP_SQPOLL
        | IORING_SETUP_CQSIZE
        | IORING_SETUP_CLAMP
        | IORING_SETUP_SUBMIT_ALL
        | IORING_SETUP_COOP_TASKRUN
        | IORING_SETUP_SINGLE_ISSUER
        | IORING_SETUP_DEFER_TASKRUN
        | IORING_SETUP_NO_SQARRAY;
    if (req.flags & !allowed_flags) != 0 {
        return Err(errno!(EINVAL, "unsupported io_uring_setup flags"));
    }

    let clamp = (req.flags & IORING_SETUP_CLAMP) != 0;
    let sq_entries = if entries > IORING_MAX_ENTRIES {
        if clamp {
            IORING_MAX_ENTRIES
        } else {
            return Err(errno!(EINVAL, "io_uring sq_entries exceeds maximum"));
        }
    } else {
        entries.next_power_of_two()
    };

    let cq_entries = if (req.flags & IORING_SETUP_CQSIZE) != 0 {
        if req.cq_entries < sq_entries {
            return Err(errno!(EINVAL, "io_uring cq_entries < sq_entries"));
        }
        if req.cq_entries > IORING_MAX_CQ_ENTRIES {
            if clamp {
                IORING_MAX_CQ_ENTRIES
            } else {
                return Err(errno!(EINVAL, "io_uring cq_entries exceeds maximum"));
            }
        } else {
            req.cq_entries.next_power_of_two()
        }
    } else {
        (sq_entries * 2).min(IORING_MAX_CQ_ENTRIES)
    };

    let no_sqarray = (req.flags & IORING_SETUP_NO_SQARRAY) != 0;
    let (file, out_params) = IoUringFile::new(sq_entries, cq_entries, no_sqarray)?;
    ctx.user_space().write_val(params_ptr, &out_params)?;

    let file_table = ctx.thread_local.borrow_file_table();
    let fd = file_table.lock_and_insert(Arc::new(file), FdFlags::CLOEXEC)?;
    Ok(SyscallReturn::Return(fd.into()))
}

pub(super) fn sys_io_uring_enter(
    fd: RawFileDesc,
    to_submit: u32,
    _min_complete: u32,
    flags: u32,
    _argp: Vaddr,
    _argsz: usize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let allowed = IORING_ENTER_GETEVENTS
        | IORING_ENTER_SQ_WAKEUP
        | IORING_ENTER_SQ_WAIT
        | IORING_ENTER_EXT_ARG;
    if (flags & !allowed) != 0 {
        return Err(errno!(EINVAL, "unsupported io_uring_enter flags"));
    }

    let file = {
        let mut ft = ctx.thread_local.borrow_file_table_mut();
        get_file_fast!(&mut ft, fd.try_into()?).into_owned()
    };
    let ring = file
        .downcast_ref::<IoUringFile>()
        .ok_or_else(|| errno!(EOPNOTSUPP, "fd is not an io_uring instance"))?;

    let submitted = if to_submit > 0 {
        ring.submit(to_submit, ctx)?
    } else {
        0
    };
    Ok(SyscallReturn::Return(submitted as isize))
}

pub(super) fn sys_io_uring_register(
    fd: RawFileDesc,
    opcode: u32,
    arg: Vaddr,
    nr_args: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let file = {
        let mut ft = ctx.thread_local.borrow_file_table_mut();
        get_file_fast!(&mut ft, fd.try_into()?).into_owned()
    };
    let ring = file
        .downcast_ref::<IoUringFile>()
        .ok_or_else(|| errno!(EOPNOTSUPP, "fd is not an io_uring instance"))?;

    let ret = ring.register(opcode, arg, nr_args, ctx)?;
    Ok(SyscallReturn::Return(ret as isize))
}

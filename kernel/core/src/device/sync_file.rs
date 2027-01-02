// SPDX-License-Identifier: MPL-2.0

//! Unified Linux `sync_file` VFS adapter over [`aster_sync::DmaFence`].
//!
//! Exposes a hardware-agnostic anonymous file descriptor supporting:
//! - True asynchronous `poll`/`epoll` readiness (`POLLIN` on signal via
//!   [`DmaFence::add_callback`] + [`Pollee`]),
//! - Cross-driver `SYNC_IOC_MERGE` (`0xc030_3e03`) across arbitrary timelines
//!   (GPU, VPU, NPU, DSP, G2D, DMA engines),
//! - Standard `SYNC_IOC_FILE_INFO` (`0xc038_3e04`) including per-leaf
//!   `struct sync_fence_info` reporting,
//! - Zero-copy fd passing across UNIX domain sockets (`SCM_RIGHTS`).

use core::fmt::{self, Display};

use aster_sync::DmaFence;
use ostd::{mm::VmIo, task::Task};

use crate::{
    context::current_userspace,
    events::IoEvents,
    fs::{
        file::{
            AccessMode, CreationFlags, FileCommon, FileLike, StatusFlags,
            file_table::{FdFlags, FileTableInsert},
        },
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::signal::{PollHandle, Pollable, Pollee},
    util::ioctl::RawIoctl,
};

// Linux UAPI `<linux/sync_file.h>`
const SYNC_IOC_MERGE: u32 = 0xc030_3e03;
const SYNC_IOC_FILE_INFO: u32 = 0xc038_3e04;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct SyncMergeData {
    name: [u8; 32],
    fd2: i32,
    fence: i32,
    flags: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct SyncFenceInfoUapi {
    obj_name: [u8; 32],
    driver_name: [u8; 32],
    status: i32,
    flags: u32,
    timestamp_ns: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct SyncFileInfoUapi {
    name: [u8; 32],
    status: i32,
    flags: u32,
    num_fences: u32,
    pad: u32,
    sync_fence_info: u64,
}

fn copy_cstr_fixed(dst: &mut [u8; 32], src: &str) {
    dst.fill(0);
    let bytes = src.as_bytes();
    let n = bytes.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&bytes[..n]);
}

fn parse_cstr_fixed(buf: &[u8; 32]) -> &str {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    core::str::from_utf8(&buf[..end]).unwrap_or("sync_file")
}

/// Computes `poll()` readiness for a fence with signalled state `is_signalled`.
///
/// Only reports `IoEvents::IN` when the caller asked for it (never claims
/// unrequested `IoEvents::OUT`, which would spin `epoll_wait`).
pub(crate) fn fence_readiness(mask: IoEvents, is_signalled: bool) -> IoEvents {
    if is_signalled {
        mask & IoEvents::IN
    } else {
        IoEvents::empty()
    }
}

/// Anonymous file descriptor representing one or more merged [`DmaFence`]s.
pub struct SyncFile {
    common: FileCommon,
    fence: Arc<DmaFence>,
    name: [u8; 32],
    pollee: Arc<Pollee>,
}

impl SyncFile {
    /// Wraps a [`DmaFence`] in a `SyncFile` using its timeline name.
    pub fn new(fence: Arc<DmaFence>) -> Arc<Self> {
        let mut name = [0u8; 32];
        copy_cstr_fixed(&mut name, fence.timeline_name());
        Self::new_with_fixed_name(fence, name)
    }

    /// Wraps a [`DmaFence`] in a `SyncFile` with an explicit display name.
    pub fn new_with_name(fence: Arc<DmaFence>, name_str: &str) -> Arc<Self> {
        let mut name = [0u8; 32];
        copy_cstr_fixed(&mut name, name_str);
        Self::new_with_fixed_name(fence, name)
    }

    fn new_with_fixed_name(fence: Arc<DmaFence>, name: [u8; 32]) -> Arc<Self> {
        let pollee = Arc::new(Pollee::new());
        if !fence.is_signalled() {
            let weak_pollee: Weak<Pollee> = Arc::downgrade(&pollee);
            fence.add_callback(move |_status| {
                if let Some(p) = weak_pollee.upgrade() {
                    p.notify(IoEvents::IN);
                }
            });
        }
        Arc::new(Self {
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "anon_inode:sync_file".to_string()),
                AccessMode::O_RDWR,
                StatusFlags::empty(),
            ),
            fence,
            name,
            pollee,
        })
    }

    /// Returns the underlying [`DmaFence`].
    pub fn fence(&self) -> Arc<DmaFence> {
        Arc::clone(&self.fence)
    }
}

impl Debug for SyncFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncFile")
            .field("name", &parse_cstr_fixed(&self.name))
            .field("fence", &self.fence)
            .finish()
    }
}

impl Pollable for SyncFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.pollee.poll_with(mask, poller, || {
            fence_readiness(mask, self.fence.is_signalled())
        })
    }
}

impl FileLike for SyncFile {
    fn read(&self, _writer: &mut VmWriter) -> Result<usize> {
        Ok(0)
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            SYNC_IOC_FILE_INFO => {
                let mut info: SyncFileInfoUapi = current_userspace!().read_val(raw_ioctl.arg())?;
                let leaves = self.fence.leaf_snapshots();
                info.name = self.name;
                info.status = self.fence.status();
                let caller_cap = info.num_fences as usize;
                let dst_ptr = info.sync_fence_info as usize;
                info.num_fences = leaves.len() as u32;

                if caller_cap > 0 && dst_ptr != 0 {
                    let count = caller_cap.min(leaves.len());
                    let entry_size = size_of::<SyncFenceInfoUapi>();
                    for (idx, leaf) in leaves.iter().take(count).enumerate() {
                        let mut entry = SyncFenceInfoUapi {
                            obj_name: [0u8; 32],
                            driver_name: [0u8; 32],
                            status: leaf.status,
                            flags: 0,
                            timestamp_ns: leaf.timestamp_ns,
                        };
                        copy_cstr_fixed(&mut entry.obj_name, &leaf.timeline_name);
                        copy_cstr_fixed(&mut entry.driver_name, leaf.driver_name);
                        current_userspace!().write_val(dst_ptr + idx * entry_size, &entry)?;
                    }
                }
                current_userspace!().write_val(raw_ioctl.arg(), &info)?;
                Ok(0)
            }
            SYNC_IOC_MERGE => {
                let mut req: SyncMergeData = current_userspace!().read_val(raw_ioctl.arg())?;
                let other_fence = import_fd(req.fd2)?;
                let merged_fence = DmaFence::merge(&self.fence, &other_fence);
                let merged_name = parse_cstr_fixed(&req.name);
                let merged_file = if merged_name.is_empty() {
                    Self::new(merged_fence)
                } else {
                    Self::new_with_name(merged_fence, merged_name)
                };

                let current_task =
                    Task::current().ok_or_else(|| errno!(EAGAIN, "no current task"))?;
                let thread_local = current_task
                    .as_thread_local()
                    .ok_or_else(|| errno!(EAGAIN, "no thread-local storage"))?;
                let file_table = thread_local.borrow_file_table();
                let fd = file_table.lock_and_insert(merged_file, FdFlags::CLOEXEC)?;
                req.fence = fd.into();
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            _ => Err(errno!(ENOTTY)),
        }
    }

    fn dump_proc_fdinfo(self: Arc<Self>, fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo {
            inner: Arc<SyncFile>,
            fd_flags: FdFlags,
        }

        impl Display for FdInfo {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut flags = self.inner.common.status_flags().bits()
                    | self.inner.common.access_mode() as u32;
                if self.fd_flags.contains(FdFlags::CLOEXEC) {
                    flags |= CreationFlags::O_CLOEXEC.bits();
                }
                writeln!(f, "pos:\t0")?;
                writeln!(f, "flags:\t0{:o}", flags)?;
                writeln!(f, "mnt_id:\t{}", AnonInodeFs::mount_node().id())?;
                writeln!(f, "ino:\t{}", AnonInodeFs::shared_inode().ino())?;
                writeln!(f, "sync_name:\t{}", parse_cstr_fixed(&self.inner.name))?;
                writeln!(f, "sync_status:\t{}", self.inner.fence.status())?;
                write!(f, "sync_pt:\t{}", self.inner.fence.seqno())
            }
        }

        Box::new(FdInfo {
            inner: self,
            fd_flags,
        })
    }
}

/// Creates a new [`SyncFile`] wrapping `fence`.
pub fn new_file(fence: Arc<DmaFence>) -> Arc<SyncFile> {
    SyncFile::new(fence)
}

/// Creates a new [`SyncFile`] wrapping `fence` with a custom name.
pub fn new_file_with_name(fence: Arc<DmaFence>, name: &str) -> Arc<SyncFile> {
    SyncFile::new_with_name(fence, name)
}

/// Installs `fence` as a new `SyncFile` descriptor in the current process.
pub(crate) fn export_fd(fence: Arc<DmaFence>, fd_flags: FdFlags) -> Result<i32> {
    let current_task = Task::current().ok_or_else(|| errno!(ESRCH, "no current task"))?;
    let thread_local = current_task
        .as_thread_local()
        .ok_or_else(|| errno!(ESRCH, "no thread-local storage"))?;
    let file_table = thread_local.borrow_file_table();
    let fd = file_table.lock_and_insert(SyncFile::new(fence), fd_flags)?;
    Ok(fd.into())
}

/// Installs `fence` as a new `SyncFile` descriptor (public API for external
/// Layer 2 component crates).
pub fn export_sync_fd(fence: Arc<DmaFence>, cloexec: bool) -> Result<i32> {
    let fd_flags = if cloexec {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    export_fd(fence, fd_flags)
}

/// Extracts the underlying [`DmaFence`] from a `SyncFile` file object.
pub(crate) fn lookup_file(file: &dyn FileLike) -> Option<Arc<DmaFence>> {
    file.downcast_ref::<SyncFile>().map(SyncFile::fence)
}

/// Resolves a userspace file descriptor into its underlying [`DmaFence`].
pub fn import_fd(fd: i32) -> Result<Arc<DmaFence>> {
    let current_task = Task::current().ok_or_else(|| errno!(ESRCH, "no current task"))?;
    let thread_local = current_task
        .as_thread_local()
        .ok_or_else(|| errno!(ESRCH, "no thread-local storage"))?;
    let file_table = thread_local.borrow_file_table();
    let file_table_locked = file_table.read();
    let file = file_table_locked.get_file(fd.try_into().map_err(|_| errno!(EBADF))?)?;
    lookup_file(&**file).ok_or_else(|| errno!(EINVAL, "fd is not a sync_file"))
}

// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::{
        file::{
            FileLike, FileOwnerKind, InodeHandle, StatusFlags, StatusFlagsUpdate,
            file_table::{FdFlags, FileDesc, FileTable, RawFileDesc, WithFileTable, get_file_fast},
            lease::LeaseType,
        },
        pipe::PipeHandle,
        ramfs::memfd::{FileSeals, MemfdInodeHandle},
        vfs::range_lock::{FileRange, OFFSET_MAX, RangeLockItem, RangeLockOwner, RangeLockType},
    },
    prelude::*,
    process::{Pid, UserNamespace, credentials::capabilities::CapSet, signal::sig_num::SigNum},
    security::lsm::hooks as lsm_hooks,
};

pub(super) fn sys_fcntl(
    raw_fd: RawFileDesc,
    cmd: i32,
    arg: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let fd = FileDesc::try_from(raw_fd)?;
    let fcntl_cmd = FcntlCmd::try_from(cmd)?;
    debug!("fd = {}, cmd = {:?}, arg = {}", fd, fcntl_cmd, arg);
    match fcntl_cmd {
        FcntlCmd::F_DUPFD => handle_dupfd(fd, arg, FdFlags::empty(), ctx),
        FcntlCmd::F_DUPFD_CLOEXEC => handle_dupfd(fd, arg, FdFlags::CLOEXEC, ctx),
        FcntlCmd::F_DUPFD_QUERY => handle_dupfd_query(fd, arg as RawFileDesc, ctx),
        FcntlCmd::F_GETFD => handle_getfd(fd, ctx),
        FcntlCmd::F_SETFD => handle_setfd(fd, arg, ctx),
        FcntlCmd::F_GETFL => handle_getfl(fd, ctx),
        FcntlCmd::F_SETFL => handle_setfl(fd, arg, ctx),
        FcntlCmd::F_GETLK => handle_getlk(fd, arg, false, ctx),
        FcntlCmd::F_SETLK => handle_setlk(fd, arg, true, false, ctx),
        FcntlCmd::F_SETLKW => handle_setlk(fd, arg, false, false, ctx),
        FcntlCmd::F_OFD_GETLK => handle_getlk(fd, arg, true, ctx),
        FcntlCmd::F_OFD_SETLK => handle_setlk(fd, arg, true, true, ctx),
        FcntlCmd::F_OFD_SETLKW => handle_setlk(fd, arg, false, true, ctx),
        FcntlCmd::F_GETOWN_EX => handle_getown_ex(fd, arg, ctx),
        FcntlCmd::F_SETOWN_EX => handle_setown_ex(fd, arg, ctx),
        FcntlCmd::F_GETSIG => handle_owner_signal(fd, None, ctx),
        FcntlCmd::F_SETSIG => handle_owner_signal(fd, Some(arg as i32), ctx),
        FcntlCmd::F_GETOWN => handle_getown(fd, ctx),
        FcntlCmd::F_SETOWN => handle_setown(fd, arg, ctx),
        FcntlCmd::F_NOTIFY => handle_notify(fd, arg as u32, ctx),
        FcntlCmd::F_SETLEASE => handle_lease(fd, Some(arg as i32), ctx),
        FcntlCmd::F_GETLEASE => handle_lease(fd, None, ctx),
        FcntlCmd::F_GETPIPE_SZ => handle_pipe_size(fd, None, ctx),
        FcntlCmd::F_SETPIPE_SZ => handle_pipe_size(fd, Some(arg as u32 as usize), ctx),
        FcntlCmd::F_ADD_SEALS => handle_addseal(fd, arg, ctx),
        FcntlCmd::F_GET_SEALS => handle_getseal(fd, ctx),
    }
}

fn handle_notify(fd: FileDesc, mask: u32, ctx: &Context) -> Result<SyscallReturn> {
    let file = {
        let mut table = ctx.thread_local.borrow_file_table_mut();
        get_file_fast!(&mut table, fd).into_owned()
    };
    if file.status_flags().contains(StatusFlags::O_PATH) {
        return Err(errno!(EBADF, "the file is opened as a path"));
    }
    let update = || {
        let table = ctx.thread_local.borrow_file_table();
        table.write().set_directory_watch(fd, &file, mask)
    };
    let result = if crate::fs::vfs::notify::dnotify::is_cancellation(mask) {
        update()
    } else {
        if file.path().inode().type_() != crate::fs::file::InodeType::Dir {
            return Err(errno!(ENOTDIR, "directory notification needs a directory"));
        }
        file.common()
            .owner()
            .install_with_default_owner(&*file, ctx, update)
    };
    // Initial lookup already succeeded. A concurrent close or replacement flushes the
    // original registration; Linux completes this fcntl without watching the new file.
    if let Err(error) = result
        && error.error() != Errno::EBADF
    {
        return Err(error);
    }
    Ok(SyscallReturn::Return(0))
}

fn handle_lease(fd: FileDesc, requested: Option<i32>, ctx: &Context) -> Result<SyscallReturn> {
    let file = {
        let mut table = ctx.thread_local.borrow_file_table_mut();
        get_file_fast!(&mut table, fd).into_owned()
    };
    if file.status_flags().contains(StatusFlags::O_PATH) {
        return Err(errno!(EBADF, "the file is opened as a path"));
    }
    let inode_handle = file.downcast_ref::<InodeHandle>();
    let permit = inode_handle.and_then(InodeHandle::open_permit);
    let Some(requested) = requested else {
        let mode = permit.map_or(LeaseType::Unlock, |permit| permit.lease_type());
        return Ok(SyscallReturn::Return(mode as isize));
    };
    let Some(inode_handle) = inode_handle else {
        return Err(errno!(EINVAL, "a lease requires a regular file"));
    };
    if inode_handle.path().inode().metadata()?.uid != ctx.posix_thread.credentials().fsuid()
        && lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            ctx.posix_thread,
            CapSet::LEASE,
        ))
        .is_err()
    {
        return Err(errno!(
            EACCES,
            "the caller cannot set a lease on this inode"
        ));
    }
    let Some(permit) = permit else {
        return Err(errno!(EINVAL, "a lease requires a regular file"));
    };
    let mode = LeaseType::try_from(requested)?;
    let update = || permit.set_lease(mode, Arc::downgrade(&file), fd.into());
    if mode == LeaseType::Unlock {
        update()?;
    } else {
        file.common()
            .owner()
            .install_with_default_owner(&*file, ctx, update)?;
    }
    Ok(SyscallReturn::Return(0))
}

fn handle_pipe_size(
    fd: FileDesc,
    requested: Option<usize>,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let file = {
        let mut file_table = ctx.thread_local.borrow_file_table_mut();
        get_file_fast!(&mut file_table, fd).into_owned()
    };
    let pipe = file
        .downcast_ref::<InodeHandle>()
        .ok_or_else(|| errno!(EBADF, "the file is not a pipe"))?
        .downcast_open_file::<PipeHandle>()?
        .ok_or_else(|| errno!(EBADF, "the file is not a pipe"))?;
    let capacity = if let Some(requested) = requested {
        pipe.resize_buffer(requested, ctx)?
    } else {
        pipe.buffer_capacity()
    };
    Ok(SyscallReturn::Return(capacity as _))
}

fn handle_dupfd(fd: FileDesc, arg: u64, flags: FdFlags, ctx: &Context) -> Result<SyscallReturn> {
    let file_table = ctx.thread_local.borrow_file_table();
    let mut file_table = file_table.write();
    let file = file_table.get_file(fd)?.clone();

    let ceil_fd: FileDesc = (arg as RawFileDesc)
        .try_into()
        .map_err(|_| errno!(EINVAL, "invalid fd"))?;

    let new_fd = match file_table.insert_ceil(file, Some(ceil_fd), flags) {
        Ok(fd) => fd,
        Err((err, file)) => {
            drop(file_table);
            drop(file);
            return Err(err);
        }
    };
    Ok(SyscallReturn::Return(new_fd.into()))
}

fn handle_dupfd_query(fd: FileDesc, other_fd: RawFileDesc, ctx: &Context) -> Result<SyscallReturn> {
    let mut table = ctx.thread_local.borrow_file_table_mut();
    table.read_with(|table| {
        let file = table.get_file(fd)?;
        let other = table.get_file(FileDesc::try_from(other_fd)?)?;
        let same = Arc::ptr_eq(file, other);
        Ok(SyscallReturn::Return(isize::from(same)))
    })
}

fn handle_getfd(fd: FileDesc, ctx: &Context) -> Result<SyscallReturn> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    file_table.read_with(|inner| {
        let fd_flags = inner.get_entry(fd)?.flags();
        Ok(SyscallReturn::Return(fd_flags.bits() as _))
    })
}

fn handle_setfd(fd: FileDesc, arg: u64, ctx: &Context) -> Result<SyscallReturn> {
    let flags = if arg > u64::from(u8::MAX) {
        return Err(errno!(EINVAL, "invalid fd flags"));
    } else {
        FdFlags::from_bits(arg as u8).ok_or_else(|| errno!(EINVAL, "invalid fd flags"))?
    };

    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    file_table.read_with(|inner| {
        inner.get_entry(fd)?.set_flags(flags);
        Ok(SyscallReturn::Return(0))
    })
}

fn handle_getfl(fd: FileDesc, ctx: &Context) -> Result<SyscallReturn> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, fd);

    let status_flags = file.status_flags();
    let access_mode = file.access_mode();
    Ok(SyscallReturn::Return(
        (status_flags.bits() | access_mode as u32) as _,
    ))
}

fn handle_setfl(fd: FileDesc, arg: u64, ctx: &Context) -> Result<SyscallReturn> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, fd);

    let new_flags = StatusFlags::from_bits_truncate(arg as _);
    if new_flags.contains(StatusFlags::O_ASYNC) {
        file.common().owner().set_async_fd(i32::from(fd));
    }
    file.update_status_flags(StatusFlagsUpdate::replace(new_flags))?;

    Ok(SyscallReturn::Return(0))
}

fn handle_getlk(fd: FileDesc, arg: u64, is_ofd: bool, ctx: &Context) -> Result<SyscallReturn> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, fd).into_owned();
    let owner = if is_ofd {
        RangeLockOwner::ofd_from_address(file.common() as *const _ as usize)
    } else {
        FileTable::range_lock_owner(&file_table)
    };

    let lock_mut_ptr = arg as Vaddr;
    let mut lock_mut_c = ctx.user_space().read_val::<c_flock>(lock_mut_ptr)?;
    let lock_type = RangeLockType::try_from(lock_mut_c.l_type)?;
    if lock_type == RangeLockType::Unlock {
        return Err(errno!(EINVAL, "invalid flock type for getlk"));
    }
    let pid: Pid = if is_ofd { u32::MAX } else { ctx.process.pid() };
    let lock = RangeLockItem::new(
        owner,
        pid,
        lock_type,
        from_c_flock_and_file(&lock_mut_c, &*file)?,
    );

    let lock = file.range_lock_file()?.test_range_lock(lock)?;

    lock_mut_c.copy_from_range_lock(&lock);
    ctx.user_space().write_val(lock_mut_ptr, &lock_mut_c)?;

    Ok(SyscallReturn::Return(0))
}

fn handle_setlk(
    fd: FileDesc,
    arg: u64,
    is_nonblocking: bool,
    is_ofd: bool,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, fd).into_owned();
    let owner = if is_ofd {
        RangeLockOwner::ofd_from_address(file.common() as *const _ as usize)
    } else {
        FileTable::range_lock_owner(&file_table)
    };

    let lock_mut_ptr = arg as Vaddr;
    let lock_mut_c = ctx.user_space().read_val::<c_flock>(lock_mut_ptr)?;
    let lock_type = RangeLockType::try_from(lock_mut_c.l_type)?;
    let pid: Pid = if is_ofd { u32::MAX } else { ctx.process.pid() };
    let lock = RangeLockItem::new(
        owner,
        pid,
        lock_type,
        from_c_flock_and_file(&lock_mut_c, &*file)?,
    );

    let common = file.range_lock_file()?;
    if !is_ofd && lock.type_() != RangeLockType::Unlock {
        file_table.read_with(|table| table.mark_has_range_locks());
    }
    common.set_range_lock(&lock, is_nonblocking)?;

    if lock.type_() == RangeLockType::Unlock {
        return Ok(SyscallReturn::Return(0));
    }
    // A concurrent close will release the range locks for this owner and inode
    // but may miss the new one. If it happens, release the new lock to prevent
    // it from leaking forever.
    let file_is_still_open = file_table.read_with(|table| {
        table
            .get_file(fd)
            .is_ok_and(|current_file| Arc::ptr_eq(current_file, &file))
    });
    if !file_is_still_open {
        common.release_range_locks(owner);
        return Err(errno!(
            EBADF,
            "the file descriptor was closed while setting a range lock"
        ));
    }

    Ok(SyscallReturn::Return(0))
}

fn handle_getown(fd: FileDesc, ctx: &Context) -> Result<SyscallReturn> {
    let mut table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut table, fd);
    let (kind, pid) = file.common().owner().get();
    let value = if matches!(kind, FileOwnerKind::Group) {
        -(pid as isize)
    } else {
        pid as isize
    };
    Ok(SyscallReturn::Return(value))
}

fn handle_setown(fd: FileDesc, arg: u64, ctx: &Context) -> Result<SyscallReturn> {
    let pid = arg as i32;
    if pid == i32::MIN {
        return Err(errno!(EINVAL, "invalid owner PID"));
    }
    let kind = if pid < 0 {
        FileOwnerKind::Group
    } else {
        FileOwnerKind::Process
    };
    let mut table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut table, fd);
    file.common()
        .owner()
        .set(&**file, kind, pid.unsigned_abs(), ctx)?;
    Ok(SyscallReturn::Return(0))
}

#[repr(C)]
#[derive(Clone, Copy, Pod)]
struct RawFileOwner {
    kind: i32,
    pid: i32,
}

fn handle_getown_ex(fd: FileDesc, addr: u64, ctx: &Context) -> Result<SyscallReturn> {
    let mut table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut table, fd);
    let (kind, pid) = file.common().owner().get();
    ctx.user_space().write_val(
        addr as Vaddr,
        &RawFileOwner {
            kind: kind as i32,
            pid: pid as i32,
        },
    )?;
    Ok(SyscallReturn::Return(0))
}

fn handle_setown_ex(fd: FileDesc, addr: u64, ctx: &Context) -> Result<SyscallReturn> {
    let mut table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut table, fd);
    let raw: RawFileOwner = ctx.user_space().read_val(addr as Vaddr)?;
    let kind = FileOwnerKind::try_from(raw.kind)?;
    if raw.pid < 0 {
        return Err(errno!(ESRCH, "the owner PID does not exist"));
    }
    file.common()
        .owner()
        .set(&**file, kind, raw.pid as u32, ctx)?;
    Ok(SyscallReturn::Return(0))
}

fn handle_owner_signal(fd: FileDesc, signum: Option<i32>, ctx: &Context) -> Result<SyscallReturn> {
    let mut table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut table, fd);
    if let Some(signum) = signum {
        let raw = u8::try_from(signum).map_err(|_| errno!(EINVAL, "invalid I/O signal"))?;
        if raw != 0 {
            SigNum::try_from(raw)?;
        }
        file.common().owner().set_signal(raw);
        Ok(SyscallReturn::Return(0))
    } else {
        Ok(SyscallReturn::Return(
            file.common().owner().signal() as isize
        ))
    }
}

fn handle_addseal(fd: FileDesc, arg: u64, ctx: &Context) -> Result<SyscallReturn> {
    let new_seals =
        FileSeals::from_bits(arg as u32).ok_or_else(|| errno!(EINVAL, "invalid seals"))?;

    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, fd);

    file.as_inode_handle_or_err()?.add_seals(new_seals)?;

    Ok(SyscallReturn::Return(0))
}

fn handle_getseal(fd: FileDesc, ctx: &Context) -> Result<SyscallReturn> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, fd);

    let file_seals = file.as_inode_handle_or_err()?.get_seals()?;
    Ok(SyscallReturn::Return(file_seals.bits() as _))
}

#[expect(non_camel_case_types)]
#[repr(i32)]
#[derive(Clone, Copy, Debug, TryFromInt)]
enum FcntlCmd {
    F_DUPFD = 0,
    F_GETFD = 1,
    F_SETFD = 2,
    F_GETFL = 3,
    F_SETFL = 4,
    F_GETLK = 5,
    F_SETLK = 6,
    F_SETLKW = 7,
    F_OFD_GETLK = 36,
    F_OFD_SETLK = 37,
    F_OFD_SETLKW = 38,
    F_SETOWN = 8,
    F_GETOWN = 9,
    F_SETSIG = 10,
    F_GETSIG = 11,
    F_SETOWN_EX = 15,
    F_GETOWN_EX = 16,
    F_SETLEASE = 1024,
    F_GETLEASE = 1025,
    F_NOTIFY = 1026,
    F_DUPFD_QUERY = 1027,
    F_DUPFD_CLOEXEC = 1030,
    F_SETPIPE_SZ = 1031,
    F_GETPIPE_SZ = 1032,
    F_ADD_SEALS = 1033,
    F_GET_SEALS = 1034,
}

#[expect(non_camel_case_types)]
type off_t = i64;

#[expect(non_camel_case_types)]
#[repr(u16)]
#[derive(Clone, Copy, Debug, TryFromInt)]
enum RangeLockWhence {
    SEEK_SET = 0,
    SEEK_CUR = 1,
    SEEK_END = 2,
}

/// C struct for a file range lock in Libc
#[padding_struct]
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct c_flock {
    /// Type of lock: F_RDLCK, F_WRLCK, or F_UNLCK
    pub l_type: u16,
    /// Where `l_start' is relative to
    pub l_whence: u16,
    /// Offset where the lock begins
    pub l_start: off_t,
    /// Size of the locked area, 0 means until EOF
    pub l_len: off_t,
    /// Process holding the lock
    pub l_pid: Pid,
}

impl c_flock {
    pub(crate) fn copy_from_range_lock(&mut self, lock: &RangeLockItem) {
        self.l_type = lock.type_() as u16;
        if RangeLockType::Unlock != lock.type_() {
            self.l_whence = RangeLockWhence::SEEK_SET as u16;
            self.l_start = lock.start() as off_t;
            self.l_len = if lock.end() == OFFSET_MAX {
                0
            } else {
                lock.range().len() as off_t
            };
            self.l_pid = lock.pid();
        }
    }
}

/// Create the file range through C flock and opened file reference
fn from_c_flock_and_file(lock: &c_flock, file: &dyn FileLike) -> Result<FileRange> {
    let start = {
        let whence = RangeLockWhence::try_from(lock.l_whence)?;
        match whence {
            RangeLockWhence::SEEK_SET => lock.l_start,
            // Socket I/O leaves the file position at zero.
            RangeLockWhence::SEEK_CUR if file.as_socket().is_some() => lock.l_start,
            RangeLockWhence::SEEK_CUR => (file.as_inode_handle_or_err()?.offset() as off_t)
                .checked_add(lock.l_start)
                .ok_or_else(|| errno!(EOVERFLOW, "start overflow"))?,

            RangeLockWhence::SEEK_END => (file.path().inode().metadata()?.size as off_t)
                .checked_add(lock.l_start)
                .ok_or_else(|| errno!(EOVERFLOW, "start overflow"))?,
        }
    };

    if start < 0 {
        return Err(errno!(EINVAL, "invalid start"));
    }

    let (start, end) = match lock.l_len {
        len if len > 0 => {
            let end = start
                .checked_add(len)
                .ok_or_else(|| errno!(EOVERFLOW, "end overflow"))?;
            (start as usize, end as usize)
        }
        0 => (start as usize, OFFSET_MAX),
        len if len < 0 => {
            let end = start;
            // `start + len` won't overflow because `start >= 0` and `len < 0`.
            let new_start = start + len;
            if new_start < 0 {
                return Err(errno!(EINVAL, "invalid len"));
            }
            (new_start as usize, end as usize)
        }
        _ => unreachable!(),
    };

    FileRange::new(start, end)
}

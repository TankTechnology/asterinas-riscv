// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    dispatch_ioctl,
    fs::file::{
        FileLike, InodeHandle, StatusFlags,
        file_table::{FdFlags, RawFileDesc, WithFileTable, get_file_fast},
    },
    prelude::*,
    process::{UserNamespace, credentials::capabilities::CapSet, posix_thread::FileTableRefMut},
    security::lsm::hooks as lsm_hooks,
    util::ioctl::RawIoctl,
};

pub(super) fn sys_ioctl(
    raw_fd: RawFileDesc,
    cmd: u32,
    arg: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let raw_ioctl = RawIoctl::new(cmd, arg);
    debug!("raw_fd = {}, raw_ioctl = {:#x?}", raw_fd, raw_ioctl,);

    let mut file_table = ctx.thread_local.borrow_file_table_mut();

    // First, handle the ioctl command that affects the file descriptor.
    if let Some(res) = handle_fd_ioctl(&mut file_table, raw_fd, raw_ioctl) {
        res?;
        return Ok(SyscallReturn::Return(0));
    }

    let file = get_file_fast!(&mut file_table, raw_fd.try_into()?);

    if matches!(cmd, FS_IOC_GETFLAGS | FS_IOC32_GETFLAGS) {
        if file.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }
        let inode_handle = file
            .downcast_ref::<InodeHandle>()
            .ok_or_else(|| errno!(ENOTTY, "inode flags are not supported"))?;
        let inode = inode_handle.path().inode();
        if !inode.supports_inode_fs_flags() {
            return Err(errno!(ENOTTY, "inode flags are not supported"));
        }
        ctx.user_space().write_val(arg, &inode.inode_fs_flags())?;
        return Ok(SyscallReturn::Return(0));
    }
    if matches!(cmd, FS_IOC_SETFLAGS | FS_IOC32_SETFLAGS) {
        if file.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }
        let inode_handle = file
            .downcast_ref::<InodeHandle>()
            .ok_or_else(|| errno!(ENOTTY, "inode flags are not supported"))?;
        let inode = inode_handle.path().inode();
        if !inode.supports_inode_fs_flags() {
            return Err(errno!(ENOTTY, "inode flags are not supported"));
        }
        let new_flags = ctx.user_space().read_val::<u32>(arg)?;
        let has_immutable_cap = || {
            lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                UserNamespace::get_init_singleton().as_ref(),
                ctx.posix_thread,
                CapSet::LINUX_IMMUTABLE,
            ))
            .is_ok()
        };
        let is_owner_or_fowner = || {
            inode
                .owner()
                .is_ok_and(|uid| uid == ctx.posix_thread.credentials().fsuid())
                || lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                    UserNamespace::get_init_singleton().as_ref(),
                    ctx.posix_thread,
                    CapSet::FOWNER,
                ))
                .is_ok()
        };
        let immutable_changed =
            (inode.inode_fs_flags() ^ new_flags) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0;
        let permitted = if immutable_changed {
            has_immutable_cap()
        } else {
            is_owner_or_fowner()
        };
        if !permitted {
            return Err(errno!(EPERM, "permission denied for FS_IOC_SETFLAGS"));
        }
        inode.set_inode_fs_flags(new_flags)?;
        return Ok(SyscallReturn::Return(0));
    }

    // Then, handle the ioctl command the affects the file description.
    let res = if let Some(res) = handle_file_ioctl(&**file, raw_ioctl) {
        res?;
        0
    } else {
        let file_owned = file.into_owned();
        if let Some(result) = file_owned.ioctl_with_table(raw_ioctl, &mut file_table) {
            return Ok(SyscallReturn::Return(result? as _));
        }
        // We have to drop `file_table` because some I/O command will modify the file table
        // (e.g., TIOCGPTPEER).
        drop(file_table);
        file_owned.ioctl(raw_ioctl)?
    };

    Ok(SyscallReturn::Return(res as _))
}

const FS_IOC_GETFLAGS: u32 = 0x8008_6601;
const FS_IOC32_GETFLAGS: u32 = 0x8004_6601;
const FS_IOC_SETFLAGS: u32 = 0x4008_6602;
const FS_IOC32_SETFLAGS: u32 = 0x4004_6602;
const FS_IMMUTABLE_FL: u32 = 0x10;
const FS_APPEND_FL: u32 = 0x20;

mod ioctl_defs {
    use crate::{
        ioc,
        util::ioctl::{InData, NoData},
    };

    // Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/asm-generic/ioctls.h>

    pub(super) type SetNonBlocking    = ioc!(FIONBIO,  0x5421, InData<i32>);
    pub(super) type SetAsync          = ioc!(FIOASYNC, 0x5452, InData<i32>);

    pub(super) type SetNotCloseOnExec = ioc!(FIONCLEX, 0x5450, NoData);
    pub(super) type SetCloseOnExec    = ioc!(FIOCLEX,  0x5451, NoData);
}

fn handle_fd_ioctl(
    file_table: &mut FileTableRefMut,
    raw_fd: RawFileDesc,
    raw_ioctl: RawIoctl,
) -> Option<Result<()>> {
    use ioctl_defs::*;

    dispatch_ioctl!(match raw_ioctl {
        SetNotCloseOnExec => {
            // Clears the close-on-exec flag of the file.
            // Follow the implementation of `fcntl()`.

            Some(file_table.read_with(|inner| {
                let entry = inner.get_entry(raw_fd.try_into()?)?;
                // FIXME: This is racy.
                entry.set_flags(entry.flags() - FdFlags::CLOEXEC);
                Ok(())
            }))
        }
        SetCloseOnExec => {
            // Sets the close-on-exec flag of the file.
            // Follow the implementation of `fcntl()`.

            Some(file_table.read_with(|inner| {
                let entry = inner.get_entry(raw_fd.try_into()?)?;
                // FIXME: This is racy.
                entry.set_flags(entry.flags() | FdFlags::CLOEXEC);
                Ok(())
            }))
        }
        _ => None,
    })
}

fn handle_file_ioctl(file: &dyn FileLike, raw_ioctl: RawIoctl) -> Option<Result<()>> {
    use ioctl_defs::*;

    dispatch_ioctl!(match raw_ioctl {
        cmd @ SetNonBlocking => {
            let handler = || {
                let is_nonblocking = cmd.read()? != 0;

                file.update_status_nonblock(is_nonblocking);
                Ok(())
            };
            Some(handler())
        }
        cmd @ SetAsync => {
            let handler = || {
                let is_async = cmd.read()? != 0;

                // Setting the `O_ASYNC` flag will cause the kernel to send the owner process a
                // `SIGIO` signal when input/output is possible. The user should first call
                // `fcntl(fd, F_SETOWN, pid)` to specify the process to be notified.
                file.update_status_async(is_async)
            };
            Some(handler())
        }
        _ => None,
    })
}

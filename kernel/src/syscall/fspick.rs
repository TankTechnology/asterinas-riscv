// SPDX-License-Identifier: MPL-2.0

use super::{SyscallReturn, constants::MAX_FILENAME_LEN};
use crate::{
    fs::{
        file::{
            FileLike, FsConfigFile,
            file_table::{FdFlags, RawFileDesc},
        },
        vfs::{
            path::{EmptyPathStr, FsPath},
            registry::look_up,
        },
    },
    prelude::*,
};

const FSPICK_CLOEXEC: u32 = 0x0000_0001;
const FSPICK_SYMLINK_NOFOLLOW: u32 = 0x0000_0002;
const FSPICK_NO_AUTOMOUNT: u32 = 0x0000_0004;
const FSPICK_EMPTY_PATH: u32 = 0x0000_0008;

const FSPICK_VALID_FLAGS: u32 =
    FSPICK_CLOEXEC | FSPICK_SYMLINK_NOFOLLOW | FSPICK_NO_AUTOMOUNT | FSPICK_EMPTY_PATH;

pub fn sys_fspick(
    dfd: RawFileDesc,
    path_addr: Vaddr,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags & !FSPICK_VALID_FLAGS != 0 {
        return_errno_with_message!(Errno::EINVAL, "invalid fspick flags");
    }
    super::fsopen::check_mount_api_capability(ctx)?;

    let path_cstr = ctx
        .user_space()
        .read_cstring(path_addr, MAX_FILENAME_LEN)?;
    let path_str = path_cstr.to_string_lossy();
    let empty_policy = if flags & FSPICK_EMPTY_PATH != 0 {
        EmptyPathStr::Allow
    } else {
        EmptyPathStr::Reject
    };
    let fs_path = FsPath::from_fd_at(dfd, &path_str, empty_policy)?;

    let target_path = {
        let fs_ref = ctx.thread_local.borrow_fs();
        let path_resolver = fs_ref.resolver().read();
        let resolved = if flags & FSPICK_SYMLINK_NOFOLLOW != 0 {
            path_resolver.lookup_no_follow(&fs_path)?
        } else {
            path_resolver.lookup(&fs_path)?
        };
        resolved.get_top_path()
    };

    if target_path.is_pseudo() {
        return_errno_with_message!(Errno::EINVAL, "cannot fspick a pseudo path");
    }
    let fs = target_path.fs().clone();
    let fs_type = look_up(fs.name())
        .ok_or_else(|| Error::with_message(Errno::EINVAL, "filesystem does not support fspick"))?;

    let file = Arc::new(FsConfigFile::new_reconfiguring(fs_type, fs)) as Arc<dyn FileLike>;
    let fd_flags = if flags & FSPICK_CLOEXEC != 0 {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    let fd = ctx
        .thread_local
        .borrow_file_table()
        .unwrap()
        .write()
        .insert(file, fd_flags)?;

    Ok(SyscallReturn::Return(fd.into()))
}

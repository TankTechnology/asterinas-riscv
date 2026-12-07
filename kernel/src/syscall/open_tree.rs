// SPDX-License-Identifier: MPL-2.0

use super::{SyscallReturn, constants::MAX_FILENAME_LEN};
use crate::{
    fs::{
        file::{
            AccessMode, CreationFlags, DetachedMountFile, FileLike, InodeHandle, StatusFlags,
            file_table::{FdFlags, RawFileDesc},
        },
        vfs::path::{EmptyPathStr, FsPath},
    },
    prelude::*,
};

const OPEN_TREE_CLONE: u32 = 1;
const OPEN_TREE_CLOEXEC: u32 = CreationFlags::O_CLOEXEC.bits();
const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
const AT_NO_AUTOMOUNT: u32 = 0x800;
const AT_EMPTY_PATH: u32 = 0x1000;
const AT_RECURSIVE: u32 = 0x8000;

const OPEN_TREE_VALID_FLAGS: u32 = OPEN_TREE_CLONE
    | OPEN_TREE_CLOEXEC
    | AT_SYMLINK_NOFOLLOW
    | AT_NO_AUTOMOUNT
    | AT_EMPTY_PATH
    | AT_RECURSIVE;

pub fn sys_open_tree(
    dfd: RawFileDesc,
    path_addr: Vaddr,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags & !OPEN_TREE_VALID_FLAGS != 0 {
        return_errno_with_message!(Errno::EINVAL, "invalid open_tree flags");
    }

    let clone_tree = flags & OPEN_TREE_CLONE != 0;
    let recursive = flags & AT_RECURSIVE != 0;
    if recursive && !clone_tree {
        return_errno_with_message!(
            Errno::EINVAL,
            "AT_RECURSIVE requires OPEN_TREE_CLONE in open_tree"
        );
    }

    if clone_tree {
        super::fsopen::check_mount_api_capability(ctx)?;
    }

    let path_cstr = ctx
        .user_space()
        .read_cstring(path_addr, MAX_FILENAME_LEN)?;
    let path_str = path_cstr.to_string_lossy();
    let fs_path = FsPath::from_fd_at(dfd, &path_str, EmptyPathStr::AllowIfFlag(flags))?;

    let target_path = {
        let fs_ref = ctx.thread_local.borrow_fs();
        let path_resolver = fs_ref.resolver().read();
        let resolved = if flags & AT_SYMLINK_NOFOLLOW != 0 {
            path_resolver.lookup_no_follow(&fs_path)?
        } else {
            path_resolver.lookup(&fs_path)?
        };
        resolved.get_top_path()
    };

    let file: Arc<dyn FileLike> = if clone_tree {
        let detached_mount = target_path.clone_detached_mount_tree(recursive, ctx)?;
        Arc::new(DetachedMountFile::new(detached_mount))
    } else {
        if target_path.is_pseudo() {
            return_errno_with_message!(Errno::EINVAL, "cannot open_tree a pseudo path");
        }
        Arc::new(InodeHandle::new(
            target_path,
            AccessMode::O_RDONLY,
            StatusFlags::O_PATH,
        )?)
    };

    let fd_flags = if flags & OPEN_TREE_CLOEXEC != 0 {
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

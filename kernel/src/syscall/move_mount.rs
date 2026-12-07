// SPDX-License-Identifier: MPL-2.0

use super::{SyscallReturn, constants::MAX_FILENAME_LEN};
use crate::{
    fs::{
        file::{
            DetachedMountFile,
            file_table::{RawFileDesc, get_file_fast},
        },
        vfs::path::{EmptyPathStr, FsPath, Path, PathResolver},
    },
    prelude::*,
};

pub fn sys_move_mount(
    from_dfd: RawFileDesc,
    from_path_addr: Vaddr,
    to_dfd: RawFileDesc,
    to_path_addr: Vaddr,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let flags = MoveMountFlags::try_from(flags)?;
    let supported_flags = MoveMountFlags::MOVE_MOUNT_F_SYMLINKS
        | MoveMountFlags::MOVE_MOUNT_F_AUTOMOUNTS
        | MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH
        | MoveMountFlags::MOVE_MOUNT_T_SYMLINKS
        | MoveMountFlags::MOVE_MOUNT_T_AUTOMOUNTS
        | MoveMountFlags::MOVE_MOUNT_T_EMPTY_PATH;
    if !(flags - supported_flags).is_empty() {
        return_errno_with_message!(Errno::EOPNOTSUPP, "unsupported move_mount flags");
    }
    super::fsopen::check_mount_api_capability(ctx)?;

    let from_path = ctx
        .user_space()
        .read_cstring(from_path_addr, MAX_FILENAME_LEN)?;
    let to_path = ctx
        .user_space()
        .read_cstring(to_path_addr, MAX_FILENAME_LEN)?;

    let fs_ref = ctx.thread_local.borrow_fs();
    let path_resolver = fs_ref.resolver().read();

    let source_path = resolve_endpoint(
        &path_resolver,
        from_dfd,
        &from_path.to_string_lossy(),
        flags.contains(MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH),
        flags.contains(MoveMountFlags::MOVE_MOUNT_F_SYMLINKS),
        ctx,
    )?;
    let target_path = resolve_endpoint(
        &path_resolver,
        to_dfd,
        &to_path.to_string_lossy(),
        flags.contains(MoveMountFlags::MOVE_MOUNT_T_EMPTY_PATH),
        flags.contains(MoveMountFlags::MOVE_MOUNT_T_SYMLINKS),
        ctx,
    )?;

    source_path.move_mount_to(&target_path, ctx)?;

    Ok(SyscallReturn::Return(0))
}

fn resolve_endpoint(
    path_resolver: &PathResolver,
    dfd: RawFileDesc,
    path_str: &str,
    allow_empty: bool,
    follow_symlinks: bool,
    ctx: &Context,
) -> Result<Path> {
    if path_str.is_empty() {
        if !allow_empty {
            return_errno_with_message!(Errno::ENOENT, "the move_mount path is empty");
        }
        let mut file_table = ctx.thread_local.borrow_file_table_mut();
        let file = get_file_fast!(&mut file_table, dfd.try_into()?);
        if let Some(mount_file) = file.downcast_ref::<DetachedMountFile>() {
            return Ok(Path::new_fs_root(mount_file.mount()));
        }
        let path = file.path().clone();
        if path.is_pseudo() {
            return_errno_with_message!(Errno::EINVAL, "the file cannot be used with move_mount");
        }
        return Ok(path.get_top_path());
    }

    let fs_path = FsPath::from_fd_at(dfd, path_str, EmptyPathStr::Reject)?;
    let resolved = if follow_symlinks {
        path_resolver.lookup(&fs_path)?
    } else {
        path_resolver.lookup_no_follow(&fs_path)?
    };
    Ok(resolved.get_top_path())
}

bitflags! {
    struct MoveMountFlags: u32 {
        const MOVE_MOUNT_F_SYMLINKS   = 0x0000_0001;
        const MOVE_MOUNT_F_AUTOMOUNTS = 0x0000_0002;
        const MOVE_MOUNT_F_EMPTY_PATH = 0x0000_0004;
        const MOVE_MOUNT_T_SYMLINKS   = 0x0000_0010;
        const MOVE_MOUNT_T_AUTOMOUNTS = 0x0000_0020;
        const MOVE_MOUNT_T_EMPTY_PATH = 0x0000_0040;
        const MOVE_MOUNT_SET_GROUP    = 0x0000_0100;
        const MOVE_MOUNT_BENEATH      = 0x0000_0200;
    }
}

impl TryFrom<u32> for MoveMountFlags {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self> {
        Self::from_bits(value)
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "unknown move_mount flags"))
    }
}

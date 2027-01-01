// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs,
    fs::{
        file::{InodeType, file_table::RawFileDesc},
        vfs::path::{AT_FDCWD, EmptyPathStr, FsPath},
    },
    prelude::*,
    syscall::constants::MAX_FILENAME_LEN,
};

pub(super) fn sys_mkdirat(
    dirfd: RawFileDesc,
    path_addr: Vaddr,
    mode: u16,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let path = ctx.user_space().read_cstring(path_addr, MAX_FILENAME_LEN)?;
    debug!("dirfd = {}, path = {:?}, mode = {}", dirfd, path, mode);

    let fs_ref = ctx.thread_local.borrow_fs();
    let (dir_path, name) = {
        let path = path.to_string_lossy();
        let fs_path = FsPath::from_fd_at(dirfd, &path, EmptyPathStr::Reject)?;
        let resolver = fs_ref.resolver().read();
        let (dir_path, name) = resolver
            .lookup_unresolved_no_follow(&fs_path)?
            .into_parent_and_basename()?;
        if let Some(domain) = ctx.process.landlock_domain() {
            let parent_abs = resolver.make_abs_path(&dir_path).into_string();
            domain.check_fs(
                &parent_abs,
                crate::security::landlock::LANDLOCK_ACCESS_FS_MAKE_DIR,
            )?;
        }
        (dir_path, name)
    };

    let inode_mode = dir_path.effective_child_mode(mode, fs_ref.umask().get());
    dir_path.new_child(&name, InodeType::Dir, inode_mode)?;
    fs::vfs::notify::on_mkdir(&dir_path, || name);
    Ok(SyscallReturn::Return(0))
}

pub(super) fn sys_mkdir(path_addr: Vaddr, mode: u16, ctx: &Context) -> Result<SyscallReturn> {
    sys_mkdirat(AT_FDCWD, path_addr, mode, ctx)
}

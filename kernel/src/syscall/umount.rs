// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs::vfs::path::{AT_FDCWD, EmptyPathStr, FsPath, UnmountMode},
    prelude::*,
    syscall::constants::MAX_FILENAME_LEN,
};

pub fn sys_umount(path_addr: Vaddr, flags: u64, ctx: &Context) -> Result<SyscallReturn> {
    let path_name = ctx.user_space().read_cstring(path_addr, MAX_FILENAME_LEN)?;
    let umount_flags = UmountFlags::from_bits(flags as u32).ok_or(Error::new(Errno::EINVAL))?;
    debug!("path = {:?}, flags = {:?}", path_name, umount_flags);

    if umount_flags.contains(UmountFlags::MNT_EXPIRE)
        && umount_flags.intersects(UmountFlags::MNT_FORCE | UmountFlags::MNT_DETACH)
    {
        return_errno!(Errno::EINVAL);
    }

    let path_name = path_name.to_string_lossy();
    let fs_path = FsPath::from_fd_at(AT_FDCWD, &path_name, EmptyPathStr::Reject)?;

    let target_path = ctx
        .thread_local
        .borrow_fs()
        .resolver()
        .read()
        .lookup_for_unmount(
            &fs_path,
            !umount_flags.contains(UmountFlags::UMOUNT_NOFOLLOW),
        )?;
    let mode = if umount_flags.contains(UmountFlags::MNT_EXPIRE) {
        UnmountMode::Expire
    } else if umount_flags.contains(UmountFlags::MNT_DETACH) {
        UnmountMode::Lazy
    } else {
        UnmountMode::Normal
    };
    target_path.unmount(mode, ctx)?;

    Ok(SyscallReturn::Return(0))
}

bitflags! {
    struct UmountFlags: u32 {
        const MNT_FORCE       = 0x00000001;	// Attempt to forcibily umount.
        const MNT_DETACH      = 0x00000002;	// Just detach from the tree.
        const MNT_EXPIRE      = 0x00000004;	// Mark for expiry.
        const UMOUNT_NOFOLLOW = 0x00000008;	// Don't follow symlink on umount.
    }
}

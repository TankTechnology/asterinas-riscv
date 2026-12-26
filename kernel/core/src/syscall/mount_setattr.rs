// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::{
        file::file_table::RawFileDesc,
        vfs::path::{EmptyPathStr, FsPath, MountPropType, PerMountFlags},
    },
    prelude::*,
    syscall::constants::MAX_FILENAME_LEN,
};

/// `flags` bit: apply the change to the whole mount subtree.
const AT_RECURSIVE: u32 = 0x8000;
const AT_EMPTY_PATH: u32 = 0x1000;
const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
const AT_NO_AUTOMOUNT: u32 = 0x800;

const MOUNT_SETATTR_VALID_FLAGS: u32 =
    AT_EMPTY_PATH | AT_RECURSIVE | AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT;

/// `mount_attr::attr_set` / `attr_clr` bits (`linux/mount.h`).
const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
const MOUNT_ATTR_NOSUID: u64 = 0x0000_0002;
const MOUNT_ATTR_NODEV: u64 = 0x0000_0004;
const MOUNT_ATTR_NOEXEC: u64 = 0x0000_0008;
/// Mask of the atime-mode bits (`NOATIME | STRICTATIME` plus a reserved bit).
const MOUNT_ATTR__ATIME: u64 = 0x0000_0070;
const MOUNT_ATTR_NOATIME: u64 = 0x0000_0010;
const MOUNT_ATTR_STRICTATIME: u64 = 0x0000_0020;
const MOUNT_ATTR_RELATIME: u64 = 0x0000_0040;
const MOUNT_ATTR_NODIRATIME: u64 = 0x0000_0080;
const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;
const MOUNT_ATTR_NOSYMFOLLOW: u64 = 0x0020_0000;

const MOUNT_ATTR_KNOWN: u64 = MOUNT_ATTR_RDONLY
    | MOUNT_ATTR_NOSUID
    | MOUNT_ATTR_NODEV
    | MOUNT_ATTR_NOEXEC
    | MOUNT_ATTR__ATIME
    | MOUNT_ATTR_NODIRATIME
    | MOUNT_ATTR_IDMAP
    | MOUNT_ATTR_NOSYMFOLLOW;

/// `mount_attr::propagation` bits (`MS_*` from `sys/mount.h`).
const MS_UNBINDABLE: u64 = 1 << 17;
const MS_PRIVATE: u64 = 1 << 18;
const MS_SLAVE: u64 = 1 << 19;
const MS_SHARED: u64 = 1 << 20;
const MS_PROPAGATION: u64 = MS_UNBINDABLE | MS_PRIVATE | MS_SLAVE | MS_SHARED;

/// Linux's `struct mount_attr`.
///
/// Reference: <https://man7.org/linux/man-pages/man2/mount_setattr.2.html>
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

const _: () = assert!(size_of::<MountAttr>() == 32);

pub(super) fn sys_mount_setattr(
    dfd: RawFileDesc,
    path_addr: Vaddr,
    flags: u32,
    attr_addr: Vaddr,
    size: usize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    super::mount::check_mount_api_capability(ctx)?;
    let user_space = ctx.user_space();
    let path = user_space.read_cstring(path_addr, MAX_FILENAME_LEN)?;
    debug!(
        "mount_setattr: dfd = {}, path = {:?}, flags = 0x{:x}, attr_addr = 0x{:x}, size = {}",
        dfd, path, flags, attr_addr, size,
    );

    if flags & !MOUNT_SETATTR_VALID_FLAGS != 0 {
        return Err(errno!(EINVAL, "invalid mount_setattr flags"));
    }
    let recursive = flags & AT_RECURSIVE != 0;

    if size < size_of::<MountAttr>() {
        return Err(errno!(EINVAL, "mount_attr size is too small"));
    }
    let attr: MountAttr = user_space.read_val(attr_addr)?;

    if attr.attr_set & !MOUNT_ATTR_KNOWN != 0 || attr.attr_clr & !MOUNT_ATTR_KNOWN != 0 {
        return Err(errno!(EINVAL, "unknown mount_attr attribute"));
    }
    if attr.attr_set & attr.attr_clr != 0 {
        return Err(errno!(EINVAL, "attr_set and attr_clr overlap"));
    }
    if attr.attr_set & MOUNT_ATTR_IDMAP != 0
        || attr.attr_clr & MOUNT_ATTR_IDMAP != 0
        || attr.userns_fd != 0
    {
        return Err(errno!(EOPNOTSUPP, "id-mapped mounts are not supported"));
    }
    let mut clr_flags = PerMountFlags::empty();
    let set_atime = attr.attr_set & MOUNT_ATTR__ATIME;
    let clr_atime = attr.attr_clr & MOUNT_ATTR__ATIME;
    if clr_atime != 0 {
        // Atime values in `attr_set` form an enum; changing atime mode requires
        // clearing the full `MOUNT_ATTR__ATIME` mask in `attr_clr` (Linux
        // `do_mount_setattr`). Clearing the full mask at once is valid.
        if clr_atime != MOUNT_ATTR__ATIME {
            return Err(errno!(EINVAL, "partial atime clear mask"));
        }
        if !matches!(
            set_atime,
            0 | MOUNT_ATTR_NOATIME | MOUNT_ATTR_STRICTATIME | MOUNT_ATTR_RELATIME
        ) {
            return Err(errno!(EINVAL, "invalid atime mode in attr_set"));
        }
        clr_flags |= PerMountFlags::RELATIME | PerMountFlags::NOATIME | PerMountFlags::STRICTATIME;
    } else if set_atime != 0 {
        return Err(errno!(
            EINVAL,
            "atime attr_set requires full atime attr_clr"
        ));
    }

    let target_path = {
        let path = path.to_string_lossy();
        let fs_path = FsPath::from_fd_at(dfd, &path, EmptyPathStr::AllowIfFlag(flags))?;
        let fs_ref = ctx.thread_local.borrow_fs();
        let resolver = fs_ref.resolver().read();
        let resolved = if flags & AT_SYMLINK_NOFOLLOW != 0 {
            resolver.lookup_no_follow(&fs_path)?
        } else {
            resolver.lookup(&fs_path)?
        };
        resolved.get_top_path()
    };

    // There is no atomic recursive flag update yet. Reject combinations
    // that would otherwise leave a partially applied mount change.
    if (recursive || attr.propagation != 0) && (attr.attr_set | attr.attr_clr) != 0 {
        return Err(errno!(EOPNOTSUPP));
    }
    if attr.propagation != 0 {
        if attr.propagation & !MS_PROPAGATION != 0 || attr.propagation.count_ones() != 1 {
            return Err(errno!(EINVAL, "invalid mount propagation value"));
        }
        let prop = match attr.propagation {
            MS_PRIVATE => MountPropType::Private,
            MS_SHARED => MountPropType::Shared,
            MS_SLAVE => MountPropType::Slave,
            MS_UNBINDABLE => MountPropType::Unbindable,
            _ => unreachable!(),
        };
        target_path.set_propagation(prop, recursive, ctx)?;
    }

    if attr.attr_set != 0 || attr.attr_clr != 0 {
        let current = target_path.mount_node().flags();
        let set = mount_attr_to_per_mount_flags(attr.attr_set);
        let clr = mount_attr_to_per_mount_flags(attr.attr_clr) | clr_flags;
        let new_flags = (current | set) & !clr;
        target_path.remount(new_flags, None, None, ctx)?;
    }

    Ok(SyscallReturn::Return(0))
}

/// Maps the `MOUNT_ATTR_*` bit values to their `PerMountFlags` (`MS_*`) bit
/// values, which differ for the atime and symlink-follow bits.
fn mount_attr_to_per_mount_flags(attrs: u64) -> PerMountFlags {
    let mut flags = PerMountFlags::empty();
    if attrs & MOUNT_ATTR_RDONLY != 0 {
        flags |= PerMountFlags::RDONLY;
    }
    if attrs & MOUNT_ATTR_NOSUID != 0 {
        flags |= PerMountFlags::NOSUID;
    }
    if attrs & MOUNT_ATTR_NODEV != 0 {
        flags |= PerMountFlags::NODEV;
    }
    if attrs & MOUNT_ATTR_NOEXEC != 0 {
        flags |= PerMountFlags::NOEXEC;
    }
    if attrs & MOUNT_ATTR_NOATIME != 0 {
        flags |= PerMountFlags::NOATIME;
    }
    if attrs & MOUNT_ATTR_STRICTATIME != 0 {
        flags |= PerMountFlags::STRICTATIME;
    }
    if attrs & MOUNT_ATTR_RELATIME != 0 {
        flags |= PerMountFlags::RELATIME;
    }
    if attrs & MOUNT_ATTR_NODIRATIME != 0 {
        flags |= PerMountFlags::NODIRATIME;
    }
    if attrs & MOUNT_ATTR_NOSYMFOLLOW != 0 {
        flags |= PerMountFlags::NOSYMFOLLOW;
    }
    flags
}

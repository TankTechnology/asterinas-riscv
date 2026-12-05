// SPDX-License-Identifier: MPL-2.0

use super::{MountNamespace, Path, PathResolver, PerMountFlags, mount::MountTopology};
use crate::{fs::vfs::file_system::FsFlags, prelude::*, process::posix_thread::PosixThread};

/// The fixed part of Linux's statmount record. String offsets are relative
/// to the variable-length region immediately after this header.
#[repr(C)]
#[derive(Clone, Copy, Pod)]
pub(crate) struct MountStat {
    pub(crate) size: u32,
    opts: u32,
    mask: u64,
    dev_major: u32,
    dev_minor: u32,
    magic: u64,
    sb_flags: u32,
    fs_type: u32,
    id: u64,
    parent_id: u64,
    old_id: u32,
    old_parent_id: u32,
    attr: u64,
    propagation: u64,
    peer_group: u64,
    master: u64,
    propagate_from: u64,
    root: u32,
    point: u32,
    namespace: u64,
    reserved: [u64; 49],
}

const _: () = assert!(size_of::<MountStat>() == 512);
const SB_BASIC: u64 = 1;
const MNT_BASIC: u64 = 1 << 1;
const MNT_ROOT: u64 = 1 << 3;
const MNT_POINT: u64 = 1 << 4;
const FS_TYPE: u64 = 1 << 5;
const MNT_NS_ID: u64 = 1 << 6;

fn push_string(strings: &mut Vec<u8>, value: &str) -> Result<u32> {
    // Offset zero in the variable-length region denotes an absent string.
    if strings.is_empty() {
        strings.push(0);
    }
    let offset = u32::try_from(strings.len()).map_err(|_| Error::new(Errno::EOVERFLOW))?;
    strings.extend_from_slice(value.as_bytes());
    strings.push(0);
    Ok(offset)
}

impl MountNamespace {
    pub(crate) fn stat_mount(
        &self,
        id: u64,
        mask: u64,
        resolver: &PathResolver,
        caller: &PosixThread,
    ) -> Result<(MountStat, Vec<u8>)> {
        let topology = MountTopology::read_lock();
        let mount = self
            .lookup_live_mount(id, &topology)
            .ok_or(Error::new(Errno::ENOENT))?;
        let path = Path::new_fs_root(mount.clone());
        if !path.is_reachable_from(resolver.root(), &topology) {
            self.check_admin(caller)?;
        }
        let mut stat = MountStat::new_zeroed();
        stat.mask = mask & (SB_BASIC | MNT_BASIC | MNT_ROOT | MNT_POINT | FS_TYPE | MNT_NS_ID);
        if mask & MNT_BASIC != 0 {
            let parent = mount.parent().and_then(|p| p.upgrade());
            let parent = parent.as_ref().unwrap_or(&mount);
            stat.id = mount.unique_id();
            stat.old_id = mount.id();
            stat.parent_id = parent.unique_id();
            stat.old_parent_id = parent.id();
            stat.attr = mount_attributes(mount.flags());
            let propagation = mount.propagation();
            stat.peer_group = propagation.peer_group_id().map_or(0, u64::from);
            stat.master = propagation.master_id().map_or(0, u64::from);
            stat.propagation = if propagation.is_unbindable() {
                1 << 17
            } else if stat.peer_group == 0 && stat.master == 0 {
                1 << 18
            } else {
                u64::from(stat.master != 0) << 19 | u64::from(stat.peer_group != 0) << 20
            };
        }
        let mut strings = Vec::new();
        if mask & FS_TYPE != 0 {
            stat.fs_type = push_string(&mut strings, mount.fs().name())?;
        }
        if mask & MNT_ROOT != 0 {
            stat.root = push_string(&mut strings, &mount.root_dentry().path_name())?;
        }
        if mask & MNT_POINT != 0 {
            stat.point = match resolver.make_abs_path(&path) {
                super::AbsPathResult::Reachable(point) => push_string(&mut strings, &point)?,
                super::AbsPathResult::Unreachable(_) => push_string(&mut strings, "")?,
            };
        }
        if mask & MNT_NS_ID != 0 {
            stat.namespace = self.stat_id();
        }
        drop(topology);
        if mask & SB_BASIC != 0 {
            let sb = mount.fs().sb();
            stat.dev_major = sb.container_dev_id.major().get().into();
            stat.dev_minor = sb.container_dev_id.minor().get();
            stat.magic = sb.magic;
            stat.sb_flags = (mount.fs().flags()
                & (FsFlags::RDONLY | FsFlags::SYNCHRONOUS | FsFlags::DIRSYNC | FsFlags::LAZYTIME))
                .bits();
        }
        Ok((stat, strings))
    }
}

fn mount_attributes(flags: PerMountFlags) -> u64 {
    let direct = PerMountFlags::RDONLY
        | PerMountFlags::NOSUID
        | PerMountFlags::NODEV
        | PerMountFlags::NOEXEC;
    let mut bits = u64::from((flags & direct).bits());
    for (flag, attr) in [
        (PerMountFlags::NOATIME, 0x10),
        (PerMountFlags::STRICTATIME, 0x20),
        (PerMountFlags::NODIRATIME, 0x80),
        (PerMountFlags::NOSYMFOLLOW, 0x20_0000),
    ] {
        if flags.contains(flag) {
            bits |= attr;
        }
    }
    bits
}

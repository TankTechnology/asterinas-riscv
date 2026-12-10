// SPDX-License-Identifier: MPL-2.0

use super::{
    AbsPathResult, MountNamespace, Path, PathResolver, PerMountFlags,
    mount_propagation::MountTopology,
};
use crate::{fs::vfs::file_system::FsFlags, prelude::*, process::posix_thread::PosixThread};

/// The fixed part of Linux's `struct statmount` record.
///
/// String offsets are relative to the variable-length `str` region immediately
/// following this 512-byte header.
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

const STATMOUNT_SB_BASIC: u64 = 1 << 0;
const STATMOUNT_MNT_BASIC: u64 = 1 << 1;
const STATMOUNT_PROPAGATE_FROM: u64 = 1 << 2;
const STATMOUNT_MNT_ROOT: u64 = 1 << 3;
const STATMOUNT_MNT_POINT: u64 = 1 << 4;
const STATMOUNT_FS_TYPE: u64 = 1 << 5;
const STATMOUNT_MNT_NS_ID: u64 = 1 << 6;

const MS_UNBINDABLE: u64 = 1 << 17;
const MS_PRIVATE: u64 = 1 << 18;
const MS_SLAVE: u64 = 1 << 19;
const MS_SHARED: u64 = 1 << 20;

fn push_string(strings: &mut Vec<u8>, value: &str) -> Result<u32> {
    // Offset zero in the variable-length region denotes an absent string.
    if strings.is_empty() {
        strings.push(0);
    }
    let offset = u32::try_from(strings.len())
        .map_err(|_| errno!(EOVERFLOW, "statmount strings overflow"))?;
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
            .ok_or_else(|| errno!(ENOENT, "no such mount"))?;
        let path = Path::new_root(mount.clone());
        let is_reachable = path.is_reachable_from(resolver.root(), &topology);
        if !is_reachable {
            self.check_admin(caller)?;
        }

        let mut stat = MountStat::new_zeroed();
        let mut reported_mask = mask
            & (STATMOUNT_SB_BASIC
                | STATMOUNT_MNT_BASIC
                | STATMOUNT_MNT_ROOT
                | STATMOUNT_MNT_POINT
                | STATMOUNT_FS_TYPE
                | STATMOUNT_MNT_NS_ID);

        if mask & (STATMOUNT_MNT_BASIC | STATMOUNT_PROPAGATE_FROM) != 0 {
            let parent = mount.parent().and_then(|p| p.upgrade());
            let parent = parent.as_ref().unwrap_or(&mount);
            stat.id = mount.unique_id();
            stat.old_id = mount.id();
            stat.parent_id = parent.unique_id();
            stat.old_parent_id = parent.id();
            stat.attr = mount_attributes(mount.flags());

            let propagation = mount.propagation();
            if propagation.is_unbindable() {
                stat.propagation = MS_UNBINDABLE;
            } else {
                if let Some(peer_group_id) = propagation.peer_group_id() {
                    stat.propagation |= MS_SHARED;
                    stat.peer_group = u64::from(peer_group_id);
                }
                if let Some(master_id) = propagation.master_id() {
                    stat.propagation |= MS_SLAVE;
                    stat.master = u64::from(master_id);
                    if mask & STATMOUNT_PROPAGATE_FROM != 0 {
                        stat.propagate_from = u64::from(master_id);
                        reported_mask |= STATMOUNT_PROPAGATE_FROM;
                    }
                }
                if stat.propagation == 0 {
                    stat.propagation = MS_PRIVATE;
                }
            }
        }

        let mut strings = Vec::new();
        if mask & STATMOUNT_FS_TYPE != 0 {
            stat.fs_type = push_string(&mut strings, mount.fs().name())?;
        }
        if mask & STATMOUNT_MNT_ROOT != 0 {
            stat.root = push_string(&mut strings, &mount.root_dentry().path_name())?;
        }
        if mask & STATMOUNT_MNT_POINT != 0 {
            match resolver.make_abs_path(&path) {
                AbsPathResult::Reachable(point) => {
                    stat.point = push_string(&mut strings, &point)?;
                }
                AbsPathResult::Unreachable(_) => {
                    reported_mask &= !STATMOUNT_MNT_POINT;
                }
            }
        }
        if mask & STATMOUNT_MNT_NS_ID != 0 {
            stat.namespace = self.stat_id();
        }
        stat.mask = reported_mask;

        drop(topology);

        if mask & STATMOUNT_SB_BASIC != 0 {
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

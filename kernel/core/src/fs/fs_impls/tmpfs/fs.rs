// SPDX-License-Identifier: MPL-2.0

use crate::{
    fs::{
        file::{InodeMode, mkmod},
        fs_impls::ramfs::{self, RamFs},
        pseudofs::AnonDeviceId,
        vfs::{
            file_system::{FileSystem, SuperBlock},
            inode::RevalidationPolicy,
            registry::{FsCreationCtx, FsProperties, FsType},
        },
    },
    prelude::*,
    process::{Gid, Uid},
};

const TMPFS_MAGIC: u64 = 0x0102_1994;

/// The temporary file system (tmpfs) structure.
//
// TODO: `TmpFs` currently aliases `RamFs` and relies on `RamFs::new_tmpfs_with_root()`
// to create tmpfs-flavored ramfs instances. In the future we need to
// implement a dedicated tmpfs with tmpfs-specific features such as memory
// limits and swap support.
pub(crate) type TmpFs = RamFs;

impl TmpFs {
    /// Creates an internal tmpfs instance for memfd.
    pub(in crate::fs) fn new_tmpfs() -> Arc<Self> {
        Self::new_tmpfs_backing("tmpfs", RevalidationPolicy::empty())
    }

    /// Creates a tmpfs-backed filesystem instance with a custom filesystem name
    /// and directory-entry revalidation policy.
    pub(in crate::fs) fn new_tmpfs_backing(
        name: &'static str,
        revalidation_policy: RevalidationPolicy,
    ) -> Arc<Self> {
        Self::new_tmpfs_with_root(
            name,
            revalidation_policy,
            mkmod!(a+rx, u+w),
            (Uid::new_root(), Gid::new_root()),
        )
    }

    fn new_tmpfs_with_root(
        name: &'static str,
        revalidation_policy: RevalidationPolicy,
        root_mode: InodeMode,
        owner: (Uid, Gid),
    ) -> Arc<Self> {
        let anon_device_id = AnonDeviceId::acquire().expect("no device ID is available for tmpfs");
        let sb = {
            let mut super_block = SuperBlock::new(
                TMPFS_MAGIC,
                ramfs::BLOCK_SIZE,
                ramfs::NAME_MAX,
                anon_device_id.id(),
            );
            let max_blocks = default_max_blocks();
            let max_inodes = default_max_inodes();
            super_block.blocks = max_blocks;
            super_block.bfree = max_blocks;
            super_block.bavail = max_blocks;
            super_block.files = max_inodes;
            super_block.ffree = max_inodes;
            super_block
        };
        Self::new_with_sb(
            name,
            anon_device_id,
            sb,
            revalidation_policy,
            root_mode,
            owner,
        )
    }
}

// FIXME: These defaults are only a rough approximation for tmpfs-over-ramfs.
// A dedicated tmpfs implementation should replace them with real tmpfs limit
// and accounting semantics.
fn default_max_blocks() -> usize {
    crate::vm::mem_total() / PAGE_SIZE / 2
}
fn default_max_inodes() -> usize {
    crate::vm::mem_total() / PAGE_SIZE / 2
}

pub(super) struct TmpFsType;

impl FsType for TmpFsType {
    type Key = ();

    fn name(&self) -> &'static str {
        "tmpfs"
    }

    fn properties(&self) -> FsProperties {
        FsProperties::empty()
    }

    fn create(&self, fs_creation_ctx: &mut FsCreationCtx) -> Result<Arc<dyn FileSystem>> {
        // Initialize the root before publishing the mount. The internal devtmpfs
        // and memfd backings do not use these user-supplied mount options.
        let mut mode = mkmod!(a+rwx) | InodeMode::S_ISVTX;
        let mut uid = Uid::new_root();
        let mut gid = Gid::new_root();
        for option in fs_creation_ctx.args().unwrap_or_default().split(',') {
            let (key, value) = option.split_once('=').unwrap_or((option, ""));
            match key {
                "mode" => {
                    let bits = u32::from_str_radix(value, 8)
                        .map_err(|_| errno!(EINVAL, "invalid tmpfs mode"))?;
                    mode = InodeMode::from_bits_truncate((bits & 0o7777) as u16);
                }
                "uid" | "gid" => {
                    // Only the initial user namespace is currently supported.
                    let id = value
                        .parse::<u32>()
                        .ok()
                        .filter(|id| *id != u32::MAX)
                        .ok_or_else(|| errno!(EINVAL, "invalid tmpfs owner"))?;
                    if key == "uid" {
                        uid = Uid::new(id);
                    } else {
                        gid = Gid::new(id);
                    }
                }
                _ => {}
            }
        }
        Ok(TmpFs::new_tmpfs_with_root(
            "tmpfs",
            RevalidationPolicy::empty(),
            mode,
            (uid, gid),
        ))
    }

    fn sysnode(&self) -> Option<Arc<dyn aster_systree::SysNode>> {
        None
    }
}

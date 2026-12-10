// SPDX-License-Identifier: MPL-2.0

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps, read_i32_from},
        vfs::inode::Inode,
    },
    prelude::*,
};

/// Represents the inode at `/proc/sys/vm/drop_caches`.
pub(super) struct DropCachesFileOps;

impl DropCachesFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        // Linux marks `/proc/sys/vm/drop_caches` as write-only by the owner
        // (mode 0200, root:root).
        // Reference:
        // <https://elixir.bootlin.com/linux/v6.16.5/source/mm/drop_caches.c>
        ProcFile::new(Self, parent, mkmod!(u+w))
    }
}

impl ProcFileOps for DropCachesFileOps {
    fn read_at(&self, _offset: usize, _writer: &mut VmWriter) -> Result<usize> {
        Err(errno!(EINVAL, "drop_caches is write-only"))
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let (val, read_bytes) = read_i32_from(reader)?;

        // Only 1 (page cache), 2 (slab), and 3 (both) are valid on Linux.
        if !(1..=3).contains(&val) {
            return Err(errno!(EINVAL, "invalid drop_caches value"));
        }

        Ok(read_bytes)
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Writeback and reclaim for EXT2/EXT4 inodes.
//!
//! Inode writeback orders data and external mapping metadata before the inode
//! descriptor.

#![short_vis_path::add(ext4)]

use super::{super::Ext4, Inode, InodeInner, RawInode, io_range::Backing};
use crate::fs::ext4::{prelude::*, utils};

impl Inode {
    /// Writes inode-owned dirty data and stages its descriptor for writeback.
    ///
    /// Writes xattrs, data pages, and mapping nodes back before staging dirty
    /// inode metadata in the block group's inode-table page cache.
    pub(in ext4) fn sync_all(&self) -> Result<()> {
        let _ = self.sync_all_if_dirty()?;
        Ok(())
    }

    /// Writes dirty xattrs and data pages, staging the inode descriptor only
    /// when metadata is dirty, and returns `(data_written, meta_written)`.
    pub(in ext4) fn sync_all_if_dirty(&self) -> Result<(bool, bool)> {
        let mut meta_written = false;
        if let Some(xattr) = &self.xattr {
            xattr.flush()?;
            meta_written = true;
        }
        let fs = self.fs()?;
        let mut inner = self.inner.write();
        let data_written = inner.sync_data_pages_checked(&fs)?;
        meta_written |= inner.write_back_inode_desc_if_dirty(&fs, self.ino)?;
        Ok((data_written, meta_written))
    }

    /// Writes dirty data pages to the block device without updating or staging
    /// the inode descriptor (used for pre-allocated internal journal writes so
    /// journal commits do not re-dirty inode #8 into `pending_metadata`).
    pub(in ext4) fn sync_data_pages_only(&self) -> Result<()> {
        let fs = self.fs()?;
        let inner = self.inner.read();
        inner.sync_data_pages(&fs)
    }

    /// Resolves the static physical block extents `(logical_start, len, phys_start)`
    /// backing a pre-allocated internal journal inode so JBD2 commits can write
    /// directly to the block device without populating or scanning a 128 MiB
    /// page cache.
    pub(in ext4) fn journal_physical_extents(
        &self,
        max_blocks: u32,
    ) -> Result<Vec<(u32, u32, Ext4Bid)>> {
        let inner = self.inner.read();
        let block_manager = inner.block_manager()?;
        let mut ranges = block_manager.iter_io_ranges(0..max_blocks)?;
        let mut extents = Vec::new();
        while let Some(range) = ranges.next()? {
            let phys_start = match range.backing {
                Backing::Hole => return Err(errno!(EIO, "ext4 journal contains a hole")),
                Backing::Unwritten { physical_start } | Backing::Written { physical_start } => {
                    physical_start
                }
            };
            let len = range.logical.end.saturating_sub(range.logical.start);
            if len == 0 {
                continue;
            }
            extents.push((range.logical.start, len, phys_start));
        }
        Ok(extents)
    }

    /// Writes dirty file data and mapping nodes, then stages the inode descriptor.
    ///
    /// Writes data pages and mapping nodes back before staging dirty inode
    /// metadata in the block group's inode-table page cache. This does not flush
    /// xattrs.
    pub(in ext4) fn sync_data(&self) -> Result<()> {
        let fs = self.fs()?;
        let mut inner = self.inner.write();
        inner.sync_data_pages(&fs)?;
        inner.write_back_inode_desc(&fs, self.ino)
    }

    /// POSIX `fdatasync` fast path: flushes dirty file data pages and only
    /// stages inode/mapping metadata when size or block mapping changed.
    ///
    /// Returns `(data_written, meta_written)`.
    pub(in ext4) fn sync_data_fast(&self) -> Result<(bool, bool)> {
        let fs = self.fs()?;
        let mut inner = self.inner.write();
        let data_written = inner.sync_data_pages_checked(&fs)?;
        if inner.has_data_metadata_changes() {
            inner.write_back_inode_desc(&fs, self.ino)?;
            Ok((data_written, true))
        } else {
            Ok((data_written, false))
        }
    }

    /// Attempts final reclaim for a deleted inode.
    pub(super) fn try_reclaim_deleted_inode(&self) -> Result<bool> {
        if self.link_count() != 0 {
            return Ok(false);
        }

        let fs = self.fs()?;
        let group = fs.block_group(self.block_group_idx);
        if !group.is_inode_allocated(self.ino) {
            return Ok(false);
        }

        if let Some(xattr) = self.xattr.as_ref() {
            xattr.delete_xattr_block()?;
        }

        let mut inner = self.inner.write();
        let old_size = inner.file_size();
        let block_manager = inner.block_manager().ok().cloned();
        if block_manager.is_some() {
            inner.resize_page_cache(0, old_size)?;
        }
        inner.set_dtime(utils::now());
        inner.set_file_size(0);
        inner.set_file_acl(0);
        // The descriptor's sector count may predate allocations made since
        // its last writeback. Reclaim through the authoritative mapping even
        // when that descriptor still reports an empty file.
        if let Some(block_manager) = block_manager {
            block_manager.truncate_to_byte_len(0)?;
        }
        inner.write_back_inode_desc(&fs, self.ino)?;

        fs.free_inode(self.ino, self.type_)?;
        Ok(true)
    }
}

impl InodeInner {
    /// Writes dirty mapping nodes before staging the inode descriptor in page cache.
    ///
    /// Also handles dirty external nodes when the inode-resident mapping is
    /// clean. A mapping writeback error leaves the descriptor unstaged and dirty
    /// state available for retry. Successful staging clears inode-local dirty
    /// flags; the block group remains responsible for flushing the inode table.
    pub(super) fn write_back_inode_desc(&mut self, fs: &Ext4, ino: Ext4Ino) -> Result<()> {
        let _ = self.write_back_inode_desc_if_dirty(fs, ino)?;
        Ok(())
    }

    pub(super) fn write_back_inode_desc_if_dirty(
        &mut self,
        fs: &Ext4,
        ino: Ext4Ino,
    ) -> Result<bool> {
        let raw_block_ptrs = self.raw_block_ptrs();
        let mapping_changed = self.desc.block_ptrs != raw_block_ptrs.block_ptrs
            || self.desc.sector_count != raw_block_ptrs.sector_count;
        if !self.is_dirty() && !mapping_changed {
            return Ok(false);
        }

        self.sync_mapping_metadata()?;
        let raw_block_ptrs = self.raw_block_ptrs();
        self.desc.block_ptrs = raw_block_ptrs.block_ptrs;
        self.desc.sector_count = raw_block_ptrs.sector_count;

        let raw_inode = RawInode::from(&*self.desc);
        fs.write_back_inode_desc(ino, &raw_inode)?;
        self.clear_dirty();
        Ok(true)
    }

    fn sync_data_pages(&self, fs: &Ext4) -> Result<()> {
        let _ = self.sync_data_pages_checked(fs)?;
        Ok(())
    }

    fn sync_data_pages_checked(&self, fs: &Ext4) -> Result<bool> {
        let file_size = self.file_size();
        if file_size == 0 {
            return Ok(false);
        }

        // Flush dirty data pages in [0, file_size) and wait for completion.
        // On journaled mounts, directory blocks are metadata and must be staged
        // into the pending JBD2 transaction rather than written directly home.
        match &self.payload {
            super::InodePayload::DataBacked {
                page_cache,
                block_manager,
            } => {
                if self.desc.type_ == InodeType::Dir && fs.has_journal() {
                    // Directory mutations always mark the inode descriptor or
                    // block-mapping metadata dirty; skip clean cached directories
                    // so `fsync()` does not re-journal every cached directory on
                    // the filesystem.
                    if !self.is_dirty() && !block_manager.has_dirty_metadata() {
                        return Ok(false);
                    }
                    let num_blocks = file_size.div_ceil(BLOCK_SIZE);
                    let end = u32::try_from(num_blocks)
                        .map_err(|_| errno!(EIO, "directory block index overflow"))?;
                    let mut ranges = block_manager.iter_io_ranges(0..end)?;
                    let mut payload = vec![0u8; BLOCK_SIZE];
                    let mut staged = false;
                    while let Some(range) = ranges.next()? {
                        let physical_start = match range.backing {
                            Backing::Hole => continue,
                            Backing::Unwritten { physical_start }
                            | Backing::Written { physical_start } => physical_start,
                        };
                        for (idx, logical) in range.logical.enumerate() {
                            page_cache.read_bytes(logical as usize * BLOCK_SIZE, &mut payload)?;
                            fs.stage_metadata_block(physical_start + idx as u32, &payload);
                            staged = true;
                        }
                    }
                    return Ok(staged);
                }
                page_cache.flush_range_checked(0..file_size)
            }
            _ => Ok(false),
        }
    }

    fn sync_mapping_metadata(&self) -> Result<()> {
        match &self.payload {
            super::InodePayload::DataBacked { block_manager, .. } => block_manager.sync_metadata(),
            _ => Ok(()),
        }
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use crate::fs::ext4::{
        fs::MountFlavor,
        inode::block_mapping::AllocationMode,
        test_utils::{ExtFixtureBuilder, create_file},
    };

    #[ktest]
    fn extent_inode_publication_waits_for_nodes_and_drop_reclaims_storage() {
        crate::time::clocks::init_for_ktest();
        let f = ExtFixtureBuilder::new(1, 2048)
            .with_mount_flavor(MountFlavor::Ext4)
            .with_free_blocks(64, 64)
            .with_free_inodes(1000, 1000)
            .with_group0_used_dirs(1)
            .build()
            .unwrap();
        let file = create_file(&f.root(), "publish");
        let ino = file.ino;
        let mapping = file.inner.read().block_manager().unwrap().clone();
        for i in 0..5 {
            mapping
                .allocate_range_blocks(i * 3, i * 3 + 1, AllocationMode::Unwritten)
                .unwrap();
        }
        let root = mapping.raw_block_ptrs().block_ptrs;
        let bid = root[4];
        f.disk.fail_write_block(Some(bid as usize));
        assert!(
            file.inner
                .write()
                .write_back_inode_desc(&f.fs, ino)
                .is_err()
        );
        assert!(mapping.has_dirty_metadata());
        let group = f.fs.block_group(0);
        group.sync_inode_table().unwrap();
        assert_ne!(
            group.read_inode_desc((ino - 1) as u16).unwrap().block_ptrs,
            root
        );
        f.disk.fail_write_block(None);
        file.inner
            .write()
            .write_back_inode_desc(&f.fs, ino)
            .unwrap();
        assert_eq!(
            group.read_inode_desc((ino - 1) as u16).unwrap().block_ptrs,
            root
        );
        assert!(!mapping.has_dirty_metadata());
        // Converting an external leaf changes neither the root nor sector count.
        // Both sync entry points must still flush it when the descriptor is clean.
        for logical in [0, 3] {
            mapping.mark_direct_written(logical, logical + 1).unwrap();
            assert!(!mapping.is_inode_dirty());
            assert!(!file.inner.read().desc.is_dirty());
            assert!(mapping.has_dirty_metadata());
            let writes = f.disk.block_writes(bid as usize);
            f.disk.fail_write_block(Some(bid as usize));
            let sync = || {
                if logical == 0 {
                    file.sync_data()
                } else {
                    file.sync_all()
                }
            };
            assert!(sync().is_err());
            assert!(mapping.has_dirty_metadata());
            f.disk.fail_write_block(None);
            sync().unwrap();
            assert_eq!(f.disk.block_writes(bid as usize), writes + 2);
            assert!(!mapping.has_dirty_metadata());
        }
        let free = f.fs.super_block().read_state().free_blocks_count();
        file.inner.write().desc.link_count = 0;
        drop(group.remove_inode(ino));
        drop(file);
        assert!(!group.is_inode_allocated(ino));
        assert_eq!(
            f.fs.super_block().read_state().free_blocks_count(),
            free + 6
        );
    }
}

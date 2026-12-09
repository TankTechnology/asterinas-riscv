// SPDX-License-Identifier: MPL-2.0

//! Writeback and reclaim for ext2 inodes.
//!
//! This module contains the inode paths that make in-memory state durable and
//! reclaim deleted inodes. Writeback must keep xattrs, data pages, indirect
//! metadata, and inode-table state ordered consistently; reclaim must release
//! all storage owned by a zero-link inode exactly once.

use super::{super::Ext2, Inode, InodeInner, RawInode};
use crate::fs::ext2::{prelude::*, utils};

impl Inode {
    /// Returns whether the inode owns metadata that a filesystem-wide sync must
    /// write back before the next metadata transaction is committed.
    ///
    /// Data pages alone do not count. A commit only publishes the inode table
    /// ranges and allocation bitmaps that dirty inodes staged; an inode with a
    /// clean descriptor and no new blocks allocated contributes nothing to
    /// that transaction, so skipping its data writeback cannot expose a
    /// descriptor that points at missing data. Data durability for such an
    /// inode is the job of that inode's own `fsync`/`fdatasync`.
    pub(in crate::fs::fs_impls::ext2) fn has_pending_metadata(&self) -> bool {
        self.inner.read().is_dirty() || self.xattr.as_ref().is_some_and(|xattr| xattr.is_dirty())
    }

    /// Flushes all dirty state owned by the inode.
    ///
    /// Writes xattrs, data pages, and indirect blocks back before staging dirty
    /// inode metadata in the block group's inode-table page cache.
    pub(in crate::fs::fs_impls::ext2) fn sync_all(&self) -> Result<()> {
        let fs = self.fs()?;
        let mut inner = self.inner.write();
        self.sync_locked_inode(&fs, &mut inner)
    }

    // fdatasync can publish the same inode-table record as fsync, including a
    // new EA pointer. Serialize the pointer and the corresponding EA flush.
    fn sync_locked_inode(&self, fs: &Ext2, inner: &mut InodeInner) -> Result<()> {
        if let Some(xattr) = &self.xattr {
            xattr.flush()?;
        }
        fs.sync_new_allocations()?;
        inner.sync_data_pages(fs)?;
        inner.sync_indirect_blocks()?;
        inner.write_back_inode_desc(fs, self.ino)
    }

    /// Flushes dirty file data and the metadata required to retrieve it.
    pub(in crate::fs::fs_impls::ext2) fn sync_data(&self) -> Result<()> {
        self.sync_all()
    }

    /// Best-effort non-blocking eviction of clean, unmapped page-cache frames.
    pub(in crate::fs::fs_impls::ext2) fn try_reclaim_clean_pages(&self, max_pages: usize) -> usize {
        if self.type_ != InodeType::File || max_pages == 0 {
            return 0;
        }
        let Some(inner) = self.inner.try_write() else {
            return 0;
        };
        let Some(cache) = inner.page_cache_clone() else {
            return 0;
        };
        cache.try_evict_unmapped_clean_pages(max_pages)
    }

    /// Attempts final reclaim for a deleted inode.
    pub(super) fn try_reclaim_deleted_inode(&self) -> Result<bool> {
        if self.link_count() != 0 {
            return Ok(false);
        }

        let fs = self.fs()?;
        if fs
            .fs_flags()
            .contains(crate::fs::vfs::file_system::FsFlags::RDONLY)
        {
            return Ok(false);
        }
        // An unlinked inode is absent from the inode-cache sweep. Its block
        // releases can join a sync only after the cleared inode is staged.
        let _reclaim_guard = (!fs.has_journal()).then(|| fs.reclaim_capture_lock.lock());
        let group = fs.block_group(self.block_group_idx);
        if !group.is_inode_allocated(self.ino)? {
            return Ok(false);
        }

        let mut inner = self.inner.write();
        if let Some(xattr) = self.xattr.as_ref() {
            xattr.ensure_private_block()?;
        }
        let result = self.reclaim_inode_storage(&fs, &mut inner);
        if result.is_err() && _reclaim_guard.is_some() {
            fs.mark_ordered_reclaim_failed();
        }
        result.map(|()| true)
    }

    fn reclaim_inode_storage(&self, fs: &Ext2, inner: &mut InodeInner) -> Result<()> {
        let old_size = inner.file_size();
        let block_manager = inner.block_manager().ok().cloned();
        if block_manager.is_some() {
            inner.resize_page_cache(0, old_size)?;
        }
        if let Some(block_manager) = block_manager {
            block_manager.truncate_to_byte_len(0)?;
        }
        if let Some(xattr) = self.xattr.as_ref() {
            xattr.delete_xattr_block()?;
        }
        inner.set_dtime(utils::now());
        inner.set_file_size(0);
        inner.set_file_acl(0)?;
        inner.write_back_inode_desc(fs, self.ino)?;
        fs.free_inode(self.ino, self.type_)
    }
}

impl InodeInner {
    /// Serializes the descriptor to inode-table page cache if dirty and clears dirty state.
    pub(super) fn write_back_inode_desc(&mut self, fs: &Ext2, ino: Ext2Ino) -> Result<()> {
        if !self.is_dirty() {
            return Ok(());
        }

        let raw_block_ptrs = self.raw_block_ptrs();
        self.desc.block_ptrs = raw_block_ptrs.block_ptrs;
        self.desc.sector_count = raw_block_ptrs.sector_count;

        let raw_inode = RawInode::from(&*self.desc);
        fs.write_back_inode_desc(ino, &raw_inode)?;
        self.clear_dirty();
        Ok(())
    }

    /// Stages inode metadata without publishing a standalone journal
    /// transaction.  Deletion must be ordered with the parent directory
    /// update; publishing the zero-link inode first can leave an allocation
    /// leak if the directory transaction is interrupted.
    pub(super) fn stage_inode_desc(&mut self, fs: &Ext2, ino: Ext2Ino) -> Result<()> {
        if !self.is_dirty() {
            return Ok(());
        }

        let raw_block_ptrs = self.raw_block_ptrs();
        self.desc.block_ptrs = raw_block_ptrs.block_ptrs;
        self.desc.sector_count = raw_block_ptrs.sector_count;

        let raw_inode = RawInode::from(&*self.desc);
        fs.stage_inode_desc(ino, &raw_inode)?;
        self.clear_dirty();
        Ok(())
    }

    fn sync_data_pages(&self, fs: &Ext2) -> Result<()> {
        let file_size = self.file_size();
        if file_size == 0 {
            return Ok(());
        }

        if self.inode_type() == InodeType::Dir && fs.has_journal() {
            return Ok(());
        }

        // Flush dirty data pages in [0, file_size) and wait for completion.
        match &self.payload {
            super::InodePayload::DataBacked { page_cache, .. } => {
                page_cache.flush_range(0..file_size)
            }
            _ => Ok(()),
        }
    }

    pub(super) fn sync_indirect_blocks(&self) -> Result<()> {
        match &self.payload {
            super::InodePayload::DataBacked { block_manager, .. } => {
                block_manager.sync_indirect_blocks()
            }
            _ => Ok(()),
        }
    }
}

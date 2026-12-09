// SPDX-License-Identifier: MPL-2.0

//! An independent allocation domain within an ext2 filesystem.
//!
//! An ext2 volume is partitioned into equally sized block groups so that
//! related blocks and inodes can be allocated close together on disk,
//! reducing seek distance and improving locality.
//!
//! # Invariants
//!
//! - All group-local bitmap indices fit in `u16` because the superblock
//!   enforces `nr_blocks_per_group <= block_size * 8` (max 32768 for 4 KiB
//!   blocks), and `nr_inodes_per_group` is similarly bounded.
//! - The group descriptor and both bitmaps are protected by a single
//!   `RwMutex`. Block and inode allocation/free update bitmaps and group
//!   counters in one critical section.
//! - Metadata block pointers (block bitmap, inode bitmap, inode table)
//!   are validated at mount time and are guaranteed to lie within the
//!   group's block range and be marked as allocated.
//!
//! # Locking
//!
//! `BlockGroup` uses two independent locks:
//!
//! - `metadata` — protects the group descriptor and both allocation
//!   bitmaps. Held briefly during alloc/free operations.
//! - `inode_cache` — protects the per-group live inode map. Uses
//!   double-checked locking (read then promote to write on miss).

use core::{fmt, mem};

use aster_block::bio::BioCompleteFn;
use ostd::const_assert;

use super::{
    fs::Ext2,
    inode::{Inode, InodeDesc, RawInode},
    prelude::*,
    super_block::{FeatureCompatSet, FeatureInCompatSet, SuperBlock},
};
use crate::fs::utils::IdBitmap;

/// Represents one block group in an ext2 filesystem.
///
/// A block group is a filesystem-local allocation domain with its own block
/// bitmap, inode bitmap, and inode table. Keeping related blocks and inodes in
/// the same group improves locality on disk.
pub(super) struct BlockGroup {
    /// Block group index (0-based).
    group_idx: usize,
    /// Group descriptor and bitmaps, protected by a single lock.
    metadata: RwMutex<BlockGroupMetadata>,
    ordered_writeback: bool,
    /// Backing block device (shared with `Ext2` and other groups).
    block_device: Arc<dyn BlockDevice>,
    /// Cached geometry: first filesystem-wide block number of this group.
    first_block: u32,
    /// Cached geometry: last filesystem-wide block number of this group.
    last_block: u32,
    /// Cached geometry: inode table blocks per group.
    nr_inode_table_blocks_per_group: u32,
    /// On-disk group descriptor size.
    group_desc_size: usize,
    /// Cached geometry: inodes per group.
    nr_inodes_per_group: u32,
    /// Number of valid inode IDs in this group (the last group can be short).
    nr_inodes_in_group: u32,
    /// Cached geometry: inode size in bytes.
    inode_size: usize,
    /// Inode table page cache backend.
    _inode_table_backend: Arc<InodeTableBackend>,
    /// Inode table page cache.
    inode_table_cache: PageCache,
    /// Byte range of the inode table that has been written since the last
    /// flush. `fsync` used to flush the whole table of every group, which on a
    /// 4 GiB image scans ~256 MiB of page cache per call; track the dirty range
    /// so a one-inode update costs one inode-sized flush.
    inode_table_dirty: RwMutex<Option<Range<usize>>>,
    /// Per-group inode cache keyed by group-local inode index.
    ///
    /// Ext2 keeps this cache locally because the VFS layer does not provide
    /// a shared inode cache for filesystem implementations.
    inode_cache: RwMutex<BTreeMap<u16, Arc<Inode>>>,
}

impl Debug for BlockGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockGroup")
            .field("group_idx", &self.group_idx)
            .finish()
    }
}

impl BlockGroup {
    /// Loads a block group from the descriptor table.
    ///
    /// Caches per-group geometry from `SuperBlock` at load time.
    pub(super) fn load(
        group_descs: &USegment,
        group_idx: usize,
        sb: &SuperBlock,
        block_device: Arc<dyn BlockDevice>,
    ) -> Result<Self> {
        let offset = group_idx * sb.group_desc_size();
        let raw_group = group_descs
            .read_val::<RawBlockGroup>(offset)
            .map_err(|_| Error::with_message(Errno::EIO, "failed to read group descriptor"))?;
        validate_64bit_descriptor(group_descs, offset, sb)?;
        let group_desc = BlockGroupDesc::from(raw_group);

        // Cache geometry from `SuperBlock` at load time.
        let first_block_no = sb.group_first_block_no(group_idx);
        let last_block_no = sb.group_last_block_no(group_idx);
        let nr_inode_table_blocks_per_group = sb.nr_inode_table_blocks_per_group();
        let nr_inodes_per_group = sb.nr_inodes_per_group();
        let nr_block_groups = sb.nr_block_groups() as usize;
        let nr_inodes_in_group = if group_idx == nr_block_groups - 1 {
            sb.total_inodes() - (group_idx as u32) * nr_inodes_per_group
        } else {
            nr_inodes_per_group
        };
        let inode_size = sb.inode_size();

        group_desc.validate_free_counts(last_block_no - first_block_no + 1, nr_inodes_in_group)?;

        // Defer reading and validating block/inode bitmaps until the group's
        // allocation state is first consulted (`ensure_bitmaps_loaded`).
        let block_capacity = (last_block_no - first_block_no + 1) as u16;
        let inode_capacity = nr_inodes_in_group as u16;
        let block_bitmap =
            IdBitmap::from_buf(vec![0u8; BLOCK_SIZE].into_boxed_slice(), block_capacity);
        let inode_bitmap =
            IdBitmap::from_buf(vec![0u8; BLOCK_SIZE].into_boxed_slice(), inode_capacity);

        // Create `PageCache` for inode table backed by `InodeTableBackend`.
        let raw_inodes_size = (nr_inodes_per_group as usize) * inode_size;
        let backend = Arc::new(InodeTableBackend {
            inode_table_bid: group_desc.inode_table_bid,
            raw_inodes_size,
            block_device: block_device.clone(),
        });
        let inode_table_cache =
            PageCache::new_with_backend(raw_inodes_size, Arc::downgrade(&backend) as _)?;

        Ok(Self {
            group_idx,
            metadata: RwMutex::new(BlockGroupMetadata {
                desc: Dirty::new(group_desc),
                block_bitmap: Dirty::new(block_bitmap),
                inode_bitmap: Dirty::new(inode_bitmap),
                bitmaps_loaded: false,
                block_frees: DeferredFrees::default(),
                inode_frees: DeferredFrees::default(),
                directory_frees: DeferredFrees::default(),
                new_allocations: false,
            }),
            ordered_writeback: !sb.feature_compat().contains(FeatureCompatSet::HAS_JOURNAL),
            block_device,
            first_block: first_block_no,
            last_block: last_block_no,
            nr_inode_table_blocks_per_group,
            group_desc_size: sb.group_desc_size(),
            nr_inodes_per_group,
            nr_inodes_in_group,
            inode_size,
            _inode_table_backend: backend,
            inode_table_cache,
            inode_table_dirty: RwMutex::new(None),
            inode_cache: RwMutex::new(BTreeMap::new()),
        })
    }

    /// Returns the block group index.
    pub(super) fn group_idx(&self) -> usize {
        self.group_idx
    }

    /// Reloads metadata caches after an on-disk journal replay.
    pub(super) fn refresh_after_recovery(&self, sb: &SuperBlock) -> Result<()> {
        let descriptor_offset = Bid::new(sb.group_descriptors_bid(0) as u64).to_offset()
            + self.group_idx * sb.group_desc_size();
        let raw_group = self
            .block_device
            .read_val::<RawBlockGroup>(descriptor_offset)?;
        validate_64bit_descriptor_from_device(&*self.block_device, descriptor_offset, sb)?;
        let group_desc = BlockGroupDesc::from(raw_group);
        let block_bitmap = Self::load_block_bitmap(
            self.block_device.as_ref(),
            self.first_block,
            self.last_block,
            &group_desc,
        )?;
        let nr_inodes_in_group = self.nr_inodes_in_group;
        let inode_bitmap =
            Self::load_inode_bitmap(self.block_device.as_ref(), nr_inodes_in_group, &group_desc)?;
        group_desc
            .validate_free_counts(self.last_block - self.first_block + 1, nr_inodes_in_group)?;
        group_desc.validate_metadata_blocks(
            &block_bitmap,
            self.first_block,
            self.last_block,
            sb.nr_inode_table_blocks_per_group(),
        )?;

        {
            let mut metadata = self.metadata.write();
            metadata.desc = Dirty::new(group_desc);
            metadata.block_bitmap = Dirty::new(block_bitmap);
            metadata.inode_bitmap = Dirty::new(inode_bitmap);
            metadata.bitmaps_loaded = true;
            metadata.block_frees = DeferredFrees::default();
            metadata.inode_frees = DeferredFrees::default();
            metadata.directory_frees = DeferredFrees::default();
            metadata.new_allocations = false;
        }
        self.inode_table_cache
            .invalidate_range(0..self.nr_inodes_per_group as usize * self.inode_size)?;
        self.inode_cache.write().clear();
        Ok(())
    }

    /// Loads and validates this group's block and inode bitmaps on first use.
    pub(super) fn ensure_bitmaps_loaded(&self) -> Result<()> {
        if self.metadata.read().bitmaps_loaded {
            return Ok(());
        }

        let group_desc = *self.metadata.read().desc;
        let block_bitmap = Self::load_block_bitmap(
            self.block_device.as_ref(),
            self.first_block,
            self.last_block,
            &group_desc,
        )?;
        let inode_bitmap = Self::load_inode_bitmap(
            self.block_device.as_ref(),
            self.nr_inodes_in_group,
            &group_desc,
        )?;
        group_desc.validate_metadata_blocks(
            &block_bitmap,
            self.first_block,
            self.last_block,
            self.nr_inode_table_blocks_per_group,
        )?;

        let mut metadata = self.metadata.write();
        if !metadata.bitmaps_loaded {
            metadata.block_bitmap = Dirty::new(block_bitmap);
            metadata.inode_bitmap = Dirty::new(inode_bitmap);
            metadata.bitmaps_loaded = true;
        }
        Ok(())
    }

    /// Returns whether an inode is marked allocated in this group.
    pub(super) fn is_inode_allocated(&self, ino: Ext2Ino) -> Result<bool> {
        self.ensure_bitmaps_loaded()?;
        let inode_idx = self.inode_idx_in_group(ino);
        Ok(self.metadata.read().inode_bitmap.is_allocated(inode_idx))
    }

    /// Looks up an allocated inode by inode number.
    pub(super) fn lookup_inode(&self, ino: Ext2Ino, fs: Weak<Ext2>) -> Result<Arc<Inode>> {
        let inode_idx = self.inode_idx_in_group(ino);

        // Fast path: cache hit under read lock.
        if let Some(inode) = self.inode_cache.read().get(&inode_idx) {
            return Ok(inode.clone());
        }

        // Slow path: check allocation bitmap, then load from disk.
        if !self.is_inode_allocated(ino)? {
            return_errno!(Errno::ENOENT);
        }

        // Revalidate under write lock since another thread may have inserted
        // the inode between the read and write lock acquisition.
        let mut inode_cache = self.inode_cache.write();
        if let Some(inode) = inode_cache.get(&inode_idx) {
            return Ok(inode.clone());
        }

        let inode_desc = self.read_inode_desc(inode_idx)?;
        let inode_desc = Dirty::new(inode_desc);
        let inode = Inode::new(ino, inode_desc.type_(), inode_desc, self.group_idx, fs);
        inode_cache.insert(inode_idx, inode.clone());
        Ok(inode)
    }

    /// Inserts an inode into this group's in-memory cache.
    pub(super) fn insert_inode(&self, inode: Arc<Inode>) {
        let inode_idx = self.inode_idx_in_group(inode.ino());
        self.inode_cache.write().insert(inode_idx, inode);
    }

    /// Removes an inode from this group's in-memory cache.
    pub(super) fn remove_inode(&self, ino: Ext2Ino) -> Option<Arc<Inode>> {
        let inode_idx = self.inode_idx_in_group(ino);
        self.inode_cache.write().remove(&inode_idx)
    }

    /// Best-effort reclamation of clean, unmapped data pages from cached file inodes.
    pub(super) fn reclaim_clean_pages(&self, max_pages: usize) -> usize {
        if max_pages == 0 {
            return 0;
        }
        let inodes: Vec<Arc<Inode>> = self
            .inode_cache
            .read()
            .values()
            .filter(|inode| inode.inode_type() == InodeType::File)
            .cloned()
            .collect();
        let mut remaining = max_pages;
        let mut reclaimed_total = 0usize;
        for inode in inodes {
            if remaining == 0 {
                break;
            }
            let reclaimed = inode.try_reclaim_clean_pages(remaining);
            reclaimed_total = reclaimed_total.saturating_add(reclaimed);
            remaining = remaining.saturating_sub(reclaimed);
        }
        reclaimed_total
    }

    pub(super) fn sync_inodes_without_table(&self) -> Result<bool> {
        // Inodes whose metadata is clean contribute no descriptor and no
        // allocation to the pending transaction, so writing their data back
        // here is not needed for `data=ordered`; durability of their data is
        // their own `fsync`'s job. Skipping them keeps a repeated fsync of one
        // file O(1) instead of O(cached inodes).
        let inodes: Vec<Arc<Inode>> = self.inode_cache.read().values().cloned().collect();
        let mut synced_any = false;
        for inode in inodes {
            if inode.has_pending_metadata() {
                inode.sync_all()?;
                synced_any = true;
            }
        }
        Ok(synced_any)
    }

    /// Syncs the dirty part of the inode table back to disk.
    ///
    /// Returns `Ok(true)` if dirty inode-table pages were written back.
    pub(super) fn sync_inode_table(&self) -> Result<bool> {
        // Take the range under the lock. A writer that dirties the table after
        // this point records a fresh range for the next sync, so no update is
        // lost and no caller has to walk the whole table.
        let Some(range) = self.inode_table_dirty.write().take() else {
            return Ok(false);
        };
        if let Err(error) = self.inode_table_cache.flush_range(range.clone()) {
            // Put the range back so a later sync retries it, merged with any
            // range a concurrent writer recorded in the meantime.
            let mut dirty = self.inode_table_dirty.write();
            let merged = match dirty.take() {
                Some(pending) => pending.start.min(range.start)..pending.end.max(range.end),
                None => range,
            };
            *dirty = Some(merged);
            return Err(error);
        }
        Ok(true)
    }

    /// Records that `[offset, offset + len)` of the inode table has changed.
    fn mark_inode_table_dirty(&self, offset: usize, len: usize) {
        let mut dirty = self.inode_table_dirty.write();
        let new = offset..offset + len;
        let merged = match dirty.take() {
            Some(range) => range.start.min(new.start)..range.end.max(new.end),
            None => new,
        };
        *dirty = Some(merged);
    }

    /// Returns a read guard over the combined group metadata.
    #[cfg(ktest)]
    pub(super) fn metadata(&self) -> RwMutexReadGuard<'_, BlockGroupMetadata> {
        let _ = self.ensure_bitmaps_loaded();
        self.metadata.read()
    }

    /// Returns the first filesystem-wide block number of this group.
    pub(super) fn first_block(&self) -> u32 {
        self.first_block
    }

    /// Returns the last filesystem-wide block number of this group.
    pub(super) fn last_block(&self) -> u32 {
        self.last_block
    }

    /// Returns the number of free blocks in this group.
    pub(super) fn free_blocks_count(&self) -> u16 {
        self.metadata.read().desc.free_blocks_count
    }

    /// Returns the number of free inodes in this group.
    pub(super) fn free_inodes_count(&self) -> u16 {
        self.metadata.read().desc.free_inodes_count
    }

    /// Returns whether the group descriptor has been modified since the last writeback.
    pub(super) fn is_desc_dirty(&self) -> bool {
        self.metadata.read().desc.is_dirty()
    }

    /// Attempts to allocate up to `count` contiguous blocks within this group.
    ///
    /// Returns `Ok(range)` with filesystem-wide block numbers on success, or an empty range
    /// if no allocatable blocks are available. Returns `Err(EIO)` on bitmap corruption.
    pub(super) fn alloc_blocks(&self, count: u32, sb_free_blocks: u32) -> Result<Range<Ext2Bid>> {
        self.ensure_bitmaps_loaded()?;
        let group_size = self.last_block - self.first_block + 1;
        debug_assert!(group_size <= IdBitmap::capacity() as u32);

        let mut metadata = self.metadata.write();

        let mut requested_count = count
            .min(group_size)
            .min(metadata.desc.free_blocks_count as u32)
            .min(sb_free_blocks) as u16;

        // TODO: Improve bitmap allocation to reduce fragmentation (e.g., find the
        // first free block directly instead of retrying with smaller counts).
        let mut allocated_range = None;
        while requested_count > 0 {
            let BlockGroupMetadata {
                block_bitmap,
                block_frees,
                ..
            } = &mut *metadata;
            let candidate_range = if block_frees.is_empty() {
                block_bitmap.alloc_consecutive(requested_count)
            } else {
                block_bitmap
                    .alloc_consecutive_excluding(requested_count, |id| block_frees.contains(id))
            };
            if candidate_range.is_some() {
                allocated_range = candidate_range;
                break;
            }
            requested_count /= 2;
        }

        let Some(range) = allocated_range else {
            if metadata.desc.free_blocks_count > 0 && metadata.block_frees.is_empty() {
                return_errno_with_message!(Errno::EIO, "block bitmap corruption detected");
            }
            return Ok(0..0);
        };

        let range_start = range.start as u32;
        let alloc_count = range.len() as u32;

        let abs_range =
            (self.first_block + range_start)..(self.first_block + range_start + alloc_count);
        if self.overlaps_system_zone_with(&metadata.desc, abs_range)
            || (metadata.desc.free_blocks_count as u32) < alloc_count
            || sb_free_blocks < alloc_count
        {
            metadata.block_bitmap.free_consecutive(range);
            return_errno_with_message!(Errno::EIO, "block bitmap corruption detected");
        }

        let alloc_count = alloc_count as u16;
        debug_assert!(metadata.desc.free_blocks_count >= alloc_count);
        metadata.desc.free_blocks_count -= alloc_count;
        metadata.new_allocations |= self.ordered_writeback;

        let range_start_block = self.first_block + range.start as u32;
        let range_end_block = self.first_block + range.end as u32;
        Ok(range_start_block..range_end_block)
    }

    /// Frees a range of blocks within this group.
    ///
    /// Frees a contiguous range of group-relative block bits.
    /// All bits and the resulting counter are checked before any bit changes.
    pub(super) fn free_blocks(&self, bit_range: Range<u32>) -> Result<u32> {
        self.ensure_bitmaps_loaded()?;
        let mut metadata = self.metadata.write();
        let new_free_count = self.checked_free_block_count(&metadata, &bit_range)?;
        for block_bit in bit_range.start as u16..bit_range.end as u16 {
            metadata.block_bitmap.free(block_bit);
        }

        if self.ordered_writeback {
            metadata
                .block_frees
                .record(bit_range.start as u16..bit_range.end as u16);
        }
        // The logical bitmap and free count change before their disk copies.
        metadata.desc.free_blocks_count = new_free_count;
        Ok(bit_range.len() as u32)
    }

    /// Checks a range before a filesystem-wide free that spans groups.
    pub(super) fn validate_free_blocks(&self, bit_range: Range<u32>) -> Result<()> {
        self.ensure_bitmaps_loaded()?;
        self.checked_free_block_count(&self.metadata.read(), &bit_range)?;
        Ok(())
    }

    fn checked_free_block_count(
        &self,
        metadata: &BlockGroupMetadata,
        bit_range: &Range<u32>,
    ) -> Result<u16> {
        let group_size = self.last_block - self.first_block + 1;
        if bit_range.start >= bit_range.end || bit_range.end > group_size {
            return_errno_with_message!(Errno::EIO, "freeing blocks outside block group");
        }
        let abs_range = (self.first_block + bit_range.start)..(self.first_block + bit_range.end);
        if self.overlaps_system_zone_with(&metadata.desc, abs_range) {
            return_errno_with_message!(Errno::EIO, "freeing blocks in system zone");
        }
        let count = bit_range.len() as u16;
        let new_free_count = metadata
            .desc
            .free_blocks_count
            .checked_add(count)
            .filter(|&count| count as u32 <= group_size)
            .ok_or_else(|| Error::with_message(Errno::EIO, "free block count overflow in group"))?;
        for bit in bit_range.start as u16..bit_range.end as u16 {
            if !metadata.block_bitmap.is_allocated(bit) {
                error!(
                    "free_blocks: refusing to free already-free block {}",
                    self.first_block + bit as u32
                );
                return_errno_with_message!(Errno::EIO, "freeing an already-free block");
            }
        }
        Ok(new_free_count)
    }

    /// Attempts to allocate one inode within this group.
    ///
    /// Returns `Some(inode_idx)` with the 0-based group-relative inode index,
    /// or `None` if no free inode is available in this group.
    pub(super) fn alloc_ino(&self, inode_type: InodeType) -> Result<Option<Ext2Ino>> {
        self.ensure_bitmaps_loaded()?;
        let mut metadata = self.metadata.write();

        if metadata.desc.free_inodes_count == 0 {
            if !metadata.inode_bitmap.is_full() {
                return_errno_with_message!(
                    Errno::EIO,
                    "inode bitmap disagrees with free inode count"
                );
            }
            return Ok(None);
        }
        if inode_type.is_directory() && metadata.desc.used_dirs_count == u16::MAX {
            return_errno_with_message!(Errno::EIO, "group used directory counter overflow");
        }

        if metadata.inode_bitmap.is_full() {
            return_errno_with_message!(Errno::EIO, "inode bitmap disagrees with free inode count");
        }
        let BlockGroupMetadata {
            inode_bitmap,
            inode_frees,
            ..
        } = &mut *metadata;
        let inode_idx = if inode_frees.is_empty() {
            inode_bitmap.alloc()
        } else {
            inode_bitmap
                .alloc_consecutive_excluding(1, |id| inode_frees.contains(id))
                .map(|range| range.start)
        };
        let Some(inode_idx) = inode_idx else {
            return Ok(None);
        };
        metadata.new_allocations |= self.ordered_writeback;

        metadata.desc.free_inodes_count = metadata
            .desc
            .free_inodes_count
            .checked_sub(1)
            .ok_or_else(|| Error::with_message(Errno::EIO, "group free inode counter underflow"))?;
        if inode_type.is_directory() {
            metadata.desc.used_dirs_count += 1;
        }

        Ok(Some(inode_idx as Ext2Ino))
    }

    /// Frees one inode within this group.
    ///
    /// Returns an error if the inode was already free.
    pub(super) fn free_inode(&self, ino: Ext2Ino, inode_type: InodeType) -> Result<()> {
        self.ensure_bitmaps_loaded()?;
        let inode_idx = self.inode_idx_in_group(ino);
        let mut metadata = self.metadata.write();

        if !metadata.inode_bitmap.is_allocated(inode_idx) {
            error!("free_inode: refusing to free already-free inode {}", ino);
            return_errno_with_message!(Errno::EIO, "freeing an already-free inode");
        }

        let free_inodes_count = metadata
            .desc
            .free_inodes_count
            .checked_add(1)
            .filter(|&count| count as u32 <= self.nr_inodes_in_group)
            .ok_or_else(|| Error::with_message(Errno::EIO, "group free inode counter overflow"))?;
        let used_dirs_count = if inode_type.is_directory() {
            Some(
                metadata
                    .desc
                    .used_dirs_count
                    .checked_sub(1)
                    .ok_or_else(|| {
                        Error::with_message(Errno::EIO, "group used directory counter underflow")
                    })?,
            )
        } else {
            None
        };

        metadata.inode_bitmap.free(inode_idx);
        if self.ordered_writeback {
            metadata.inode_frees.record(inode_idx..inode_idx + 1);
            if inode_type.is_directory() {
                metadata.directory_frees.record(inode_idx..inode_idx + 1);
            }
        }
        metadata.desc.free_inodes_count = free_inodes_count;
        if let Some(used_dirs_count) = used_dirs_count {
            metadata.desc.used_dirs_count = used_dirs_count;
        }

        Ok(())
    }

    /// Reads an inode descriptor from the group's inode table `PageCache`.
    ///
    /// `inode_idx` is the 0-based inode index within this group.
    pub(super) fn read_inode_desc(&self, inode_idx: u16) -> Result<InodeDesc> {
        let offset_bytes = (inode_idx as usize) * self.inode_size;
        let raw_inode: RawInode = self.inode_table_cache.read_val(offset_bytes)?;
        InodeDesc::try_from(&raw_inode)
    }

    /// Reads an inode-table block from the page cache, including dirty
    /// descriptors that have not reached the block device yet.
    pub(super) fn read_inode_table_block(
        &self,
        block_offset: usize,
        payload: &mut [u8],
    ) -> Result<()> {
        if payload.len() != BLOCK_SIZE {
            return_errno_with_message!(Errno::EINVAL, "invalid inode-table block size");
        }
        let offset = block_offset
            .checked_mul(BLOCK_SIZE)
            .ok_or_else(|| Error::with_message(Errno::EOVERFLOW, "inode-table offset overflow"))?;
        self.inode_table_cache
            .read_bytes(offset, payload)
            .map_err(|_| Error::with_message(Errno::EIO, "failed to read inode-table cache"))
    }

    /// Writes an inode descriptor to the group's inode table `PageCache`.
    pub(super) fn write_back_inode_desc(&self, ino: Ext2Ino, raw: &RawInode) -> Result<()> {
        let inode_idx = self.inode_idx_in_group(ino);
        let offset_bytes = (inode_idx as usize) * self.inode_size;
        self.inode_table_cache.write_val(offset_bytes, raw)?;
        self.mark_inode_table_dirty(offset_bytes, self.inode_size);
        Ok(())
    }

    pub(super) fn inode_table_bid(&self) -> Ext2Bid {
        self.metadata.read().desc.inode_table_bid
    }

    pub(super) fn inode_size(&self) -> usize {
        self.inode_size
    }

    pub(super) fn stage_descriptor(&self, group_descs: &USegment) -> Result<bool> {
        let mut metadata = self.metadata.write();
        let desc_dirty = metadata.desc.is_dirty();
        if desc_dirty {
            let raw_group = RawBlockGroup::from(*metadata.desc);
            let offset = self.group_idx * self.group_desc_size;
            group_descs.write_val(offset, &raw_group)?;
            metadata.desc.clear_dirty();
        }
        Ok(desc_dirty)
    }

    /// Captures frees that preceded the upcoming inode sweep. New frees may
    /// race with the sweep and therefore still need to be held on disk.
    pub(super) fn capture_frees(&self) {
        let mut metadata = self.metadata.write();
        metadata.block_frees.capture();
        metadata.inode_frees.capture();
        metadata.directory_frees.capture();
    }

    pub(super) fn has_deferred_frees(&self) -> bool {
        let metadata = self.metadata.read();
        !metadata.block_frees.is_empty() || !metadata.inode_frees.is_empty()
    }

    pub(super) fn publish_new_allocations(&self, group_descs: &USegment) -> Result<bool> {
        let metadata = self.metadata.read();
        if !metadata.new_allocations {
            return Ok(false);
        }
        self.write_ordered_bitmaps(&metadata, true)?;
        self.stage_ordered_descriptor(group_descs, &metadata, true)?;
        Ok(true)
    }

    pub(super) fn allocations_are_durable(&self) {
        self.metadata.write().new_allocations = false;
    }

    fn write_ordered_bitmaps(
        &self,
        metadata: &BlockGroupMetadata,
        hold_captured: bool,
    ) -> Result<()> {
        for (bid, bitmap, frees) in [
            (
                metadata.desc.block_bitmap_bid,
                &metadata.block_bitmap,
                &metadata.block_frees,
            ),
            (
                metadata.desc.inode_bitmap_bid,
                &metadata.inode_bitmap,
                &metadata.inode_frees,
            ),
        ] {
            if bitmap.is_dirty() || !frees.is_empty() {
                let mut bytes = bitmap.as_bytes().to_vec();
                frees.hold(&mut bytes, hold_captured);
                self.block_device
                    .write_bytes(Bid::new(bid as u64).to_offset(), &bytes)?;
            }
        }
        Ok(())
    }

    pub(super) fn publish_captured_frees(&self, group_descs: &USegment) -> Result<bool> {
        let metadata = self.metadata.read();
        if !metadata.desc.is_dirty()
            && metadata.block_frees.is_empty()
            && metadata.inode_frees.is_empty()
        {
            return Ok(false);
        }
        self.write_ordered_bitmaps(&metadata, false)?;
        self.stage_ordered_descriptor(group_descs, &metadata, false)?;
        Ok(true)
    }

    fn stage_ordered_descriptor(
        &self,
        group_descs: &USegment,
        metadata: &BlockGroupMetadata,
        hold_captured: bool,
    ) -> Result<()> {
        let mut descriptor = RawBlockGroup::from(*metadata.desc);
        descriptor.free_blocks_count -= metadata.block_frees.held_count(hold_captured);
        descriptor.free_inodes_count -= metadata.inode_frees.held_count(hold_captured);
        descriptor.used_dirs_count = descriptor
            .used_dirs_count
            .checked_add(metadata.directory_frees.held_count(hold_captured))
            .filter(|&count| u32::from(count) <= self.nr_inodes_in_group)
            .ok_or_else(|| Error::with_message(Errno::EUCLEAN, "invalid group directory count"))?;
        group_descs.write_val(self.group_idx * self.group_desc_size, &descriptor)?;
        Ok(())
    }

    pub(super) fn ordered_free_counts(&self, hold_captured: bool) -> (u16, u16) {
        let metadata = self.metadata.read();
        (
            metadata.desc.free_blocks_count - metadata.block_frees.held_count(hold_captured),
            metadata.desc.free_inodes_count - metadata.inode_frees.held_count(hold_captured),
        )
    }

    pub(super) fn frees_are_durable(&self) {
        let mut metadata = self.metadata.write();
        metadata.block_frees.captured.clear();
        metadata.inode_frees.captured.clear();
        metadata.directory_frees.captured.clear();
        if metadata.block_frees.is_empty() {
            metadata.block_bitmap.clear_dirty();
        }
        if metadata.inode_frees.is_empty() {
            metadata.inode_bitmap.clear_dirty();
        }
        if metadata.block_frees.is_empty() && metadata.inode_frees.is_empty() {
            metadata.desc.clear_dirty();
        }
    }

    /// Snapshots dirty allocation bitmaps without clearing their dirty state.
    /// The filesystem layer can submit all group bitmaps in one journal
    /// transaction and clear them only after the transaction is checkpointed.
    pub(super) fn allocation_bitmap_snapshots(&self) -> Vec<(Ext2Bid, Vec<u8>)> {
        let metadata = self.metadata.read();
        let mut blocks = Vec::with_capacity(2);
        if metadata.block_bitmap.is_dirty() {
            blocks.push((
                metadata.desc.block_bitmap_bid,
                metadata.block_bitmap.as_bytes().to_vec(),
            ));
        }
        if metadata.inode_bitmap.is_dirty() {
            blocks.push((
                metadata.desc.inode_bitmap_bid,
                metadata.inode_bitmap.as_bytes().to_vec(),
            ));
        }
        blocks
    }

    pub(super) fn clear_allocation_bitmap_dirty(&self) {
        let mut metadata = self.metadata.write();
        metadata.block_bitmap.clear_dirty();
        metadata.inode_bitmap.clear_dirty();
    }

    /// Returns the 0-based group-local inode index.
    fn inode_idx_in_group(&self, ino: Ext2Ino) -> u16 {
        debug_assert!(ino > 0);
        debug_assert_eq!(
            ((ino - 1) / self.nr_inodes_per_group) as usize,
            self.group_idx
        );
        ((ino - 1) % self.nr_inodes_per_group) as u16
    }

    /// Loads and validates the block bitmap for this group.
    fn load_block_bitmap(
        block_device: &dyn BlockDevice,
        first_block: u32,
        last_block: u32,
        desc: &BlockGroupDesc,
    ) -> Result<IdBitmap> {
        let bitmap_bid = desc.block_bitmap_bid;

        let mut buf = vec![0u8; BLOCK_SIZE];
        if block_device
            .read_bytes(Bid::new(bitmap_bid as u64).to_offset(), &mut buf)
            .is_err()
        {
            return_errno_with_message!(Errno::EIO, "failed to read block bitmap");
        }

        let max_bit = last_block - first_block;
        let capacity = (max_bit + 1) as usize;
        debug_assert!(capacity <= IdBitmap::capacity() as usize);
        Ok(IdBitmap::from_buf(buf.into_boxed_slice(), capacity as u16))
    }

    /// Loads the inode bitmap for this group.
    fn load_inode_bitmap(
        block_device: &dyn BlockDevice,
        nr_inodes_in_group: u32,
        desc: &BlockGroupDesc,
    ) -> Result<IdBitmap> {
        let bitmap_bid = desc.inode_bitmap_bid;

        let mut buf = vec![0u8; BLOCK_SIZE];
        if block_device
            .read_bytes(Bid::new(bitmap_bid as u64).to_offset(), &mut buf)
            .is_err()
        {
            return_errno_with_message!(Errno::EIO, "failed to read inode bitmap");
        }

        let capacity = nr_inodes_in_group as usize;
        debug_assert!(capacity <= IdBitmap::capacity() as usize);

        Ok(IdBitmap::from_buf(buf.into_boxed_slice(), capacity as u16))
    }

    /// Checks whether [start, start+count-1] overlaps any system metadata block
    /// (block bitmap, inode bitmap, inode table) of this group.
    ///
    /// This variant accepts a `BlockGroupDesc` reference directly, allowing callers
    /// that already hold the metadata lock to avoid re-acquiring it.
    fn overlaps_system_zone_with(&self, desc: &BlockGroupDesc, range: Range<u32>) -> bool {
        if range.is_empty() {
            return false;
        }

        let block_bitmap = desc.block_bitmap_bid..(desc.block_bitmap_bid + 1);
        let inode_bitmap = desc.inode_bitmap_bid..(desc.inode_bitmap_bid + 1);
        let inode_table =
            desc.inode_table_bid..(desc.inode_table_bid + self.nr_inode_table_blocks_per_group);

        Self::ranges_overlap(&range, &block_bitmap)
            || Self::ranges_overlap(&range, &inode_bitmap)
            || Self::ranges_overlap(&range, &inode_table)
    }

    fn ranges_overlap(a: &Range<u32>, b: &Range<u32>) -> bool {
        !a.is_empty() && !b.is_empty() && a.start < b.end && b.start < a.end
    }
}

#[cfg(ktest)]
mod test {
    use ostd::prelude::*;

    use super::*;
    use crate::{
        fs::fs_impls::ext2::test_utils::{Ext2FixtureBuilder, assert_errno},
        time::clocks,
    };

    #[ktest]
    fn partial_last_group_rejects_out_of_range_inode_mutations() {
        clocks::init_for_ktest();
        let f = Ext2FixtureBuilder::new(2, 256)
            .with_total_inodes(1025)
            .with_free_inodes(1, 0)
            .build()
            .unwrap();
        let group = f.ext2.block_group(1);
        {
            let mut metadata = group.metadata.write();
            assert_eq!(metadata.inode_bitmap.alloc(), Some(0));
            // The group's only valid inode is now allocated.
            metadata.desc.free_inodes_count = 0;
        }

        assert!(group.alloc_ino(InodeType::File).unwrap().is_none());
        // Deliberately make the counter inconsistent: freeing the inode would
        // overflow the partial group's inode count.
        group.metadata.write().desc.free_inodes_count = 1;
        assert_errno!(group.free_inode(1025, InodeType::File), Errno::EIO);
        assert!(group.is_inode_allocated(1025).unwrap());
        assert_eq!(group.free_inodes_count(), 1);
        assert_errno!(f.ext2.read_inode(1026), Errno::EIO);

        // This fixture deliberately changed only cached metadata, not its
        // backing memory disk. Discard the synthetic dirty state on teardown.
        let mut metadata = group.metadata.write();
        metadata.desc.clear_dirty();
        metadata.inode_bitmap.clear_dirty();
    }
}

/// Combined metadata for a block group: descriptor and bitmaps.
pub(super) struct BlockGroupMetadata {
    /// Group descriptor with dirty tracking.
    pub desc: Dirty<BlockGroupDesc>,
    /// Block bitmap cached in memory.
    pub block_bitmap: Dirty<IdBitmap>,
    /// Inode bitmap cached in memory.
    pub inode_bitmap: Dirty<IdBitmap>,
    bitmaps_loaded: bool,
    block_frees: DeferredFrees,
    inode_frees: DeferredFrees,
    directory_frees: DeferredFrees,
    new_allocations: bool,
}

#[derive(Debug, Default)]
struct DeferredFrees {
    pending: Vec<Range<u16>>,
    captured: Vec<Range<u16>>,
}

impl DeferredFrees {
    fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.captured.is_empty()
    }

    fn contains(&self, id: u16) -> bool {
        self.pending
            .iter()
            .chain(&self.captured)
            .any(|range| range.contains(&id))
    }

    fn record(&mut self, range: Range<u16>) {
        if let Some(last) = self.pending.last_mut()
            && last.end == range.start
        {
            last.end = range.end;
        } else {
            self.pending.push(range);
        }
    }

    fn capture(&mut self) {
        if self.captured.is_empty() {
            self.captured = mem::take(&mut self.pending);
        } else {
            self.captured.append(&mut self.pending);
        }
    }

    fn held_count(&self, hold_captured: bool) -> u16 {
        self.held_ranges(hold_captured)
            .map(|range| range.end - range.start)
            .sum()
    }

    fn held_ranges(&self, hold_captured: bool) -> impl Iterator<Item = &Range<u16>> {
        let captured = if hold_captured {
            self.captured.as_slice()
        } else {
            &[]
        };
        self.pending.iter().chain(captured)
    }

    fn hold(&self, bytes: &mut [u8], hold_captured: bool) {
        for range in self.held_ranges(hold_captured) {
            for id in range.clone() {
                bytes[id as usize / 8] |= 1 << (id % 8);
            }
        }
    }
}

impl Debug for BlockGroupMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockGroupMetadata")
            .field("desc", &self.desc)
            .field("block_bitmap_dirty", &self.block_bitmap.is_dirty())
            .field("inode_bitmap_dirty", &self.inode_bitmap.is_dirty())
            .finish()
    }
}

/// In-memory block group descriptor.
#[derive(Clone, Copy, Debug)]
pub(super) struct BlockGroupDesc {
    pub block_bitmap_bid: Ext2Bid,
    pub inode_bitmap_bid: Ext2Bid,
    pub inode_table_bid: Ext2Bid,
    pub free_blocks_count: u16,
    pub free_inodes_count: u16,
    pub used_dirs_count: u16,
}

impl From<RawBlockGroup> for BlockGroupDesc {
    fn from(raw: RawBlockGroup) -> Self {
        Self {
            block_bitmap_bid: raw.block_bitmap_bid,
            inode_bitmap_bid: raw.inode_bitmap_bid,
            inode_table_bid: raw.inode_table_bid,
            free_blocks_count: raw.free_blocks_count,
            free_inodes_count: raw.free_inodes_count,
            used_dirs_count: raw.used_dirs_count,
        }
    }
}

impl From<BlockGroupDesc> for RawBlockGroup {
    fn from(desc: BlockGroupDesc) -> Self {
        Self {
            block_bitmap_bid: desc.block_bitmap_bid,
            inode_bitmap_bid: desc.inode_bitmap_bid,
            inode_table_bid: desc.inode_table_bid,
            free_blocks_count: desc.free_blocks_count,
            free_inodes_count: desc.free_inodes_count,
            used_dirs_count: desc.used_dirs_count,
            pad: 0,
            reserved: [0; 3],
        }
    }
}

impl BlockGroupDesc {
    /// Validates that free counters fit within this group's capacity.
    fn validate_free_counts(&self, nr_blocks_in_group: u32, nr_inodes_in_group: u32) -> Result<()> {
        if u32::from(self.free_blocks_count) > nr_blocks_in_group {
            return_errno_with_message!(
                Errno::EINVAL,
                "group free blocks count exceeds group blocks count"
            );
        }
        if u32::from(self.free_inodes_count) > nr_inodes_in_group {
            return_errno_with_message!(
                Errno::EINVAL,
                "group free inodes count exceeds group inodes count"
            );
        }
        if u32::from(self.used_dirs_count) > nr_inodes_in_group {
            return_errno_with_message!(
                Errno::EUCLEAN,
                "group directory count exceeds inode capacity"
            );
        }

        Ok(())
    }

    /// Validates that all metadata block pointers (block bitmap, inode bitmap,
    /// inode table) fall within the group range and are marked as allocated.
    fn validate_metadata_blocks(
        &self,
        block_bitmap: &IdBitmap,
        first_block: u32,
        last_block: u32,
        nr_inode_table_blocks_per_group: u32,
    ) -> Result<()> {
        let max_bit = last_block - first_block;

        let is_valid_fn = |bid: u32| -> bool {
            let Some(offset) = bid.checked_sub(first_block) else {
                return false;
            };
            if offset > max_bit {
                return false;
            }
            block_bitmap.is_allocated(offset as u16)
        };

        if !is_valid_fn(self.block_bitmap_bid) {
            return_errno_with_message!(Errno::EINVAL, "block bitmap block invalid or not marked");
        }
        if !is_valid_fn(self.inode_bitmap_bid) {
            return_errno_with_message!(Errno::EINVAL, "inode bitmap block invalid or not marked");
        }

        if self.inode_table_bid < first_block || self.inode_table_bid - first_block > max_bit {
            return_errno_with_message!(Errno::EINVAL, "inode table start out of group range");
        }
        let table_start_bit = self.inode_table_bid - first_block;
        let table_end_bit = table_start_bit + nr_inode_table_blocks_per_group;
        if table_end_bit - 1 > max_bit {
            return_errno_with_message!(Errno::EINVAL, "inode table extends beyond group");
        }
        for table_bit in table_start_bit..table_end_bit {
            if !block_bitmap.is_allocated(table_bit as u16) {
                return_errno_with_message!(Errno::EINVAL, "inode table block not marked in bitmap");
            }
        }

        Ok(())
    }
}

fn validate_64bit_descriptor(group_descs: &USegment, offset: usize, sb: &SuperBlock) -> Result<()> {
    if !sb.feature_incompat().contains(FeatureInCompatSet::BIT64) {
        return Ok(());
    }
    for field in [0usize, 4, 8] {
        if group_descs
            .read_val::<u32>(offset + 32 + field)
            .map_err(|_| Error::with_message(Errno::EIO, "truncated 64-bit group descriptor"))?
            != 0
        {
            return_errno_with_message!(
                Errno::EOPNOTSUPP,
                "64-bit ext4 block number exceeds supported range"
            );
        }
    }
    Ok(())
}

fn validate_64bit_descriptor_from_device(
    device: &dyn BlockDevice,
    offset: usize,
    sb: &SuperBlock,
) -> Result<()> {
    if !sb.feature_incompat().contains(FeatureInCompatSet::BIT64) {
        return Ok(());
    }
    let mut high = [0u8; 12];
    device
        .read_bytes(offset + 32, &mut high)
        .map_err(|_| Error::with_message(Errno::EIO, "truncated 64-bit group descriptor"))?;
    for bytes in high.chunks_exact(4) {
        if u32::from_le_bytes(bytes.try_into().unwrap()) != 0 {
            return_errno_with_message!(
                Errno::EOPNOTSUPP,
                "64-bit ext4 block number exceeds supported range"
            );
        }
    }
    Ok(())
}

/// On-disk block group descriptor (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(super) struct RawBlockGroup {
    pub block_bitmap_bid: u32,  // bg_block_bitmap
    pub inode_bitmap_bid: u32,  // bg_inode_bitmap
    pub inode_table_bid: u32,   // bg_inode_table
    pub free_blocks_count: u16, // bg_free_blocks_count
    pub free_inodes_count: u16, // bg_free_inodes_count
    pub used_dirs_count: u16,   // bg_used_dirs_count
    pub pad: u16,               // bg_pad
    pub reserved: [u32; 3],     // bg_reserved
}

const_assert!(size_of::<RawBlockGroup>() == 32);

/// Backend of the inode table page cache in one block group.
struct InodeTableBackend {
    /// Physical block ID of `bg_inode_table`.
    inode_table_bid: Ext2Bid,
    /// Total inode table size in bytes (`nr_inodes_per_group * inode_size`).
    raw_inodes_size: usize,
    /// Block device handle for I/O.
    block_device: Arc<dyn BlockDevice>,
}

impl BlockAsPageCacheBackend for InodeTableBackend {
    fn submit_read_bio(
        &self,
        idx: usize,
        bio_segment: BioSegment,
        complete_fn: BioCompleteFn,
        io_batch: &mut IoBatch,
    ) -> Result<()> {
        if self.raw_inodes_size < idx * BLOCK_SIZE {
            return_errno_with_message!(Errno::EINVAL, "invalid read size");
        }
        let bid = Bid::new(self.inode_table_bid as u64) + idx as u64;
        self.block_device
            .read_blocks_async(bid, bio_segment, Some(complete_fn), io_batch)?;
        Ok(())
    }

    fn submit_write_bio(
        &self,
        idx: usize,
        bio_segment: BioSegment,
        complete_fn: BioCompleteFn,
        io_batch: &mut IoBatch,
    ) -> Result<()> {
        if self.raw_inodes_size < idx * BLOCK_SIZE {
            return_errno_with_message!(Errno::EINVAL, "invalid write size");
        }
        let bid = Bid::new(self.inode_table_bid as u64) + idx as u64;
        self.block_device
            .write_blocks_async(bid, bio_segment, Some(complete_fn), io_batch)?;
        Ok(())
    }
}

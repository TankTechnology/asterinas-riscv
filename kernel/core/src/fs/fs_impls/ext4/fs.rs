// SPDX-License-Identifier: MPL-2.0

//! Mounted EXT2/EXT4 filesystems.
//!
//! [`Ext4`] coordinates inode access, filesystem-wide allocation accounting,
//! and metadata synchronization. [`BlockGroup`] provides group-local allocation
//! and inode-table access.

use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicU32, Ordering};

use aster_block::bio::BioCompleteFn;
use device_id::DeviceId;

use super::{
    block_group::BlockGroup,
    inode::{FilePerm, Inode, InodeDesc, RawInode},
    journal::{
        JBD2_SEQUENCE_OFFSET, JBD2_START_OFFSET, JOURNAL_FLAG_DELETED, JOURNAL_FLAG_ESCAPE,
        JOURNAL_REVOKE_BLOCK, JournalRing, JournalSuperBlock, JournalTag, JournalTransaction,
        parse_descriptor, parse_header, parse_revoke, validate_commit,
    },
    prelude::*,
    super_block::{FsState, RawSuperBlock, SUPER_BLOCK_OFFSET, SuperBlock},
};
use crate::{
    fs::{
        ext4::utils,
        vfs::file_system::{AtomicFsFlags, FsEventSubscriberStats, FsFlags},
    },
    process::{Gid, UserNamespace, credentials::capabilities::CapSet, posix_thread::AsPosixThread},
    security::lsm::hooks as lsm_hooks,
    thread::Thread,
    vm::page_cache::ErrorRecord,
};

/// The root inode number defined by the ext2 on-disk format.
pub(super) const ROOT_INO: u32 = 2;

static JOURNAL_FAULT_STAGE: AtomicU32 = AtomicU32::new(0);

aster_cmdline::define_kv_param!("asterinas.ext4_fault_stage", JOURNAL_FAULT_STAGE);

const FAULT_AFTER_DESCRIPTOR: u32 = 1;
const FAULT_AFTER_COMMIT: u32 = 2;
const FAULT_BEFORE_HOME_FLUSH: u32 = 3;
const FAULT_BEFORE_CHECKPOINT: u32 = 4;

fn inject_journal_fault(stage: u32) {
    if JOURNAL_FAULT_STAGE
        .compare_exchange(stage, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        ostd::early_println!("ASTERINAS_EXT4_FAULT_STOP stage={}", stage);
        ostd::power::restart(ostd::power::ExitCode::Failure);
    }
}

fn next_journal_block(position: u32, first: u32, max_length: u32) -> u32 {
    if position + 1 >= max_length {
        first
    } else {
        position + 1
    }
}

fn journal_revoke_supersedes(
    target_block: u32,
    transaction_sequence: u32,
    revokes: &[(u32, u32)],
) -> bool {
    revokes.iter().any(|&(block, revoke_sequence)| {
        block == target_block && revoke_sequence.wrapping_sub(transaction_sequence) < 0x8000_0000
    })
}

struct JournalReplayTransaction {
    sequence: u32,
    payloads: Vec<(JournalTag, Vec<u8>)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MountFlavor {
    Ext2,
    Ext4,
}

#[derive(Debug)]
struct LazyJournalState {
    loaded: bool,
    journal_sb_block: Vec<u8>,
    /// Static `(logical_start, len, phys_start)` extents of the journal inode
    /// so lazy commits bypass inode #8's 128 MiB page cache completely.
    journal_extents: Vec<(u32, u32, Ext4Bid)>,
    first: u32,
    max_length: u32,
    uuid: [u8; 16],
    next_sequence: u32,
    head_start: u32,
    write_pos: u32,
    used_blocks: u32,
    uncheckpointed_home: BTreeMap<Ext4Bid, Vec<u8>>,
}

impl LazyJournalState {
    fn new() -> Self {
        Self {
            loaded: false,
            journal_sb_block: Vec::new(),
            journal_extents: Vec::new(),
            first: 0,
            max_length: 0,
            uuid: [0; 16],
            next_sequence: 0,
            head_start: 0,
            write_pos: 0,
            used_blocks: 0,
            uncheckpointed_home: BTreeMap::new(),
        }
    }

    /// Maps a contiguous logical range `[logical_start, logical_start + count)`
    /// inside the journal inode into `(phys_start, run_blocks)` slices.
    fn resolve_journal_runs(
        &self,
        mut logical: u32,
        mut remaining: u32,
    ) -> Result<Vec<(Ext4Bid, u32)>> {
        let mut runs = Vec::with_capacity(2);
        while remaining > 0 {
            let idx = self
                .journal_extents
                .partition_point(|&(start, len, _)| start.saturating_add(len) <= logical);
            let &(ext_start, ext_len, phys_start) = self
                .journal_extents
                .get(idx)
                .ok_or_else(|| errno!(EIO, "ext4 journal block outside mapped extents"))?;
            if logical < ext_start {
                return Err(errno!(EIO, "ext4 journal block hits unmapped gap"));
            }
            let offset_in_ext = logical - ext_start;
            let avail = ext_len - offset_in_ext;
            let take = remaining.min(avail);
            runs.push((phys_start + offset_in_ext, take));
            logical += take;
            remaining -= take;
        }
        Ok(runs)
    }
}

/// Top-level handle for a mounted EXT2/EXT4 filesystem.
///
/// Provides inode access and coordinates allocation accounting and metadata sync.
///
/// # Main structures
///
/// Ext4                              (one per mounted filesystem)
/// +-- SuperBlock                    geometry and global allocation counts
/// +-- BlockAllocator                capacity reservations and sync coordination
/// +-- group_descriptors_segment     group descriptor table (GDT) buffer
/// +-- block_groups[]
///     +-- BlockGroup                (one per block group)
///         +-- metadata: BlockGroupMetadata
///         |   +-- desc              decoded group descriptor
///         |   +-- block_bitmap
///         |   +-- inode_bitmap
///         +-- inode_table_cache
///         +-- inode_cache
///             +-- Inode
///                 +-- BlockMapping  (one per data-backed inode)
///                     +-- BlockPtrTree / ExtentTree
///
/// Filesystem-wide allocation is coordinated by `Ext4` and its block groups.
/// Each data-backed inode has its own `BlockMapping`, which manages that inode's
/// logical-to-physical mappings rather than allocation for the whole filesystem.
#[derive(Debug)]
pub(super) struct Ext4 {
    /// Backing block device.
    block_device: Arc<dyn BlockDevice>,
    /// Historical `PageCache` writeback errors shared by all caches on this instance.
    fs_error_record: Arc<ErrorRecord>,
    /// Immutable superblock information with separately locked runtime state.
    super_block: SuperBlock,
    /// Block group descriptors and caches.
    block_groups: Vec<BlockGroup>,
    allocator: super::allocator::BlockAllocator,
    /// Group descriptor table segment.
    group_descriptors_segment: USegment,
    /// Runtime mount options that affect block-count reporting.
    mount_options: Ext4MountOptions,
    /// Recorded VFS filesystem flags.
    flags: AtomicFsFlags,
    /// FS event stats for VFS.
    fs_event_subscriber_stats: FsEventSubscriberStats,
    /// Per-filesystem inode generation counter.
    next_generation: AtomicU32,
    /// Blocks reserved for the internal journal.
    journal_blocks: AtomicU32,
    /// Serializes journal publication, home writes, and checkpointing.
    journal_write_lock: Mutex<()>,
    /// Deferred JBD2 checkpoint ring state (protected by `journal_write_lock`).
    lazy_journal: Mutex<LazyJournalState>,
    /// Serializes inode-table block read/modify snapshots for journal staging.
    inode_table_write_lock: Mutex<()>,
    /// Serializes journaled metadata collection and transaction submission.
    metadata_sync_lock: Mutex<()>,
    /// Serializes and group-commits hardware device flushes.
    flush_lock: Mutex<()>,
    /// Tracks whether any block/inode allocation or free has dirtied bitmaps or
    /// block-group descriptors since the last journaled metadata sync.
    allocation_dirty: core::sync::atomic::AtomicBool,
    /// Monotonic counter incremented whenever a write is submitted to `block_device`.
    device_write_seq: core::sync::atomic::AtomicU64,
    /// Highest `device_write_seq` known to be durable via a completed `flush_device()`.
    flushed_write_seq: core::sync::atomic::AtomicU64,
    /// Metadata blocks staged for the next JBD2 transaction.
    pending_metadata: Mutex<Vec<(Ext4Bid, Vec<u8>)>>,
    /// Weak self reference for inode back-pointers.
    self_ref: Weak<Ext4>,
    /// VFS mount name used to open this instance.
    mount_flavor: MountFlavor,
}

/// Policy for how `statfs` reports the total block count.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum StatBlockAccounting {
    /// Excludes filesystem overhead (superblock, group descriptors, bitmaps,
    /// inode tables) from the reported total.
    ///
    /// This is the default and corresponds to Linux's `bsddf` mount option.
    #[default]
    ExcludeOverhead,
    /// Includes all blocks on the device in the reported total, regardless of
    /// whether they hold metadata.
    ///
    /// This corresponds to Linux's `minixdf` mount option.
    IncludeOverhead,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Ext4MountOptions {
    stat_block_accounting: StatBlockAccounting,
    noload_journal: bool,
}

impl Ext4MountOptions {
    /// Parses mount options that control EXT2/EXT4 block-count reporting.
    fn parse(data: Option<&str>) -> Self {
        let mut options = Self::default();
        let Some(data) = data else {
            return options;
        };

        for token in data.split(',') {
            match token.trim() {
                "bsddf" => options.stat_block_accounting = StatBlockAccounting::ExcludeOverhead,
                "minixdf" => options.stat_block_accounting = StatBlockAccounting::IncludeOverhead,
                "noload" => options.noload_journal = true,
                _ => {}
            }
        }

        options
    }
}

impl Ext4 {
    /// Opens an EXT filesystem with the feature requirements of `mount_flavor`.
    pub(super) fn open(
        device: Arc<dyn BlockDevice>,
        flags: FsFlags,
        mount_flavor: MountFlavor,
        data: Option<&str>,
    ) -> Result<Arc<Self>> {
        let super_block = {
            let raw_super_block = device.read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)?;
            SuperBlock::try_from(raw_super_block)?
        };
        let mount_options = Ext4MountOptions::parse(data);
        if mount_flavor == MountFlavor::Ext2 && super_block.has_journal() {
            return Err(errno!(
                EOPNOTSUPP,
                "journaled ext filesystems are unsupported"
            ));
        }
        if mount_flavor == MountFlavor::Ext2 && super_block.has_extents() {
            return Err(errno!(EINVAL, "an extent filesystem cannot mount as ext2"));
        }
        if mount_flavor == MountFlavor::Ext2 && super_block.has_64bit() {
            return Err(errno!(
                EINVAL,
                "a 64-bit ext4 filesystem cannot mount as ext2"
            ));
        }
        if mount_flavor == MountFlavor::Ext4
            && !super_block.has_extents()
            && !super_block.has_journal()
        {
            return Err(errno!(EINVAL, "ext4 mount requires the extents feature"));
        }
        if super_block.has_journal() {
            let journaled_recovery = !mount_options.noload_journal;
            let state = super_block.read_state().state();
            let needs_fsck = state.contains(FsState::ERROR)
                || (!state.contains(FsState::VALID) && !journaled_recovery);
            if !flags.contains(FsFlags::RDONLY) && needs_fsck {
                return Err(errno!(
                    EUCLEAN,
                    "ext4 requires repair before writable mount"
                ));
            }
        }
        let block_size = super_block.block_size();
        if block_size != BLOCK_SIZE {
            return Err(errno!(EINVAL, "currently only 4096-byte block size"));
        }

        let group_descriptors_segment = {
            let nr_block_groups = super_block.nr_block_groups() as usize;
            let group_desc_bytes = nr_block_groups * super_block.group_desc_size();
            let nblocks = group_desc_bytes.div_ceil(BLOCK_SIZE);

            let segment = FrameAllocOptions::new()
                .zeroed(false)
                .alloc_segment(nblocks)?;
            let bio_segment =
                BioSegment::new_from_segment(segment.clone().into(), BioDirection::FromDevice);
            match device.read_blocks(
                Bid::new(super_block.group_descriptors_bid(0) as u64),
                vec![bio_segment],
            )? {
                BioStatus::Complete => {}
                err_status => {
                    error!("failed to read group descriptor table: {:?}", err_status);
                    return Err(Error::from(err_status));
                }
            }
            let segment: USegment = segment.into();
            segment
        };

        let fs_error_record = Arc::new(ErrorRecord::default());
        let block_groups = {
            let nr_block_groups = super_block.nr_block_groups() as usize;
            let mut block_groups = Vec::with_capacity(nr_block_groups);
            for group_idx in 0..nr_block_groups {
                let group = BlockGroup::load(
                    &group_descriptors_segment,
                    group_idx,
                    &super_block,
                    device.clone(),
                    fs_error_record.clone(),
                )?;
                block_groups.push(group);
            }
            block_groups
        };

        let allocator =
            super::allocator::BlockAllocator::new(super_block.read_state().free_blocks_count());
        let ext2 = Arc::new_cyclic(|weak_self| Ext4 {
            block_device: device,
            fs_error_record,
            super_block,
            block_groups,
            allocator,
            group_descriptors_segment,
            mount_options,
            flags: AtomicFsFlags::new(flags),
            fs_event_subscriber_stats: FsEventSubscriberStats::new(),
            next_generation: AtomicU32::new(utils::duration_to_ext2_secs(utils::now())),
            journal_blocks: AtomicU32::new(0),
            journal_write_lock: Mutex::new(()),
            lazy_journal: Mutex::new(LazyJournalState::new()),
            inode_table_write_lock: Mutex::new(()),
            metadata_sync_lock: Mutex::new(()),
            flush_lock: Mutex::new(()),
            allocation_dirty: core::sync::atomic::AtomicBool::new(true),
            device_write_seq: core::sync::atomic::AtomicU64::new(0),
            flushed_write_seq: core::sync::atomic::AtomicU64::new(0),
            pending_metadata: Mutex::new(Vec::new()),
            self_ref: weak_self.clone(),
            mount_flavor,
        });

        if ext2.has_journal() {
            ext2.recover_journal(mount_options.noload_journal)?;
            if !flags.contains(FsFlags::RDONLY) {
                ext2.mark_super_block_unclean()?;
            }
        }

        Ok(ext2)
    }

    pub(super) const fn has_journal(&self) -> bool {
        self.super_block.has_journal()
    }

    pub(super) fn has_pending_metadata(&self) -> bool {
        !self.pending_metadata.lock().is_empty()
    }

    /// Replays committed transactions from the internal JBD2 journal.
    fn recover_journal(&self, noload: bool) -> Result<()> {
        let journal_ino = self.super_block.journal_inode();
        let journal_dev = self.super_block.journal_device();
        if journal_ino == 0 || journal_dev != 0 {
            return Err(errno!(EOPNOTSUPP, "external ext4 journals are unsupported"));
        }
        let journal_inode = self.read_inode(journal_ino)?;
        let mut block = vec![0; BLOCK_SIZE];
        let mut writer = VmWriter::from(block.as_mut_slice()).to_fallible();
        if journal_inode.read_at(0, &mut writer, None)? != BLOCK_SIZE {
            return Err(errno!(EUCLEAN, "truncated ext4 journal superblock"));
        }
        let journal = JournalSuperBlock::parse(&block)?;
        self.journal_blocks
            .store(journal.max_length, Ordering::Relaxed);
        self.validate_journal_uuid(journal)?;
        if !journal.needs_recovery() || noload {
            return Ok(());
        }

        let mut position = journal.start;
        let mut sequence = journal.sequence;
        let mut visited = 0;
        let mut transactions = Vec::new();
        let mut revokes = Vec::new();
        while visited < journal.max_length {
            let descriptor = self.read_journal_block(&journal_inode, position)?;
            let tags = parse_descriptor(&descriptor, sequence, &journal.uuid)?;
            position = next_journal_block(position, journal.first, journal.max_length);

            let mut payloads = Vec::with_capacity(tags.len());
            for tag in tags {
                let payload = self.read_journal_block(&journal_inode, position)?;
                payloads.push((tag, payload));
                position = next_journal_block(position, journal.first, journal.max_length);
            }

            let possible_revoke = self.read_journal_block(&journal_inode, position)?;
            if !possible_revoke.iter().all(|byte| *byte == 0) {
                let header = parse_header(&possible_revoke)?;
                if header.block_type == JOURNAL_REVOKE_BLOCK {
                    let revoked = parse_revoke(&possible_revoke, sequence)?;
                    revokes.extend(revoked.into_iter().map(|block| (block, sequence)));
                    position = next_journal_block(position, journal.first, journal.max_length);
                }
            }
            let commit = self.read_journal_block(&journal_inode, position)?;
            if commit.iter().all(|byte| *byte == 0) {
                break;
            }
            validate_commit(&commit, sequence)?;
            position = next_journal_block(position, journal.first, journal.max_length);

            transactions.push(JournalReplayTransaction { sequence, payloads });
            visited += 1;
            sequence = sequence.wrapping_add(1);
            if position == journal.start {
                break;
            }
            let next = self.read_journal_block(&journal_inode, position)?;
            if next.iter().all(|byte| *byte == 0) {
                break;
            }
        }

        let total_blocks = self.super_block.total_blocks();
        for transaction in transactions {
            for (tag, mut payload) in transaction.payloads {
                if tag.flags & JOURNAL_FLAG_DELETED != 0
                    || journal_revoke_supersedes(tag.block_number, transaction.sequence, &revokes)
                {
                    continue;
                }
                if tag.block_number >= total_blocks {
                    return Err(errno!(EUCLEAN, "ext4 journal target is out of range"));
                }
                if tag.flags & JOURNAL_FLAG_ESCAPE != 0 {
                    payload[0..4].copy_from_slice(&0xc03b3998u32.to_be_bytes());
                }
                self.write_device_bytes(Bid::new(tag.block_number as u64).to_offset(), &payload)?;
            }
        }

        block[JBD2_SEQUENCE_OFFSET..JBD2_SEQUENCE_OFFSET + 4]
            .copy_from_slice(&sequence.to_be_bytes());
        block[JBD2_START_OFFSET..JBD2_START_OFFSET + 4].fill(0);
        let mut reader = VmReader::from(block.as_slice()).to_fallible();
        if journal_inode.write_at(0, &mut reader)? != BLOCK_SIZE {
            return Err(errno!(EIO, "short ext4 journal recovery write"));
        }
        journal_inode.sync_all()?;
        self.flush_device()?;

        // Reload the replayed superblock before clearing `RECOVER` so the
        // mount-time copy cannot overwrite recovered free counts.
        let raw_replayed = self
            .block_device
            .read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)?;
        self.super_block.reload_state_from_raw(raw_replayed)?;
        self.super_block.clear_journal_recovery();
        {
            let mut state = self.super_block.write_state();
            state.set_wtime(utils::now());
            self.allocator.reconcile(state.free_blocks_count());
        }
        self.sync_recovery_superblock()?;

        let descriptor_segment = self.group_descriptors_segment.clone();
        let descriptor_bio =
            BioSegment::new_from_segment(descriptor_segment, BioDirection::FromDevice);
        if self.block_device.read_blocks(
            Bid::new(self.super_block.group_descriptors_bid(0) as u64),
            vec![descriptor_bio],
        )? != BioStatus::Complete
        {
            return Err(errno!(EIO, "failed to refresh ext4 group descriptors"));
        }
        for group in &self.block_groups {
            group.refresh_after_recovery(&self.super_block, &self.group_descriptors_segment)?;
        }
        self.flush_device()?;
        Ok(())
    }

    fn read_journal_block(&self, inode: &Arc<Inode>, index: u32) -> Result<Vec<u8>> {
        let mut block = vec![0; BLOCK_SIZE];
        let mut writer = VmWriter::from(block.as_mut_slice()).to_fallible();
        if inode.read_at(index as usize * BLOCK_SIZE, &mut writer, None)? != BLOCK_SIZE {
            return Err(errno!(EUCLEAN, "truncated ext4 journal block"));
        }
        Ok(block)
    }

    fn validate_journal_uuid(&self, journal: JournalSuperBlock) -> Result<()> {
        let expected = self.super_block.journal_uuid();
        if expected != [0; 16] && expected != journal.uuid {
            return Err(errno!(
                EUCLEAN,
                "ext4 journal UUID does not match superblock"
            ));
        }
        Ok(())
    }

    fn begin_journal_transaction(&self) -> Result<JournalTransaction> {
        if self.fs_flags().contains(FsFlags::RDONLY) {
            return Err(errno!(EROFS, "read-only ext4 journal write"));
        }
        let journal_ino = self.super_block.journal_inode();
        let journal_dev = self.super_block.journal_device();
        if journal_ino == 0 || journal_dev != 0 {
            return Err(errno!(EOPNOTSUPP, "external ext4 journals are unsupported"));
        }
        let inode = self.read_inode(journal_ino)?;
        let journal = JournalSuperBlock::parse(&self.read_journal_block(&inode, 0)?)?;
        self.validate_journal_uuid(journal)?;
        if journal.needs_recovery() {
            return Err(errno!(EBUSY, "ext4 journal has an outstanding transaction"));
        }
        JournalTransaction::new(journal.sequence, journal.uuid)
    }

    fn write_journal_transaction(&self, transaction: JournalTransaction) -> Result<()> {
        if self.fs_flags().contains(FsFlags::RDONLY) {
            return Err(errno!(EROFS, "read-only ext4 journal write"));
        }
        let journal_ino = self.super_block.journal_inode();
        let journal_dev = self.super_block.journal_device();
        if journal_ino == 0 || journal_dev != 0 {
            return Err(errno!(EOPNOTSUPP, "external ext4 journals are unsupported"));
        }
        let inode = self.read_inode(journal_ino)?;
        let superblock = self.read_journal_block(&inode, 0)?;
        let journal = JournalSuperBlock::parse(&superblock)?;
        self.validate_journal_uuid(journal)?;
        if journal.needs_recovery() {
            return Err(errno!(EBUSY, "ext4 journal has an outstanding transaction"));
        }
        if transaction.sequence() != journal.sequence {
            return Err(errno!(EAGAIN, "stale ext4 journal sequence"));
        }
        let encoded = transaction.encode()?;
        let mut ring = JournalRing::new(journal)?;
        let positions = ring.reserve(encoded.len())?;
        // Coalesce contiguous journal ring positions into a single multi-block
        // write to cut per-block MMC command overhead.
        let is_contiguous = positions.windows(2).all(|w| w[1] == w[0].saturating_add(1));
        if is_contiguous && !positions.is_empty() {
            let mut contig = Vec::with_capacity(encoded.len() * BLOCK_SIZE);
            for block in &encoded {
                contig.extend_from_slice(block);
            }
            let mut reader = VmReader::from(contig.as_slice()).to_fallible();
            if inode.write_at(positions[0] as usize * BLOCK_SIZE, &mut reader)? != contig.len() {
                return Err(errno!(EIO, "short ext4 journal write"));
            }
        } else {
            for (position, block) in positions.iter().zip(encoded.iter()) {
                let mut reader = VmReader::from(block.as_slice()).to_fallible();
                if inode.write_at(*position as usize * BLOCK_SIZE, &mut reader)? != BLOCK_SIZE {
                    return Err(errno!(EIO, "short ext4 journal write"));
                }
            }
        }
        inode.sync_data_pages_only()?;
        self.flush_device()?;
        inject_journal_fault(FAULT_AFTER_DESCRIPTOR);

        let mut published = superblock;
        published[JBD2_SEQUENCE_OFFSET..JBD2_SEQUENCE_OFFSET + 4]
            .copy_from_slice(&journal.sequence.to_be_bytes());
        published[JBD2_START_OFFSET..JBD2_START_OFFSET + 4]
            .copy_from_slice(&positions[0].to_be_bytes());
        let mut reader = VmReader::from(published.as_slice()).to_fallible();
        if inode.write_at(0, &mut reader)? != BLOCK_SIZE {
            return Err(errno!(EIO, "short ext4 journal superblock write"));
        }
        inode.sync_data_pages_only()?;
        if JOURNAL_FAULT_STAGE.load(Ordering::Relaxed) != 0 {
            self.flush_device()?;
        }
        inject_journal_fault(FAULT_AFTER_COMMIT);
        Ok(())
    }

    pub(super) fn stage_metadata_block(&self, bid: Ext4Bid, payload: &[u8]) {
        debug_assert_eq!(payload.len(), BLOCK_SIZE);
        let mut pending = self.pending_metadata.lock();
        if let Some((_, previous)) = pending.iter_mut().find(|(target, _)| *target == bid) {
            previous.copy_from_slice(payload);
        } else {
            pending.push((bid, payload.to_vec()));
        }
    }

    fn discard_pending_metadata_range(&self, start: Ext4Bid, count: u32) {
        let end = start.saturating_add(count);
        self.pending_metadata
            .lock()
            .retain(|(bid, _)| *bid < start || *bid >= end);
    }

    fn flush_lazy_if_overlapping(&self, start: Ext4Bid, count: u32) {
        let end = start.saturating_add(count);
        let overlaps_lazy = {
            let lazy = self.lazy_journal.lock();
            lazy.uncheckpointed_home.range(start..end).next().is_some()
        };
        if overlaps_lazy {
            let _ = self.flush_lazy_checkpoint();
        }
    }

    fn write_sorted_home_blocks(&self, blocks: &[(Ext4Bid, &[u8])]) -> Result<()> {
        let mut sorted_blocks: Vec<(Ext4Bid, &[u8])> = blocks.to_vec();
        sorted_blocks.sort_unstable_by_key(|&(bid, _)| bid);
        let mut idx = 0;
        while idx < sorted_blocks.len() {
            let start_bid = sorted_blocks[idx].0;
            let mut end = idx + 1;
            while end < sorted_blocks.len()
                && sorted_blocks[end].0 == sorted_blocks[end - 1].0.saturating_add(1)
            {
                end += 1;
            }
            if end == idx + 1 {
                self.write_device_bytes(
                    Bid::new(start_bid as u64).to_offset(),
                    sorted_blocks[idx].1,
                )?;
            } else {
                let mut contig = Vec::with_capacity((end - idx) * BLOCK_SIZE);
                for &(_, payload) in &sorted_blocks[idx..end] {
                    contig.extend_from_slice(payload);
                }
                self.write_device_bytes(Bid::new(start_bid as u64).to_offset(), &contig)?;
            }
            idx = end;
        }
        Ok(())
    }

    /// Flushes all uncheckpointed lazy JBD2 metadata blocks to their home
    /// locations and advances the on-disk journal superblock (`j_start = 0`).
    pub(super) fn flush_lazy_checkpoint(&self) -> Result<()> {
        if !self.has_journal() || self.fs_flags().contains(FsFlags::RDONLY) {
            return Ok(());
        }
        let _guard = self.journal_write_lock.lock();
        let mut lazy = self.lazy_journal.lock();
        self.flush_lazy_checkpoint_locked(&mut lazy)
    }

    fn write_journal_direct(
        &self,
        lazy: &LazyJournalState,
        logical_start: u32,
        data: &[u8],
    ) -> Result<()> {
        debug_assert_eq!(data.len() % BLOCK_SIZE, 0);
        let count = (data.len() / BLOCK_SIZE) as u32;
        let runs = lazy.resolve_journal_runs(logical_start, count)?;
        let mut byte_off = 0usize;
        for (phys_start, run_blocks) in runs {
            let byte_len = run_blocks as usize * BLOCK_SIZE;
            self.write_device_bytes(
                Bid::new(phys_start as u64).to_offset(),
                &data[byte_off..byte_off + byte_len],
            )?;
            byte_off += byte_len;
        }
        Ok(())
    }

    fn flush_lazy_checkpoint_locked(&self, lazy: &mut LazyJournalState) -> Result<()> {
        if lazy.uncheckpointed_home.is_empty() && lazy.head_start == 0 {
            return Ok(());
        }
        if !lazy.uncheckpointed_home.is_empty() {
            let pairs: Vec<(Ext4Bid, &[u8])> = lazy
                .uncheckpointed_home
                .iter()
                .map(|(&bid, payload)| (bid, payload.as_slice()))
                .collect();
            self.write_sorted_home_blocks(&pairs)?;
            self.flush_device()?;
        }
        let journal_ino = self.super_block.journal_inode();
        if journal_ino != 0 && lazy.loaded {
            lazy.journal_sb_block[JBD2_SEQUENCE_OFFSET..JBD2_SEQUENCE_OFFSET + 4]
                .copy_from_slice(&lazy.next_sequence.to_be_bytes());
            lazy.journal_sb_block[JBD2_START_OFFSET..JBD2_START_OFFSET + 4].fill(0);
            self.write_journal_direct(lazy, 0, &lazy.journal_sb_block)?;
            self.flush_device()?;
        }
        lazy.uncheckpointed_home.clear();
        lazy.head_start = 0;
        lazy.write_pos = lazy.first;
        lazy.used_blocks = 0;
        Ok(())
    }

    fn write_metadata_blocks_lazy(&self, blocks: &[(Ext4Bid, &[u8])]) -> Result<()> {
        let journal_ino = self.super_block.journal_inode();
        let journal_dev = self.super_block.journal_device();
        if journal_ino == 0 || journal_dev != 0 {
            self.write_sorted_home_blocks(blocks)?;
            return self.flush_device();
        }
        let mut lazy = self.lazy_journal.lock();
        if !lazy.loaded {
            let inode = self.read_inode(journal_ino)?;
            let sb_block = self.read_journal_block(&inode, 0)?;
            let journal = JournalSuperBlock::parse(&sb_block)?;
            self.validate_journal_uuid(journal)?;
            if journal.needs_recovery() {
                return Err(errno!(EBUSY, "ext4 journal has an outstanding transaction"));
            }
            let extents = inode.journal_physical_extents(journal.max_length)?;
            lazy.journal_sb_block = sb_block;
            lazy.journal_extents = extents;
            lazy.first = journal.first;
            lazy.max_length = journal.max_length;
            lazy.uuid = journal.uuid;
            lazy.next_sequence = journal.sequence;
            lazy.head_start = 0;
            lazy.write_pos = journal.first;
            lazy.used_blocks = 0;
            lazy.loaded = true;
        }

        let mut transaction = JournalTransaction::new(lazy.next_sequence, lazy.uuid)?;
        for &(bid, payload) in blocks {
            transaction.add_block(bid, payload)?;
        }
        let encoded = transaction.encode()?;
        let need_blocks = encoded.len() as u32 + 1; // +1 for trailing zero sentinel
        let max_usable = lazy.max_length.saturating_sub(lazy.first);
        let checkpoint_limit = max_usable.min(2048);
        // Checkpoint when the ring cannot fit this transaction contiguously
        // before wrap or once 2048 blocks (~8 MiB) of metadata have accumulated.
        let fits_contiguously = lazy.write_pos.saturating_add(need_blocks) <= lazy.max_length;
        if !fits_contiguously
            || lazy.used_blocks.saturating_add(need_blocks) > max_usable
            || lazy.used_blocks >= checkpoint_limit
        {
            self.flush_lazy_checkpoint_locked(&mut lazy)?;
            // Re-encode with the post-checkpoint sequence number.
            let mut tx2 = JournalTransaction::new(lazy.next_sequence, lazy.uuid)?;
            for &(bid, payload) in blocks {
                tx2.add_block(bid, payload)?;
            }
            let encoded2 = tx2.encode()?;
            return self.commit_lazy_encoded(&mut lazy, blocks, &encoded2);
        }
        self.commit_lazy_encoded(&mut lazy, blocks, &encoded)
    }

    fn commit_lazy_encoded(
        &self,
        lazy: &mut LazyJournalState,
        blocks: &[(Ext4Bid, &[u8])],
        encoded: &[Vec<u8>],
    ) -> Result<()> {
        let start_pos = lazy.write_pos;
        let encoded_len = encoded.len() as u32;
        // Write descriptor + data + commit + 1 trailing zero sentinel block
        // directly to the journal's physical blocks in one contiguous SDMA write,
        // bypassing inode #8's 128 MiB page cache completely.
        let mut contig = Vec::with_capacity((encoded.len() + 1) * BLOCK_SIZE);
        for block in encoded {
            contig.extend_from_slice(block);
        }
        contig.resize((encoded.len() + 1) * BLOCK_SIZE, 0);
        self.write_journal_direct(lazy, start_pos, &contig)?;

        if lazy.head_start == 0 {
            // Publish journal superblock only on the first transaction of a batch.
            lazy.journal_sb_block[JBD2_SEQUENCE_OFFSET..JBD2_SEQUENCE_OFFSET + 4]
                .copy_from_slice(&lazy.next_sequence.to_be_bytes());
            lazy.journal_sb_block[JBD2_START_OFFSET..JBD2_START_OFFSET + 4]
                .copy_from_slice(&start_pos.to_be_bytes());
            self.write_journal_direct(lazy, 0, &lazy.journal_sb_block)?;
            lazy.head_start = start_pos;
        }

        // Single durability barrier per transaction (matching Linux JBD2).
        self.flush_device()?;

        for &(bid, payload) in blocks {
            lazy.uncheckpointed_home.insert(bid, payload.to_vec());
        }
        lazy.write_pos = start_pos.saturating_add(encoded_len);
        lazy.used_blocks = lazy.used_blocks.saturating_add(encoded_len);
        lazy.next_sequence = lazy.next_sequence.wrapping_add(1);
        Ok(())
    }

    fn write_metadata_blocks(&self, blocks: &[(Ext4Bid, &[u8])]) -> Result<()> {
        if self.fs_flags().contains(FsFlags::RDONLY) {
            return Err(errno!(EROFS, "read-only filesystem metadata write"));
        }
        if blocks.is_empty() {
            return Err(errno!(EINVAL, "empty filesystem metadata transaction"));
        }
        let total_blocks = self.super_block.total_blocks();
        for (index, &(bid, payload)) in blocks.iter().enumerate() {
            if payload.len() != BLOCK_SIZE || bid >= total_blocks {
                return Err(errno!(EINVAL, "invalid filesystem metadata block"));
            }
            if blocks[..index].iter().any(|&(previous, _)| previous == bid) {
                return Err(errno!(EEXIST, "duplicate filesystem metadata block"));
            }
        }
        let _guard = self.journal_write_lock.lock();
        if JOURNAL_FAULT_STAGE.load(Ordering::Relaxed) == 0 {
            if blocks.len() == 1 {
                let (bid, payload) = blocks[0];
                // Keep lazy checkpoint table coherent so a later checkpoint
                // cannot overwrite this newer single-block update with stale data.
                {
                    let mut lazy = self.lazy_journal.lock();
                    lazy.uncheckpointed_home.remove(&bid);
                }
                self.write_device_bytes(Bid::new(bid as u64).to_offset(), payload)?;
                return self.flush_device();
            }
            return self.write_metadata_blocks_lazy(blocks);
        }
        {
            let mut lazy = self.lazy_journal.lock();
            self.flush_lazy_checkpoint_locked(&mut lazy)?;
            lazy.loaded = false;
        }
        let transaction = match self.begin_journal_transaction() {
            Ok(transaction) => Some(transaction),
            Err(err) if err.error() == Errno::EOPNOTSUPP => None,
            Err(err) => return Err(err),
        };
        let Some(mut transaction) = transaction else {
            self.write_sorted_home_blocks(blocks)?;
            return Ok(());
        };
        for &(bid, payload) in blocks {
            transaction.add_block(bid, payload)?;
        }
        let sequence = transaction.sequence();
        self.write_journal_transaction(transaction)?;
        self.write_sorted_home_blocks(blocks)?;
        inject_journal_fault(FAULT_BEFORE_HOME_FLUSH);
        self.flush_device()?;
        inject_journal_fault(FAULT_BEFORE_CHECKPOINT);
        self.checkpoint_journal(sequence)
    }

    fn checkpoint_journal(&self, sequence: u32) -> Result<()> {
        let journal_ino = self.super_block.journal_inode();
        if journal_ino == 0 {
            return Err(errno!(EOPNOTSUPP, "filesystem has no internal journal"));
        }
        let inode = self.read_inode(journal_ino)?;
        let mut block = self.read_journal_block(&inode, 0)?;
        let journal = JournalSuperBlock::parse(&block)?;
        if !journal.needs_recovery() || journal.sequence != sequence {
            return Err(errno!(EAGAIN, "journal checkpoint sequence mismatch"));
        }
        block[JBD2_SEQUENCE_OFFSET..JBD2_SEQUENCE_OFFSET + 4]
            .copy_from_slice(&sequence.wrapping_add(1).to_be_bytes());
        block[JBD2_START_OFFSET..JBD2_START_OFFSET + 4].fill(0);
        let mut reader = VmReader::from(block.as_slice()).to_fallible();
        if inode.write_at(0, &mut reader)? != BLOCK_SIZE {
            return Err(errno!(EIO, "short ext4 journal checkpoint write"));
        }
        inode.sync_data_pages_only()?;
        if JOURNAL_FAULT_STAGE.load(Ordering::Relaxed) != 0 {
            self.flush_device()?;
        }
        Ok(())
    }

    pub(super) fn mark_device_written(&self) {
        self.device_write_seq.fetch_add(1, Ordering::Release);
    }

    pub(super) fn flush_device(&self) -> Result<()> {
        let target_seq = self.device_write_seq.load(Ordering::Acquire);
        if self.flushed_write_seq.load(Ordering::Acquire) >= target_seq {
            return Ok(());
        }
        let _flush_guard = self.flush_lock.lock();
        // Group-commit re-check: a concurrent thread's flush may have already
        // persisted everything up to `target_seq` while we waited.
        if self.flushed_write_seq.load(Ordering::Acquire) >= target_seq {
            return Ok(());
        }
        let flush_to = self.device_write_seq.load(Ordering::Acquire);
        if self.block_device.sync()? != BioStatus::Complete {
            return Err(errno!(EIO, "failed to flush ext4 block device"));
        }
        self.flushed_write_seq
            .fetch_max(flush_to, Ordering::Release);
        Ok(())
    }

    fn write_device_bytes(&self, offset: usize, payload: &[u8]) -> Result<()> {
        self.block_device
            .write(offset, &mut VmReader::from(payload).to_fallible())
            .map_err(|_| errno!(EIO, "failed to write block device"))?;
        self.mark_device_written();
        Ok(())
    }

    fn write_super_block_copies(&self) -> Result<()> {
        let (raw_sb, backups) = {
            let mut state = self.super_block.write_state();
            state.set_wtime(utils::now());
            let raw_sb = self.super_block.to_raw(&state);
            let nr_block_groups = self.super_block.nr_block_groups() as usize;
            let mut backups = Vec::new();
            for group_idx in 1..nr_block_groups {
                if self.super_block.is_backup_group(group_idx) {
                    let mut backup_sb = raw_sb;
                    backup_sb.block_group_idx = group_idx as u16;
                    let offset = Bid::new(self.super_block.bid(group_idx) as u64).to_offset();
                    backups.push((backup_sb, offset));
                }
            }
            (raw_sb, backups)
        };

        self.write_device_bytes(SUPER_BLOCK_OFFSET, raw_sb.as_bytes())?;
        for (backup_sb, offset) in backups {
            self.write_device_bytes(offset, backup_sb.as_bytes())?;
        }
        self.flush_device()?;
        self.super_block.write_state().clear_dirty();
        Ok(())
    }

    fn mark_super_block_unclean(&self) -> Result<()> {
        let raw_sb = {
            let mut state = self.super_block.write_state();
            state.mark_unclean();
            state.set_wtime(utils::now());
            self.super_block.to_raw(&state)
        };
        self.write_device_bytes(SUPER_BLOCK_OFFSET, raw_sb.as_bytes())?;
        self.flush_device()?;
        self.super_block.write_state().clear_dirty();
        Ok(())
    }

    fn mark_super_block_clean(&self) -> Result<()> {
        self.super_block.write_state().mark_clean();
        self.write_super_block_copies()
    }

    fn sync_recovery_superblock(&self) -> Result<()> {
        let mut state = self.super_block.write_state();
        if !state.is_dirty() {
            return Ok(());
        }
        state.set_wtime(utils::now());
        let raw_sb = self.super_block.to_raw(&state);
        self.write_device_bytes(SUPER_BLOCK_OFFSET, raw_sb.as_bytes())?;
        let nr_block_groups = self.super_block.nr_block_groups() as usize;
        for group_idx in 1..nr_block_groups {
            if !self.super_block.is_backup_group(group_idx) {
                continue;
            }
            let mut backup_sb = raw_sb;
            backup_sb.block_group_idx = group_idx as u16;
            let offset = Bid::new(self.super_block.bid(group_idx) as u64).to_offset();
            self.write_device_bytes(offset, backup_sb.as_bytes())?;
        }
        state.clear_dirty();
        Ok(())
    }

    /// Returns the block device.
    pub(super) fn block_device(&self) -> &dyn BlockDevice {
        self.block_device.as_ref()
    }

    /// Returns the writeback error record shared by this filesystem's page caches.
    pub(super) fn fs_error_record(&self) -> &Arc<ErrorRecord> {
        &self.fs_error_record
    }

    pub(super) const fn fs_name(&self) -> &'static str {
        match self.mount_flavor {
            MountFlavor::Ext2 => "ext2",
            MountFlavor::Ext4 => "ext4",
        }
    }

    pub(super) const fn has_extents(&self) -> bool {
        self.super_block.has_extents()
    }

    /// Returns the maximum regular file size supported by this EXT instance.
    pub(super) fn max_file_size(&self) -> usize {
        self.super_block.max_file_size()
    }

    /// Returns whether Minix-style total blocks should be reported.
    pub(super) fn uses_minix_df(&self) -> bool {
        matches!(
            self.mount_options.stat_block_accounting,
            StatBlockAccounting::IncludeOverhead
        )
    }

    /// Returns the per file system flags.
    pub(super) fn fs_flags(&self) -> FsFlags {
        self.flags.load(Ordering::Relaxed)
    }

    /// Sets the per file system flags.
    pub(super) fn set_fs_flags(&self, flags: FsFlags) -> Result<()> {
        let old_flags = self.fs_flags();
        if self.has_journal()
            && old_flags.contains(FsFlags::RDONLY)
            && !flags.contains(FsFlags::RDONLY)
        {
            let state = self.super_block.read_state().state();
            if !state.contains(FsState::VALID) || state.contains(FsState::ERROR) {
                return Err(errno!(
                    EUCLEAN,
                    "ext4 requires repair before writable remount"
                ));
            }
        }
        if !old_flags.contains(FsFlags::RDONLY) && flags.contains(FsFlags::RDONLY) {
            self.sync_all()?;
            self.flush_lazy_checkpoint()?;
            self.flush_device()?;
            self.flags.store(flags, Ordering::Relaxed);
            if self.has_journal() {
                self.mark_super_block_clean()?;
            }
            return Ok(());
        }
        if self.has_journal()
            && old_flags.contains(FsFlags::RDONLY)
            && !flags.contains(FsFlags::RDONLY)
        {
            self.mark_super_block_unclean()?;
        }
        self.flags.store(flags, Ordering::Relaxed);
        Ok(())
    }

    /// Returns a reference to the block group at `group_idx`.
    pub(super) fn block_group(&self, group_idx: usize) -> &BlockGroup {
        &self.block_groups[group_idx]
    }

    /// Returns immutable superblock information and access to its runtime state.
    pub(super) fn super_block(&self) -> &SuperBlock {
        &self.super_block
    }

    /// Returns the device ID of the underlying block device.
    pub(super) fn container_device_id(&self) -> DeviceId {
        self.block_device.id()
    }

    /// Returns the fs event subscriber stats.
    pub(super) fn fs_event_subscriber_stats(&self) -> &FsEventSubscriberStats {
        &self.fs_event_subscriber_stats
    }

    /// Returns the root inode.
    pub(super) fn root_inode(&self) -> Result<Arc<Inode>> {
        self.read_inode(ROOT_INO)
    }

    /// Reads an inode via per-block-group inode cache.
    pub(super) fn read_inode(&self, ino: Ext4Ino) -> Result<Arc<Inode>> {
        if ino == 0 {
            return Err(errno!(ENOENT, "inode 0 is not valid in ext2"));
        }
        let group = self
            .find_group(ino)
            .ok_or_else(|| errno!(EIO, "block group index out of range"))?;
        group.lookup_inode(ino, self.self_ref.clone())
    }

    /// Inserts a newly created inode into the corresponding block-group cache.
    pub(super) fn insert_inode(&self, inode: Arc<Inode>) {
        let ino = inode.ino();
        if ino == 0 {
            return;
        }
        if let Some(group) = self.find_group(ino) {
            group.insert_inode(inode);
        }
    }

    /// Removes one inode from the live block-group cache.
    pub(super) fn remove_inode(&self, ino: Ext4Ino) -> Option<Arc<Inode>> {
        if ino == 0 {
            return None;
        }
        self.find_group(ino)
            .and_then(|group| group.remove_inode(ino))
    }

    /// Writes an inode descriptor to the group's `PageCache`.
    pub(super) fn write_back_inode_desc(&self, ino: Ext4Ino, raw_inode: &RawInode) -> Result<()> {
        let sb = &self.super_block;
        // Apply ext2 inode-number validity rules before indexing groups.
        let journal_ino = sb.journal_inode();
        if (ino != ROOT_INO && ino != journal_ino && ino < sb.first_ino())
            || ino > sb.total_inodes()
        {
            return Err(errno!(EINVAL, "inode number out of valid range"));
        }

        let group = self
            .find_group(ino)
            .ok_or_else(|| errno!(EIO, "block group index out of range"))?;

        if self.has_journal() && ino != journal_ino {
            let _inode_table_guard = self.inode_table_write_lock.lock();
            group.write_back_inode_desc(ino, raw_inode)?;
            let inode_idx = ((ino - 1) % sb.nr_inodes_per_group()) as usize;
            let inode_size = group.inode_size();
            let inode_offset = inode_idx
                .checked_mul(inode_size)
                .ok_or_else(|| errno!(EIO, "inode table offset overflow"))?;
            let block_offset = inode_offset / BLOCK_SIZE;
            let in_block_offset = inode_offset % BLOCK_SIZE;
            if in_block_offset + inode_size > BLOCK_SIZE {
                return Err(errno!(EUCLEAN, "inode crosses filesystem block boundary"));
            }
            let block_bid = group
                .inode_table_bid()
                .checked_add(block_offset as u32)
                .ok_or_else(|| errno!(EIO, "inode table block overflow"))?;
            let mut block = vec![0u8; BLOCK_SIZE];
            group.read_inode_table_block(block_offset, &mut block)?;
            block[in_block_offset..in_block_offset + inode_size]
                .copy_from_slice(&raw_inode.as_bytes()[..inode_size]);
            self.stage_metadata_block(block_bid, &block);
            return Ok(());
        }

        group.write_back_inode_desc(ino, raw_inode)
    }

    /// Allocates up to `count` contiguous blocks.
    pub(super) fn alloc_blocks(&self, count: u32, goal: Ext4Bid) -> Result<Range<Ext4Bid>> {
        if count == 0 {
            return Err(errno!(EINVAL, "zero block allocation requested"));
        }

        let _operation = self.allocator.operation();
        let sb = &self.super_block;
        let nr_block_groups = sb.nr_block_groups() as usize;
        let first_data_block = sb.first_data_block();
        let nr_blocks_per_group = sb.nr_blocks_per_group();
        let reserved_floor = if sb.reserved_blocks_count() == 0
            || Self::can_use_reserved_blocks(sb.default_reserved_uid(), sb.default_reserved_gid())
        {
            0
        } else {
            sb.reserved_blocks_count()
        };
        let reservation = self.allocator.claim(count, reserved_floor)?;
        let count = reservation.count();

        let goal_group = if goal > first_data_block {
            ((goal - first_data_block) / nr_blocks_per_group) as usize
        } else {
            0
        }
        .min(nr_block_groups - 1);

        let mut first_io_err = None;

        // Pass 1: when allocating multiple blocks, prefer a group that can
        // satisfy the full contiguous run before falling back to fragmented
        // allocations in the goal group.
        if count > 1 {
            for group_search_offset in 0..nr_block_groups {
                let group_idx = (goal_group + group_search_offset) % nr_block_groups;
                let group = &self.block_groups[group_idx];

                let range = match group.alloc_blocks_contiguous(count) {
                    Ok(range) => range,
                    Err(err) => {
                        if first_io_err.is_none() {
                            first_io_err = Some(err);
                        }
                        continue;
                    }
                };
                if !range.is_empty() {
                    let allocated_count = range.end - range.start;
                    let mut state = sb.write_state();
                    if let Err(error) = state.dec_free_blocks(allocated_count) {
                        let first = group.first_block();
                        group.free_blocks((range.start - first)..(range.end - first))?;
                        return Err(error);
                    }
                    reservation.consume(allocated_count);
                    return Ok(range);
                }
            }
        }

        // Pass 2: fallback to halving allocation within any group with free blocks.
        for group_search_offset in 0..nr_block_groups {
            let group_idx = (goal_group + group_search_offset) % nr_block_groups;
            let group = &self.block_groups[group_idx];

            let range = match group.alloc_blocks(count) {
                Ok(range) => range,
                Err(err) => {
                    if first_io_err.is_none() {
                        first_io_err = Some(err);
                    }
                    continue;
                }
            };
            if !range.is_empty() {
                let allocated_count = range.end - range.start;
                // The group guard has been released before publishing counts.
                let mut state = sb.write_state();
                if let Err(error) = state.dec_free_blocks(allocated_count) {
                    let first = group.first_block();
                    group.free_blocks((range.start - first)..(range.end - first))?;
                    return Err(error);
                }
                reservation.consume(allocated_count);
                self.allocation_dirty.store(true, Ordering::Release);
                return Ok(range);
            }
        }

        if let Some(err) = first_io_err {
            return Err(err);
        }

        Err(errno!(ENOSPC, "no free blocks available in any group"))
    }

    /// Returns a fallback block-group goal for an independent extent tree.
    pub(super) fn extent_allocation_goal(&self) -> Ext4Bid {
        let group = self.allocator.home_group(self.block_groups.len());
        self.block_groups[group].first_block()
    }

    /// Frees a range of blocks starting at `start`.
    /// An error may leave only part of the range freed.
    pub(super) fn free_blocks(&self, start: Ext4Bid, count: u32) -> Result<()> {
        if count == 0 {
            return Ok(());
        }

        if self.has_journal() {
            self.flush_lazy_if_overlapping(start, count);
        }
        let _operation = self.allocator.operation();
        let sb = &self.super_block;
        let mut state = sb.write_state();
        if !sb.is_data_block_valid(start, count) {
            return Err(errno!(EIO, "freeing invalid data block range"));
        }
        if state.free_blocks_count().checked_add(count).is_none() {
            return Err(errno!(EIO, "free block counter overflow"));
        }
        if self.has_journal() {
            self.discard_pending_metadata_range(start, count);
        }
        let nr_blocks_per_group = sb.nr_blocks_per_group();
        let first_data_block = sb.first_data_block();

        let mut current_block = start;
        let mut remaining_blocks = count;

        while remaining_blocks > 0 {
            let group_idx = ((current_block - first_data_block) / nr_blocks_per_group) as usize;
            let group = &self.block_groups[group_idx];

            let group_first_block = group.first_block();
            let group_last_block = group.last_block();
            let group_size = group_last_block - group_first_block + 1;
            let group_start_bit = current_block - group_first_block;
            let blocks_in_group = remaining_blocks.min(group_size - group_start_bit);
            let freed_count =
                group.free_blocks(group_start_bit..(group_start_bit + blocks_in_group))?;
            if freed_count > 0 {
                state.inc_free_blocks(freed_count)?;
                self.allocator.release(freed_count);
                self.allocation_dirty.store(true, Ordering::Release);
            }
            current_block += blocks_in_group;
            remaining_blocks -= blocks_in_group;
        }

        Ok(())
    }

    /// Allocates and initializes a new inode.
    pub(super) fn create_inode(
        &self,
        parent_ino: Ext4Ino,
        inode_type: InodeType,
        perm: FilePerm,
    ) -> Result<Arc<Inode>> {
        if inode_type == InodeType::Unknown {
            return Err(errno!(EINVAL, "cannot create inode with unknown type"));
        }

        let ino = self.alloc_ino(parent_ino, inode_type)?;
        self.allocation_dirty.store(true, Ordering::Release);
        let link_count = if inode_type.is_directory() { 2 } else { 1 };
        let (uid, gid) = Thread::current()
            .and_then(|thread| {
                thread
                    .as_posix_thread()
                    .map(|posix_thread| posix_thread.credentials())
            })
            .map(|credentials| {
                (
                    u32::from(credentials.fsuid()),
                    u32::from(credentials.fsgid()),
                )
            })
            .unwrap_or((0, 0));
        let now = utils::now();
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let inode_desc = InodeDesc::new(
            inode_type,
            perm,
            uid,
            gid,
            link_count,
            generation,
            now,
            self.has_extents(),
        );
        let raw_inode = RawInode::from(&inode_desc);

        let block_group = self
            .find_group(ino)
            .ok_or_else(|| errno!(EIO, "block group index out of range"))?;

        if let Err(err) = self.write_back_inode_desc(ino, &raw_inode) {
            // A concurrent sync may have persisted the allocation already.
            // Rollback must register a new dirty group along with the counters.
            if let Err(cleanup_err) = self.free_inode(ino, inode_type) {
                warn!(
                    "failed to roll back inode {} creation: {:?}",
                    ino, cleanup_err
                );
            }

            return Err(err);
        }

        let block_group_idx = block_group.group_idx();
        Ok(Inode::new(
            ino,
            inode_desc,
            self.super_block.inode_size(),
            block_group_idx,
            self.self_ref.clone(),
        ))
    }

    /// Frees an inode by number.
    pub(super) fn free_inode(&self, ino: Ext4Ino, inode_type: InodeType) -> Result<()> {
        let sb = &self.super_block;
        let mut state = sb.write_state();
        let total_inodes = sb.total_inodes();
        let first_ino = sb.first_ino();
        if ino < first_ino || ino > total_inodes {
            return Err(errno!(EIO, "inode number out of valid range for free"));
        }

        let group = self
            .find_group(ino)
            .ok_or_else(|| errno!(EIO, "block group index out of range"))?;

        if state.free_inodes_count().checked_add(1).is_none() {
            return Err(errno!(EIO, "free inode counter overflow"));
        }
        let was_allocated = group.free_inode(ino, inode_type)?;
        if was_allocated {
            state.inc_free_inodes()?;
            self.allocation_dirty.store(true, Ordering::Release);
        }

        Ok(())
    }

    /// Submits an asynchronous block read starting at `bid`.
    pub(super) fn read_blocks_async(
        &self,
        bid: Ext4Bid,
        bio_segment: BioSegment,
        complete_fn: Option<BioCompleteFn>,
        io_batch: &mut IoBatch,
    ) -> Result<()> {
        self.block_device.read_blocks_async(
            Bid::new(bid as u64),
            vec![bio_segment],
            complete_fn,
            io_batch,
        )?;
        Ok(())
    }

    /// Reads blocks synchronously starting at `bid`.
    pub(super) fn read_blocks(&self, bid: Ext4Bid, bio_segment: BioSegment) -> Result<()> {
        let bio_status = self
            .block_device
            .read_blocks(Bid::new(bid as u64), vec![bio_segment])?;
        match bio_status {
            BioStatus::Complete => Ok(()),
            _ => Err(errno!(EIO, "failed to read blocks from block device")),
        }
    }

    /// Submits an asynchronous block write starting at `bid`.
    pub(super) fn write_blocks_async(
        &self,
        bid: Ext4Bid,
        bio_segment: BioSegment,
        complete_fn: Option<BioCompleteFn>,
        io_batch: &mut IoBatch,
    ) -> Result<()> {
        self.block_device.write_blocks_async(
            Bid::new(bid as u64),
            vec![bio_segment],
            complete_fn,
            io_batch,
        )?;
        self.mark_device_written();
        Ok(())
    }

    /// Writes blocks synchronously starting at `bid`.
    pub(super) fn write_blocks(&self, bid: Ext4Bid, bio_segment: BioSegment) -> Result<()> {
        let bio_status = self
            .block_device
            .write_blocks(Bid::new(bid as u64), vec![bio_segment])?;
        match bio_status {
            BioStatus::Complete => {
                self.mark_device_written();
                Ok(())
            }
            _ => Err(errno!(EIO, "failed to write blocks to block device")),
        }
    }

    /// Stages cached inodes and block-group-local metadata in all groups.
    ///
    /// This intentionally performs no device flush: callers issue one final
    /// flush after all inode, allocation, and superblock state is staged.
    pub(super) fn sync_all(&self) -> Result<()> {
        if self.has_journal() {
            for group in &self.block_groups {
                group.sync_inodes_without_table()?;
            }
            return self.sync_allocation_metadata();
        }
        for group in &self.block_groups {
            group.sync_inodes()?;
        }
        self.sync_allocation_metadata()
    }

    /// Writes allocation bitmaps and complete primary and backup metadata copies.
    ///
    /// Visits all groups, but skips writing metadata copies when allocation
    /// state is clean. Failed writes retain the superblock's dirty state so
    /// retrying repeats the complete primary and backup writeback.
    pub(super) fn sync_allocation_metadata(&self) -> Result<()> {
        let _ = self.sync_allocation_metadata_flushed()?;
        Ok(())
    }

    /// Returns `true` if a journaled metadata commit already flushed the block device.
    pub(super) fn sync_allocation_metadata_flushed(&self) -> Result<bool> {
        if self.has_journal() {
            return self.sync_allocation_metadata_journaled();
        }
        // Wait for bitmap/count publication before taking the state lock.
        // Allocation holds the shared gate, never a group guard while publishing.
        let _synchronization = self.allocator.synchronize();
        let mut state = self.super_block.write_state();
        // Descriptor staging clears group dirty flags. Keep the existing
        // superblock state dirty until all metadata copies reach the device.
        if self.block_groups.iter().any(|group| group.is_desc_dirty()) {
            state.set_wtime(utils::now());
        }
        let mut total_free_blocks = 0u32;
        let mut total_free_inodes = 0u32;
        for group in &self.block_groups {
            group.sync_metadata(&self.group_descriptors_segment)?;
            total_free_blocks += u32::from(group.free_blocks_count());
            total_free_inodes += u32::from(group.free_inodes_count());
        }
        if !state.is_dirty() {
            return Ok(false);
        }
        state.set_free_blocks_count(total_free_blocks);
        self.allocator.reconcile(total_free_blocks);
        state.set_free_inodes_count(total_free_inodes);
        state.set_wtime(utils::now());

        let sb = &self.super_block;
        let mut raw = sb.to_raw(&state);
        self.write_sb_and_group_descs(&raw, SUPER_BLOCK_OFFSET, sb.group_descriptors_bid(0))?;
        for group_idx in 1..sb.nr_block_groups() as usize {
            if !sb.is_backup_group(group_idx) {
                continue;
            }
            raw.block_group_idx = group_idx as u16;
            self.write_sb_and_group_descs(
                &raw,
                Bid::new(u64::from(sb.bid(group_idx))).to_offset(),
                sb.group_descriptors_bid(group_idx),
            )?;
        }
        state.clear_dirty();
        Ok(false)
    }

    pub(super) fn has_allocation_dirty(&self) -> bool {
        self.allocation_dirty.load(Ordering::Acquire)
    }

    pub(super) fn sync_dirty_dirs_for_journal(&self) -> Result<()> {
        for group in &self.block_groups {
            group.sync_dirty_dirs_without_table()?;
        }
        Ok(())
    }

    fn sync_allocation_metadata_journaled(&self) -> Result<bool> {
        let alloc_dirty = self.allocation_dirty.swap(false, Ordering::AcqRel);
        let _synchronization = alloc_dirty.then(|| self.allocator.synchronize());
        let _metadata_sync_guard = self.metadata_sync_lock.lock();
        let mut bitmap_payloads = Vec::new();
        if alloc_dirty {
            let mut dirty_desc_block_indices = Vec::new();
            let group_desc_size = self.super_block.group_desc_size();
            let mut total_free_blocks = 0u32;
            let mut total_free_inodes = 0u32;
            for (group_idx, group) in self.block_groups.iter().enumerate() {
                bitmap_payloads.extend(group.allocation_bitmap_snapshots());
                if group.stage_descriptor(&self.group_descriptors_segment)? {
                    let block_idx = (group_idx * group_desc_size) / BLOCK_SIZE;
                    if dirty_desc_block_indices.last() != Some(&block_idx) {
                        dirty_desc_block_indices.push(block_idx);
                    }
                }
                total_free_blocks += u32::from(group.free_blocks_count());
                total_free_inodes += u32::from(group.free_inodes_count());
            }

            let group_desc_dirty = !dirty_desc_block_indices.is_empty();
            let primary_sb = {
                let mut state = self.super_block.write_state();
                if group_desc_dirty {
                    state.set_wtime(utils::now());
                }
                if state.is_dirty() {
                    state.set_free_blocks_count(total_free_blocks);
                    self.allocator.reconcile(total_free_blocks);
                    state.set_free_inodes_count(total_free_inodes);
                    state.set_wtime(utils::now());

                    let raw = self.super_block.to_raw(&state);
                    state.clear_dirty();
                    Some(raw)
                } else {
                    None
                }
            };

            if let Some(raw_sb) = primary_sb {
                // Only journal the primary superblock and the specific dirty primary
                // group-descriptor blocks (matching Linux ext4; backup superblocks
                // are not rewritten on every journal commit).
                self.stage_primary_sb_and_dirty_group_descs(
                    &raw_sb,
                    SUPER_BLOCK_OFFSET,
                    self.super_block.group_descriptors_bid(0),
                    &dirty_desc_block_indices,
                )?;
            }
        }

        let pending = core::mem::take(&mut *self.pending_metadata.lock());
        let pending_for_restore = pending.clone();
        if !pending.is_empty() || !bitmap_payloads.is_empty() {
            let mut metadata_payloads = pending;
            metadata_payloads.extend(bitmap_payloads);
            let blocks: Vec<(Ext4Bid, &[u8])> = metadata_payloads
                .iter()
                .map(|(bid, payload)| (*bid, payload.as_slice()))
                .collect();
            if let Err(err) = self.write_metadata_blocks(&blocks) {
                self.pending_metadata.lock().extend(pending_for_restore);
                if alloc_dirty {
                    self.allocation_dirty.store(true, Ordering::Release);
                }
                return Err(err);
            }
            if alloc_dirty {
                for group in &self.block_groups {
                    group.clear_allocation_bitmap_dirty();
                }
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn stage_primary_sb_and_dirty_group_descs(
        &self,
        raw_sb: &RawSuperBlock,
        sb_offset: usize,
        group_desc_bid: Ext4Bid,
        dirty_desc_block_indices: &[usize],
    ) -> Result<()> {
        let group_desc_bytes =
            (self.super_block.nr_block_groups() as usize) * self.super_block.group_desc_size();
        for &index in dirty_desc_block_indices {
            let offset = index * BLOCK_SIZE;
            if offset >= group_desc_bytes {
                continue;
            }
            let mut payload = vec![0u8; BLOCK_SIZE];
            let len = (group_desc_bytes - offset).min(BLOCK_SIZE);
            self.group_descriptors_segment
                .read_bytes(offset, &mut payload[..len])?;
            self.stage_metadata_block(group_desc_bid + index as u32, &payload);
        }

        let superblock_bid = (sb_offset / BLOCK_SIZE) as u32;
        let superblock_base = superblock_bid as usize * BLOCK_SIZE;
        let mut superblock_payload = vec![0u8; BLOCK_SIZE];
        let mut writer = VmWriter::from(superblock_payload.as_mut_slice()).to_fallible();
        self.block_device
            .read(superblock_base, &mut writer)
            .map_err(|_| errno!(EIO, "failed to read superblock block"))?;
        let superblock_offset = sb_offset - superblock_base;
        let raw_superblock = raw_sb.as_bytes();
        if superblock_offset + raw_superblock.len() > BLOCK_SIZE {
            return Err(errno!(EUCLEAN, "superblock crosses block boundary"));
        }
        superblock_payload[superblock_offset..superblock_offset + raw_superblock.len()]
            .copy_from_slice(raw_superblock);
        self.stage_metadata_block(superblock_bid, &superblock_payload);
        Ok(())
    }

    /// Allocates a new inode number.
    fn alloc_ino(&self, parent_ino: Ext4Ino, inode_type: InodeType) -> Result<Ext4Ino> {
        let sb = &self.super_block;
        let mut state = sb.write_state();
        let nr_block_groups = sb.nr_block_groups() as usize;
        let nr_inodes_per_group = sb.nr_inodes_per_group();
        let total_inodes = sb.total_inodes();
        if parent_ino < ROOT_INO || parent_ino > total_inodes {
            return Err(errno!(EIO, "parent inode number out of range"));
        }
        if state.free_inodes_count() == 0 {
            return Err(errno!(ENOSPC, "no free inodes on device"));
        }

        let parent_group_idx = ((parent_ino - 1) / nr_inodes_per_group) as usize;
        for group_search_offset in 0..nr_block_groups {
            let group_idx = (parent_group_idx + group_search_offset) % nr_block_groups;
            let group = &self.block_groups[group_idx];
            let Some(inode_idx) = group.alloc_ino(inode_type)? else {
                continue;
            };

            let ino = (group_idx as u32) * nr_inodes_per_group + inode_idx + 1;
            if ino < sb.first_ino() || ino > total_inodes {
                return Err(errno!(EIO, "allocated inode number out of valid range"));
            }
            state.dec_free_inodes()?;

            return Ok(ino);
        }

        Err(errno!(ENOSPC, "no free inodes available in any group"))
    }

    /// Finds the block group that owns an inode number.
    fn find_group(&self, ino: Ext4Ino) -> Option<&BlockGroup> {
        debug_assert!(ino > 0);
        let group_idx = ((ino - 1) / self.super_block.nr_inodes_per_group()) as usize;
        self.block_groups.get(group_idx)
    }

    /// Returns whether the caller may consume the filesystem's reserved blocks.
    fn can_use_reserved_blocks(reserved_uid: u32, reserved_gid: u32) -> bool {
        let Some(thread) = Thread::current() else {
            return true;
        };
        let Some(posix_thread) = thread.as_posix_thread() else {
            return true;
        };

        if lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            posix_thread,
            CapSet::SYS_RESOURCE,
        ))
        .is_ok()
        {
            return true;
        }

        let credentials = posix_thread.credentials();
        if u32::from(credentials.fsuid()) == reserved_uid {
            return true;
        }

        let reserved_gid_value = Gid::from(reserved_gid);
        if !reserved_gid_value.is_root() {
            if credentials.fsgid() == reserved_gid_value {
                return true;
            }
            if credentials.groups().contains(&reserved_gid_value) {
                return true;
            }
        }

        false
    }

    /// Persists one copy of the superblock and group descriptor table into the given block group.
    fn write_sb_and_group_descs(
        &self,
        raw_sb: &RawSuperBlock,
        sb_offset: usize,
        group_desc_bid: Ext4Bid,
    ) -> Result<()> {
        let group_desc_segment = self.group_descriptors_segment.clone();
        let bio_segment = BioSegment::new_from_segment(group_desc_segment, BioDirection::ToDevice);
        self.write_blocks(group_desc_bid, bio_segment)
            .map_err(|_| errno!(EIO, "failed to write group descriptor table"))?;
        if self
            .block_device
            .write_bytes(sb_offset, raw_sb.as_bytes())
            .is_err()
        {
            return Err(errno!(EIO, "failed to write superblock"));
        }
        Ok(())
    }
}

#[cfg(ktest)]
mod test {

    use ostd::prelude::*;

    use super::*;
    use crate::{
        fs::{
            file::SyncMode,
            fs_impls::ext4::{
                block_group::RawBlockGroup,
                test_utils::{
                    BlockBitmapInit, ExtFixtureBuilder, InodeBitmapInit, RawInodeBuilder,
                    assert_errno, create_file, default_fixture, write_raw_inode_to_disk,
                },
            },
            vfs::{file_system::FileSystem as FileSystemTrait, inode::Inode as VfsInodeTrait},
        },
        time::clocks,
    };

    fn make_raw_inode(mode: u16, link_count: u16, dtime: u32) -> RawInode {
        RawInodeBuilder::new(mode)
            .link_count(link_count)
            .dtime(dtime)
            .build()
    }

    #[ktest]
    fn mount_and_inode_loading_report_feature_errors() {
        // Keep precise errno and per-inode INDEX checks here. Userspace mount
        // regressions separately cover the supported/unsupported image matrix.
        // dir_index is a superblock capability; INDEX is a per-inode flag.
        let cases = [
            (
                "extents as ext2",
                MountFlavor::Ext2,
                0,
                1 << 6,
                false,
                Some(Errno::EINVAL),
                None,
            ),
            (
                "ext4 without extents",
                MountFlavor::Ext4,
                0,
                0,
                false,
                Some(Errno::EINVAL),
                None,
            ),
            (
                "journal as ext2",
                MountFlavor::Ext2,
                1 << 2,
                0,
                false,
                Some(Errno::EOPNOTSUPP),
                None,
            ),
            (
                "ext4 dir_index",
                MountFlavor::Ext4,
                1 << 5,
                1 << 6,
                false,
                None,
                None,
            ),
            (
                "ext2 dir_index",
                MountFlavor::Ext2,
                1 << 5,
                0,
                false,
                None,
                None,
            ),
            (
                "ext4 indexed inode",
                MountFlavor::Ext4,
                0,
                1 << 6,
                true,
                None,
                None,
            ),
            (
                "ext2 indexed inode",
                MountFlavor::Ext2,
                0,
                0,
                true,
                None,
                None,
            ),
            (
                "ext4 linear directory",
                MountFlavor::Ext4,
                0,
                1 << 6,
                false,
                None,
                None,
            ),
        ];
        for (case, flavor, compat, incompat, indexed, mount_error, inode_error) in cases {
            let f = ExtFixtureBuilder::new(1, 256).build().unwrap();
            let mut raw = f
                .disk
                .segment()
                .read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)
                .unwrap();
            raw.feature_compat |= compat;
            raw.feature_incompat |= incompat;
            f.disk.write_super_block(&raw);
            if indexed {
                let mut root = RawInodeBuilder::new(InodeType::Dir as u16 | 0o755)
                    .link_count(2)
                    .build();
                root.flags = 1 << 12;
                write_raw_inode_to_disk(&f.sb, &f.descs, ROOT_INO, &root, &f.disk);
            }
            let mounted = Ext4::open(
                f.disk.clone() as Arc<dyn BlockDevice>,
                FsFlags::empty(),
                flavor,
                None,
            );
            if let Some(error) = mount_error {
                assert_errno!(mounted, error, "{}", case);
                continue;
            }
            let mounted = mounted.unwrap();
            if let Some(error) = inode_error {
                assert_errno!(mounted.root_inode(), error, "{}", case);
            } else {
                mounted.root_inode().unwrap();
            }
        }
    }

    #[ktest]
    fn inode_sync_serializes_superblock_and_allocation_metadata() {
        for flavor in [MountFlavor::Ext2, MountFlavor::Ext4] {
            clocks::init_for_ktest();
            let f = ExtFixtureBuilder::new(1, 256)
                .with_free_blocks(64, 64)
                .with_free_inodes(1000, 1000)
                .with_group0_used_dirs(1)
                .build()
                .unwrap();
            let mut raw = f
                .disk
                .segment()
                .read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)
                .unwrap();
            if flavor == MountFlavor::Ext4 {
                raw.feature_incompat |= 1 << 6;
            }
            raw.feature_compat |= 1 << 31;
            raw.uuid = [0x37; 16];
            raw.mtime = Duration::from_secs(123).into();
            raw.mnt_count = 7;
            f.disk.write_super_block(&raw);
            let ext4 = Ext4::open(
                f.disk.clone() as Arc<dyn BlockDevice>,
                FsFlags::empty(),
                flavor,
                None,
            )
            .unwrap();
            assert_eq!(
                ext4.fs_name(),
                if flavor == MountFlavor::Ext4 {
                    "ext4"
                } else {
                    "ext2"
                }
            );
            let file = ext4
                .create_inode(
                    ROOT_INO,
                    InodeType::File,
                    FilePerm::from_bits_truncate(0o644),
                )
                .unwrap();
            let free_before = ext4.super_block().read_state().free_blocks_count();
            let block_bitmap_offset = Bid::new(f.descs[0].block_bitmap_bid.into()).to_offset();
            let mut block_bitmap_before = [0u8; BLOCK_SIZE];
            f.disk
                .segment()
                .read_bytes(block_bitmap_offset, &mut block_bitmap_before)
                .unwrap();
            let data = [0x5au8; BLOCK_SIZE];
            let mut reader = VmReader::from(&data[..]).to_fallible();
            assert_eq!(file.write_at(0, &mut reader).unwrap(), BLOCK_SIZE);
            file.sync_data().unwrap();
            f.disk.reset_flush_count();

            VfsInodeTrait::sync(file.as_ref(), SyncMode::Full).unwrap();
            assert_eq!(f.disk.flush_count(), 1);
            assert_eq!(
                ext4.super_block().read_state().free_blocks_count(),
                free_before - 1
            );

            let persisted_sb = f
                .disk
                .segment()
                .read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)
                .unwrap();
            assert_eq!(
                persisted_sb.free_blocks_count,
                ext4.super_block().read_state().free_blocks_count()
            );
            // Serialization preserves both halves, apart from updated counters
            // and write time, plus the normalized legacy inode layout fields.
            let mut expected_sb = raw;
            expected_sb.first_ino = ext4.super_block().first_ino();
            expected_sb.inode_size = ext4.super_block().inode_size() as u16;
            expected_sb.free_blocks_count = persisted_sb.free_blocks_count;
            expected_sb.free_inodes_count = persisted_sb.free_inodes_count;
            expected_sb.wtime = persisted_sb.wtime;
            assert_eq!(persisted_sb.as_bytes(), expected_sb.as_bytes());
            let desc_offset = Bid::new(f.sb.group_descriptors_bid(0).into()).to_offset();
            let persisted_desc = f
                .disk
                .segment()
                .read_val::<RawBlockGroup>(desc_offset)
                .unwrap();
            assert_eq!(
                persisted_desc.free_blocks_count,
                ext4.block_group(0).free_blocks_count()
            );
            let mut block_bitmap_after = [0u8; BLOCK_SIZE];
            f.disk
                .segment()
                .read_bytes(block_bitmap_offset, &mut block_bitmap_after)
                .unwrap();
            assert_ne!(block_bitmap_after, block_bitmap_before);
        }
    }

    #[ktest]
    fn inode_sync_reports_flush_failure() {
        clocks::init_for_ktest();
        let f = ExtFixtureBuilder::new(1, 256)
            .with_free_blocks(64, 64)
            .with_free_inodes(1000, 1000)
            .with_group0_used_dirs(1)
            .build()
            .unwrap();
        let file =
            f.fs.create_inode(
                ROOT_INO,
                InodeType::File,
                FilePerm::from_bits_truncate(0o644),
            )
            .unwrap();
        f.disk.set_fail_flush(true);

        assert_errno!(
            VfsInodeTrait::sync(file.as_ref(), SyncMode::Full),
            Errno::EIO
        );
        assert_eq!(f.disk.flush_count(), 1);
    }

    #[ktest]
    fn filesystem_sync_stages_cached_inodes_before_one_final_flush() {
        clocks::init_for_ktest();
        let f = ExtFixtureBuilder::new(1, 256)
            .with_free_blocks(64, 64)
            .with_free_inodes(1000, 1000)
            .with_group0_used_dirs(1)
            .build()
            .unwrap();
        let root = f.root();
        let first = create_file(&root, "first");
        let second = create_file(&root, "second");
        let first_ino = first.ino();
        let second_ino = second.ino();
        let data = [0x5au8; BLOCK_SIZE];
        let mut first_reader = VmReader::from(&data[..]).to_fallible();
        let mut second_reader = VmReader::from(&data[..]).to_fallible();
        first.write_at(0, &mut first_reader).unwrap();
        second.write_at(0, &mut second_reader).unwrap();
        f.disk.reset_flush_count();

        FileSystemTrait::sync(f.fs.as_ref()).unwrap();

        assert_eq!(f.disk.flush_count(), 1);
        let persisted_sb = f
            .disk
            .segment()
            .read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)
            .unwrap();
        assert_eq!(
            persisted_sb.free_blocks_count,
            f.fs.super_block().read_state().free_blocks_count()
        );
        assert_eq!(
            persisted_sb.free_inodes_count,
            f.fs.super_block().read_state().free_inodes_count()
        );
        let desc_offset = Bid::new(f.sb.group_descriptors_bid(0).into()).to_offset();
        let persisted_desc = f
            .disk
            .segment()
            .read_val::<RawBlockGroup>(desc_offset)
            .unwrap();
        assert_eq!(
            persisted_desc.free_blocks_count,
            f.fs.block_group(0).free_blocks_count()
        );

        let remounted = Ext4::open(
            f.disk.clone() as Arc<dyn BlockDevice>,
            FsFlags::empty(),
            MountFlavor::Ext2,
            None,
        )
        .unwrap();
        for ino in [first_ino, second_ino] {
            let persisted_file = remounted.read_inode(ino).unwrap();
            let mut readback = [0u8; BLOCK_SIZE];
            let mut writer = VmWriter::from(&mut readback[..]).to_fallible();
            assert_eq!(
                persisted_file.read_at(0, &mut writer, None).unwrap(),
                BLOCK_SIZE
            );
            assert_eq!(readback, data);
        }
    }

    #[ktest]
    fn sync_metadata_writes_primary_and_backup() {
        clocks::init_for_ktest();
        let fixture = ExtFixtureBuilder::new(3, 512)
            .with_free_blocks(0, 10)
            .with_free_inodes(16, 16)
            .build()
            .unwrap();
        let ext2 = &fixture.fs;
        let disk = &fixture.disk;
        let sb = &fixture.sb;

        let _allocated_ino = ext2.alloc_ino(ROOT_INO, InodeType::File).unwrap();
        let expected_free_inodes = ext2.super_block().read_state().free_inodes_count();
        assert!(ext2.block_group(0).is_desc_dirty());

        // Each failure occurs after bitmap writeback and descriptor staging.
        // The superblock stays dirty until primary and backup copies succeed.
        for failed_bid in [
            sb.group_descriptors_bid(0),
            sb.group_descriptors_bid(1),
            sb.bid(1),
        ] {
            disk.fail_write_block(Some(failed_bid as usize));
            assert!(ext2.sync_allocation_metadata().is_err());
            assert!(ext2.super_block().read_state().is_dirty());
            assert!(!ext2.block_group(0).is_desc_dirty());
        }
        disk.fail_write_block(None);
        ext2.sync_allocation_metadata().unwrap();
        assert!(disk.block_writes(sb.bid(1) as usize) > 0);
        let primary = disk
            .segment()
            .read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)
            .unwrap();
        assert_eq!(primary.free_inodes_count, expected_free_inodes);

        // Preserve the original clean-sync shortcut without a backup flag.
        let backup_writes = disk.block_writes(sb.bid(1) as usize);
        disk.fail_write_block(Some(sb.bid(1) as usize));
        ext2.sync_allocation_metadata().unwrap();
        assert_eq!(disk.block_writes(sb.bid(1) as usize), backup_writes);
        disk.fail_write_block(None);
        ext2.sync_all().unwrap();

        assert!(!ext2.super_block().read_state().is_dirty());
        assert!(!ext2.block_group(0).is_desc_dirty());

        let nr_block_groups = sb.nr_block_groups() as usize;
        let desc_bytes = nr_block_groups * size_of::<RawBlockGroup>();
        let primary_desc_offset = Bid::new(sb.group_descriptors_bid(0) as u64).to_offset();

        let mut primary_desc = vec![0u8; desc_bytes];
        disk.segment()
            .read_bytes(primary_desc_offset, &mut primary_desc)
            .unwrap();
        let primary_sb = disk
            .segment()
            .read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)
            .unwrap();
        assert_eq!(primary_sb.free_inodes_count, expected_free_inodes);

        for idx in 1..nr_block_groups {
            if !sb.is_backup_group(idx) {
                continue;
            }

            let backup_sb = disk
                .segment()
                .read_val::<RawSuperBlock>(Bid::new(sb.bid(idx) as u64).to_offset())
                .unwrap();
            assert_eq!(backup_sb.block_group_idx, idx as u16);

            let mut primary_cmp = primary_sb;
            let mut backup_cmp = backup_sb;
            primary_cmp.block_group_idx = 0;
            backup_cmp.block_group_idx = 0;
            assert_eq!(backup_cmp.as_bytes(), primary_cmp.as_bytes());

            let mut backup_desc = vec![0u8; desc_bytes];
            disk.segment()
                .read_bytes(
                    Bid::new(sb.group_descriptors_bid(idx) as u64).to_offset(),
                    &mut backup_desc,
                )
                .unwrap();
            assert_eq!(backup_desc, primary_desc);
        }

        // Recounted group capacity must also be available to the allocator.
        let range = ext2.alloc_blocks(1, sb.first_data_block()).unwrap();
        assert_eq!(range.end - range.start, 1);
        ext2.free_blocks(range.start, 1).unwrap();
        assert_eq!(
            ext2.super_block().read_state().free_blocks_count(),
            primary_sb.free_blocks_count
        );
    }

    #[ktest]
    fn block_allocation_scans_outside_superblock_publication_lock() {
        use ostd::{
            sync::Mutex,
            task::{Task, TaskOptions},
        };
        clocks::init_for_ktest();
        let f = ExtFixtureBuilder::new(3, 1536)
            .with_blocks_per_group(512)
            .with_group_free_blocks(&[100, 100, 100])
            .build()
            .unwrap();
        let fs = f.fs.clone();
        let results = Arc::new(Mutex::new(Vec::new()));
        let state = fs.super_block().write_state();
        for group in [1, 2] {
            let worker_fs = fs.clone();
            let completed = results.clone();
            TaskOptions::new(move || {
                let result = worker_fs.alloc_blocks(4, group * 512);
                completed.lock().push(result);
            })
            .data(())
            .spawn()
            .unwrap();
        }
        let mut bitmaps_progressed = false;
        for _ in 0..100 {
            Task::yield_now();
            if fs.block_group(1).free_blocks_count() == 96
                && fs.block_group(2).free_blocks_count() == 96
            {
                bitmaps_progressed = true;
                break;
            }
        }
        let sync_result = Arc::new(Mutex::new(None));
        let sync_fs = fs.clone();
        let completed = sync_result.clone();
        TaskOptions::new(move || {
            *completed.lock() = Some(sync_fs.sync_allocation_metadata());
        })
        .data(())
        .spawn()
        .unwrap();
        for _ in 0..20 {
            Task::yield_now();
        }
        let sync_waited_for_publication = sync_result.lock().is_none();
        // Release before asserting so failure cannot strand any worker.
        drop(state);
        while results.lock().len() != 2 || sync_result.lock().is_none() {
            Task::yield_now();
        }
        assert!(bitmaps_progressed);
        assert!(sync_waited_for_publication);
        sync_result.lock().take().unwrap().unwrap();
        assert_eq!(fs.super_block().read_state().free_blocks_count(), 292);
        for range in results.lock().drain(..) {
            let range = range.unwrap();
            assert!(range.start >= 512 && range.end <= 1536);
            fs.free_blocks(range.start, 4).unwrap();
        }
        assert_eq!(fs.super_block().read_state().free_blocks_count(), 300);
    }

    #[ktest]
    fn block_alloc_and_free_single_group_ok() {
        // Happy path: allocate a contiguous run and then free it back.
        let f = ExtFixtureBuilder::new(1, 128)
            .with_free_blocks(31, 31)
            .block_bitmap(BlockBitmapInit::MetadataOnly)
            .build()
            .unwrap();

        // System metadata must remain allocated and outside allocator results.
        let first = f.sb.group_first_block_no(0);
        let metadata = f.fs.block_group(0).metadata();
        for bid in [
            f.descs[0].block_bitmap_bid,
            f.descs[0].inode_bitmap_bid,
            f.descs[0].inode_table_bid,
        ] {
            assert!(metadata.block_bitmap.is_allocated((bid - first) as u16));
        }
        drop(metadata);

        let before_sb_free = f.fs.super_block().read_state().free_blocks_count();
        let before_group_free = f.fs.block_group(0).free_blocks_count();

        let goal = f.sb.group_first_block_no(0);
        let range = f.fs.alloc_blocks(8, goal).unwrap();
        let alloc_len = range.end - range.start;
        assert!((1..=8).contains(&alloc_len));

        {
            let sb = f.fs.super_block();
            assert!(sb.is_data_block_valid(range.start, alloc_len));
            let first_data = sb.first_data_block();
            let start_group = (range.start - first_data) / sb.nr_blocks_per_group();
            let end_group = (range.end - 1 - first_data) / sb.nr_blocks_per_group();
            assert_eq!(start_group, end_group);
        }

        assert_eq!(
            f.fs.block_group(0).free_blocks_count(),
            before_group_free - alloc_len as u16
        );
        assert_eq!(
            f.fs.super_block().read_state().free_blocks_count(),
            before_sb_free - alloc_len
        );

        f.fs.free_blocks(range.start, alloc_len).unwrap();
        assert_eq!(f.fs.block_group(0).free_blocks_count(), before_group_free);
        assert_eq!(
            f.fs.super_block().read_state().free_blocks_count(),
            before_sb_free
        );
    }

    #[ktest]
    fn block_alloc_and_free_invalid_returns_err() {
        // No-space and invalid-request checks.
        let f_nospc = ExtFixtureBuilder::new(1, 128)
            .with_free_blocks(0, 0)
            .block_bitmap(BlockBitmapInit::MetadataOnly)
            .build()
            .unwrap();
        assert_errno!(
            f_nospc.fs.alloc_blocks(1, f_nospc.sb.first_data_block()),
            Errno::ENOSPC
        );
        assert_errno!(
            f_nospc.fs.alloc_blocks(0, f_nospc.sb.first_data_block()),
            Errno::EINVAL
        );

        // Inconsistent counters/bitmap shape should surface as EIO on allocation.
        let f_corrupt = ExtFixtureBuilder::new(1, 128)
            .with_free_blocks(1, 1)
            .block_bitmap(BlockBitmapInit::Full)
            .build()
            .unwrap();
        assert_errno!(
            f_corrupt
                .fs
                .alloc_blocks(1, f_corrupt.sb.first_data_block()),
            Errno::EIO
        );

        // Free-path boundary and system-zone guards.
        let f_free = ExtFixtureBuilder::new(1, 128)
            .with_free_blocks(31, 31)
            .block_bitmap(BlockBitmapInit::MetadataOnly)
            .build()
            .unwrap();
        assert!(f_free.fs.free_blocks(10, 0).is_ok());
        assert_errno!(
            f_free.fs.free_blocks(f_free.sb.first_data_block(), 1),
            Errno::EIO
        );
    }

    #[ktest]
    fn failed_inode_creation_after_allocation_sync_restores_disk_accounting() {
        clocks::init_for_ktest();
        for flavor in [MountFlavor::Ext2, MountFlavor::Ext4] {
            // Inode 33 lives on a different table page from the root, so the
            // first descriptor write must read that page before modifying it.
            let f = ExtFixtureBuilder::new(1, 256)
                .with_mount_flavor(flavor)
                .with_free_inodes(992, 992)
                .inode_bitmap(InodeBitmapInit::ReservedPlus((1..=32).collect()))
                .build()
                .unwrap();
            let bitmap_offset = Bid::new(f.descs[0].inode_bitmap_bid.into()).to_offset();
            let mut bitmap_before = [0u8; BLOCK_SIZE];
            f.disk
                .segment()
                .read_bytes(bitmap_offset, &mut bitmap_before)
                .unwrap();
            let table_bid = f.descs[0].inode_table_bid as usize + 1;
            f.disk.fail_read_block(Some(table_bid));
            let fs = Arc::downgrade(&f.fs);
            f.disk.before_failed_read(move || {
                // Reproduce another inode's fsync between allocation and the
                // failed descriptor write, persisting the temporary allocation.
                let fs = fs.upgrade().unwrap();
                assert!(fs.block_group(0).is_inode_allocated(33));
                fs.sync_allocation_metadata().unwrap();
            });
            assert_errno!(
                f.fs.create_inode(
                    ROOT_INO,
                    InodeType::File,
                    FilePerm::from_bits_truncate(0o644)
                ),
                Errno::EIO
            );
            f.disk.fail_read_block(None);
            assert!(!f.fs.block_group(0).is_inode_allocated(33));
            assert_eq!(f.fs.super_block().read_state().free_inodes_count(), 992);
            assert_eq!(f.fs.block_group(0).free_inodes_count(), 992);

            f.fs.sync_allocation_metadata().unwrap();
            let mut bitmap_after = [0u8; BLOCK_SIZE];
            f.disk
                .segment()
                .read_bytes(bitmap_offset, &mut bitmap_after)
                .unwrap();
            assert_eq!(bitmap_after, bitmap_before);
            let desc_offset = Bid::new(f.sb.group_descriptors_bid(0).into()).to_offset();
            let desc = f
                .disk
                .segment()
                .read_val::<RawBlockGroup>(desc_offset)
                .unwrap();
            let sb = f
                .disk
                .segment()
                .read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)
                .unwrap();
            assert_eq!(desc.free_inodes_count, 992);
            assert_eq!(sb.free_inodes_count, 992);
        }
    }

    #[ktest]
    fn inode_alloc_and_free_single_group_ok() {
        // Allocate one directory inode and verify bitmap/counter transitions.
        let f = ExtFixtureBuilder::new(1, 128)
            .with_free_inodes(16, 16)
            .inode_bitmap(InodeBitmapInit::ReservedOnly)
            .build()
            .unwrap();

        let before_sb_free = f.fs.super_block().read_state().free_inodes_count();
        let before_group_free = f.fs.block_group(0).free_inodes_count();
        let before_used_dirs = {
            let metadata = f.fs.block_group(0).metadata();
            metadata.desc.used_dirs_count
        };

        let ino = f.fs.alloc_ino(ROOT_INO, InodeType::Dir).unwrap();
        assert!(ino >= f.sb.first_ino() && ino <= f.sb.total_inodes());

        let bit = ((ino - 1) % f.sb.nr_inodes_per_group()) as u16;
        let metadata = f.fs.block_group(0).metadata();
        assert!(metadata.inode_bitmap.is_allocated(bit));
        drop(metadata);
        assert_eq!(
            f.fs.super_block().read_state().free_inodes_count(),
            before_sb_free - 1
        );
        assert_eq!(
            f.fs.block_group(0).free_inodes_count(),
            before_group_free - 1
        );
        assert_eq!(
            f.fs.block_group(0).metadata().desc.used_dirs_count,
            before_used_dirs + 1
        );

        // Free path now takes caller-provided inode type; no inode-table read is needed.
        let raw_dir = make_raw_inode(0o040755, 1, 0);
        f.fs.write_back_inode_desc(ino, &raw_dir).unwrap();
        f.fs.free_inode(ino, InodeType::Dir).unwrap();
        assert_eq!(
            f.fs.super_block().read_state().free_inodes_count(),
            before_sb_free
        );
        assert_eq!(f.fs.block_group(0).free_inodes_count(), before_group_free);
        assert_eq!(
            f.fs.block_group(0).metadata().desc.used_dirs_count,
            before_used_dirs
        );
    }

    #[ktest]
    fn inode_alloc_and_free_invalid_returns_err() {
        // No free inode counter means ENOSPC without bitmap scan.
        let f_nospc = ExtFixtureBuilder::new(1, 128)
            .with_free_inodes(0, 0)
            .inode_bitmap(InodeBitmapInit::ReservedOnly)
            .build()
            .unwrap();
        assert_errno!(
            f_nospc.fs.alloc_ino(ROOT_INO, InodeType::File),
            Errno::ENOSPC
        );
        assert_errno!(
            f_nospc
                .fs
                .alloc_ino(f_nospc.sb.total_inodes() + 1, InodeType::File),
            Errno::EIO
        );

        // All inode bitmap bits set -> no allocatable inode.
        let f_full = ExtFixtureBuilder::new(1, 128)
            .with_free_inodes(8, 8)
            .inode_bitmap(InodeBitmapInit::Full)
            .build()
            .unwrap();
        assert_errno!(
            f_full.fs.alloc_ino(ROOT_INO, InodeType::File),
            Errno::ENOSPC
        );

        let f_free = ExtFixtureBuilder::new(1, 128)
            .with_free_inodes(8, 8)
            .inode_bitmap(InodeBitmapInit::ReservedOnly)
            .build()
            .unwrap();
        assert_errno!(
            f_free
                .fs
                .free_inode(f_free.sb.first_ino() - 1, InodeType::File),
            Errno::EIO
        );

        // Already-free inode: should return Ok and keep counters unchanged.
        let target_ino = f_free.sb.first_ino();
        let raw_file = make_raw_inode(0o100644, 1, 0);
        f_free
            .fs
            .write_back_inode_desc(target_ino, &raw_file)
            .unwrap();

        let before_sb = f_free.fs.super_block().read_state().free_inodes_count();
        let before_group = f_free.fs.block_group(0).free_inodes_count();
        f_free.fs.free_inode(target_ino, InodeType::File).unwrap();
        assert_eq!(
            f_free.fs.super_block().read_state().free_inodes_count(),
            before_sb
        );
        assert_eq!(f_free.fs.block_group(0).free_inodes_count(), before_group);
    }

    #[ktest]
    fn inode_cache_reuses_live_inode() {
        let (f, root) = default_fixture();

        let child = create_file(&root, "cache_file");
        let child_ino = child.ino();

        let cached = f.fs.read_inode(child_ino).unwrap();
        assert!(Arc::ptr_eq(&child, &cached));
    }
}

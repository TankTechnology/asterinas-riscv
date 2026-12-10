// SPDX-License-Identifier: MPL-2.0

//! Core `Ext2` filesystem state for a mounted ext2 volume.
//!
//! This module owns `Ext2`, the top-level handle for a mounted ext2 volume.
//! It is the filesystem-wide coordination point for mount state, inode
//! routing, block allocation, and writeback. Group-local metadata and inode
//! caches remain owned by the corresponding `BlockGroup`.
//!
//! # Locking
//!
//! `Ext2` uses an `RwMutex` around the `SuperBlock` for filesystem-wide
//! state: read mode for queries, write mode for allocation, deallocation,
//! and sync. The `block_groups` vector itself is immutable after mount;
//! each `BlockGroup` carries its own internal locks (see `block_group`
//! module documentation). The `group_descriptors_segment` has no dedicated
//! lock — it is loaded once at mount and updated during `sync` under each
//! group's metadata write guard, with disjoint descriptor offsets ensuring
//! no two writers touch the same bytes. `next_generation` is an `AtomicU32`
//! incremented once per newly allocated inode.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use aster_block::bio::BioCompleteFn;
use device_id::DeviceId;
use ostd::mm::HasSize;

use super::{
    block_group::BlockGroup,
    inode::{FilePerm, Inode, InodeDesc, RawInode},
    journal::{
        JBD2_SEQUENCE_OFFSET, JBD2_START_OFFSET, JOURNAL_FLAG_DELETED, JOURNAL_FLAG_ESCAPE,
        JournalRing, JournalSuperBlock, JournalTag, JournalTransaction, parse_descriptor,
        parse_header, parse_revoke, validate_commit,
    },
    prelude::*,
    super_block::{FeatureCompatSet, FsState, RawSuperBlock, SUPER_BLOCK_OFFSET, SuperBlock},
};
use crate::{
    fs::{
        ext2::utils,
        file::StatusFlags,
        vfs::file_system::{AtomicFsFlags, FsEventSubscriberStats, FsFlags},
    },
    process::{Gid, UserNamespace, credentials::capabilities::CapSet, posix_thread::AsPosixThread},
    security::lsm::hooks as lsm_hooks,
    thread::Thread,
};

static JOURNAL_FAULT_STAGE: AtomicU32 = AtomicU32::new(0);

aster_cmdline::define_kv_param!("asterinas.ext4_fault_stage", JOURNAL_FAULT_STAGE);

const FAULT_AFTER_DESCRIPTOR: u32 = 1;
const FAULT_AFTER_COMMIT: u32 = 2;
const FAULT_BEFORE_HOME_FLUSH: u32 = 3;
const FAULT_BEFORE_CHECKPOINT: u32 = 4;

fn inject_journal_fault(stage: u32) {
    if JOURNAL_FAULT_STAGE.swap(0, Ordering::Relaxed) == stage {
        ostd::early_println!("ASTERINAS_EXT4_FAULT_STOP stage={}", stage);
        ostd::power::emergency_restart(ostd::power::ExitCode::Failure);
    }
}

/// The root inode number defined by the ext2 on-disk format.
pub(super) const ROOT_INO: u32 = 2;

/// Top-level handle for a mounted ext2 filesystem.
///
/// Owns the superblock, block group array, and group descriptor table.
/// Filesystem-wide operations are routed through the block group selected by
/// the target inode or block address.
#[derive(Debug)]
pub struct Ext2 {
    /// Backing block device.
    block_device: Arc<dyn BlockDevice>,
    /// Superblock with dirty tracking.
    super_block: RwMutex<Dirty<SuperBlock>>,
    /// Block group descriptors and caches.
    block_groups: Vec<BlockGroup>,
    /// Inodes per group.
    nr_inodes_per_group: u32,
    /// Group descriptor table segment.
    group_descriptors_segment: USegment,
    /// Runtime mount options that affect block-count reporting.
    mount_options: Ext2MountOptions,
    /// Whether this volume was mounted through the ext4 compatibility type.
    mounted_as_ext4: bool,
    /// Blocks reserved for the internal journal.
    journal_blocks: AtomicU32,
    /// Recorded VFS filesystem flags.
    flags: AtomicFsFlags,
    /// FS event stats for VFS.
    fs_event_subscriber_stats: FsEventSubscriberStats,
    /// Per-filesystem inode generation counter.
    next_generation: AtomicU32,
    /// Serializes journal publication, home writes, and checkpointing. Acquired
    /// after ordinary inode locks; the journal inode never starts a transaction.
    journal_write_lock: Mutex<()>,
    /// Serializes the page-cache read/modify snapshot of inode-table blocks.
    /// This lock is deliberately narrower than the pending-metadata lock:
    /// snapshotting must not hold a page-cache operation while waiting for
    /// journal publication or metadata collection.
    inode_table_write_lock: Mutex<()>,
    /// Serializes metadata collection and journal submission across concurrent
    /// inode fsyncs. The journal publication lock alone is too narrow because
    /// staging and pending-metadata extraction happen before publication.
    metadata_sync_lock: Mutex<()>,
    /// Serializes the capture and release of pending frees on ext2 volumes.
    ordered_sync_lock: Mutex<()>,
    /// Excludes final inode reclaim while ext2 captures frees for a sweep.
    pub(super) reclaim_capture_lock: Mutex<()>,
    /// An interrupted orphan reclaim can leave uncaptured frees with disk pointers.
    ordered_reclaim_failed: AtomicBool,
    /// Metadata blocks staged by inode/extent writeback until filesystem sync.
    pending_metadata: Mutex<Vec<(Ext2Bid, Vec<u8>)>>,
    /// Round-robin block-group cursor for page-cache reclamation sweeps.
    reclaim_group_cursor: AtomicUsize,
    /// Weak self reference for inode back-pointers.
    self_ref: Weak<Ext2>,
}

fn next_journal_block(position: u32, first: u32, max_length: u32) -> u32 {
    if position + 1 >= max_length {
        first
    } else {
        position + 1
    }
}

/// Returns whether a journal revoke supersedes a descriptor transaction.
///
/// JBD2 sequence numbers are unsigned and wrap, so a plain `>=` comparison
/// would eventually make a newly wrapped transaction look older than every
/// revoke in the ring.  The half-range comparison is the ordering rule used
/// for serial numbers in the journal protocol.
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
struct Ext2MountOptions {
    stat_block_accounting: StatBlockAccounting,
    noload_journal: bool,
}

impl Ext2MountOptions {
    /// Parses ext2 mount options that control block-count reporting.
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

impl Ext2 {
    /// Opens and loads an Ext2 filesystem from a block device.
    pub(super) fn open(
        device: Arc<dyn BlockDevice>,
        flags: FsFlags,
        data: Option<&str>,
        allow_journal: bool,
    ) -> Result<Arc<Self>> {
        let super_block = {
            let raw_super_block = device.read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)?;
            SuperBlock::try_from_with_journal(raw_super_block, allow_journal)?
        };
        let state = super_block.state();
        if !flags.contains(FsFlags::RDONLY)
            && (!state.contains(FsState::VALID) || state.contains(FsState::ERROR))
        {
            return_errno_with_message!(
                Errno::EUCLEAN,
                "ext2 requires repair before writable mount"
            );
        }
        let block_size = super_block.block_size();
        if block_size != BLOCK_SIZE {
            return_errno_with_message!(Errno::EINVAL, "currently only 4096-byte block size");
        }

        let mount_options = Ext2MountOptions::parse(data);

        let nr_inodes_per_group = super_block.nr_inodes_per_group();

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
                bio_segment,
            )? {
                BioStatus::Complete => {}
                err_status => {
                    error!(
                        "Ext2: Failed to read group descriptor table: {:?}",
                        err_status
                    );
                    return Err(Error::from(err_status));
                }
            }
            let segment: USegment = segment.into();
            segment
        };

        let block_groups = {
            let nr_block_groups = super_block.nr_block_groups() as usize;
            let mut block_groups = Vec::with_capacity(nr_block_groups);
            for group_idx in 0..nr_block_groups {
                let group = BlockGroup::load(
                    &group_descriptors_segment,
                    group_idx,
                    &super_block,
                    device.clone(),
                )?;
                block_groups.push(group);
            }
            block_groups
        };

        let ext2 = Arc::new_cyclic(|weak_self| Ext2 {
            block_device: device,
            super_block: RwMutex::new(Dirty::new(super_block)),
            block_groups,
            nr_inodes_per_group,
            group_descriptors_segment,
            mount_options,
            mounted_as_ext4: allow_journal,
            journal_blocks: AtomicU32::new(0),
            flags: AtomicFsFlags::new(flags),
            fs_event_subscriber_stats: FsEventSubscriberStats::new(),
            next_generation: AtomicU32::new(utils::duration_to_ext2_secs(utils::now())),
            journal_write_lock: Mutex::new(()),
            inode_table_write_lock: Mutex::new(()),
            metadata_sync_lock: Mutex::new(()),
            ordered_sync_lock: Mutex::new(()),
            reclaim_capture_lock: Mutex::new(()),
            ordered_reclaim_failed: AtomicBool::new(false),
            pending_metadata: Mutex::new(Vec::new()),
            reclaim_group_cursor: AtomicUsize::new(0),
            self_ref: weak_self.clone(),
        });

        if allow_journal
            && super_block
                .feature_compat()
                .contains(FeatureCompatSet::HAS_JOURNAL)
        {
            ext2.recover_journal(mount_options.noload_journal)?;
        }

        Ok(ext2)
    }

    /// Returns whether this volume was opened through the ext4 entry point.
    pub(super) fn is_ext4(&self) -> bool {
        self.mounted_as_ext4
    }

    /// Returns the number of blocks reserved for the internal journal.
    pub(super) fn journal_blocks(&self) -> u32 {
        self.journal_blocks.load(Ordering::Relaxed)
    }

    fn recover_journal(&self, noload: bool) -> Result<()> {
        let (journal_ino, journal_dev) = {
            let super_block = self.super_block.read();
            (super_block.journal_inode(), super_block.journal_device())
        };
        if journal_ino == 0 || journal_dev != 0 {
            return_errno_with_message!(Errno::EOPNOTSUPP, "external ext4 journals are unsupported");
        }
        let journal_inode = self.read_inode(journal_ino)?;
        let mut block = vec![0; BLOCK_SIZE];
        let mut writer = VmWriter::from(block.as_mut_slice()).to_fallible();
        if journal_inode.read_at(0, &mut writer, StatusFlags::O_NOATIME)? != BLOCK_SIZE {
            return_errno_with_message!(Errno::EUCLEAN, "truncated ext4 journal superblock");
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
                if header.block_type == 5 {
                    let revoked = parse_revoke(&possible_revoke, sequence)?;
                    revokes.extend(revoked.into_iter().map(|block| (block, sequence)));
                    position = next_journal_block(position, journal.first, journal.max_length);
                }
            }
            let commit = self.read_journal_block(&journal_inode, position)?;
            if commit.iter().all(|byte| *byte == 0) {
                // A crash may leave a descriptor and payload blocks durable
                // without the commit record. JBD2 treats that transaction as
                // uncommitted and discards it during recovery.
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

        // Revoke records can appear in a later transaction than the
        // descriptor they supersede.  Delay all writes until the complete
        // committed prefix has been scanned so an old transaction cannot
        // overwrite a block that was subsequently freed and reused.
        let total_blocks = self.super_block.read().total_blocks();
        for transaction in transactions {
            for (tag, mut payload) in transaction.payloads {
                if tag.flags & JOURNAL_FLAG_DELETED != 0
                    || journal_revoke_supersedes(tag.block_number, transaction.sequence, &revokes)
                {
                    continue;
                }
                if tag.block_number >= total_blocks {
                    return_errno_with_message!(
                        Errno::EUCLEAN,
                        "ext4 journal target is out of range"
                    );
                }
                if tag.flags & JOURNAL_FLAG_ESCAPE != 0 {
                    payload[0..4].copy_from_slice(&0xc03b3998u32.to_be_bytes());
                }
                self.block_device
                    .write_bytes(Bid::new(tag.block_number as u64).to_offset(), &payload)
                    .map_err(|_| {
                        Error::with_message(Errno::EIO, "failed to replay ext4 journal")
                    })?;
            }
        }

        // The clean journal's sequence is the next transaction sequence, not
        // the sequence that was just replayed.  Advancing it prevents the
        // first post-recovery write from reusing an already committed ID.
        block[JBD2_SEQUENCE_OFFSET..JBD2_SEQUENCE_OFFSET + 4]
            .copy_from_slice(&sequence.to_be_bytes());
        block[JBD2_START_OFFSET..JBD2_START_OFFSET + 4].fill(0);
        let mut reader = VmReader::from(block.as_slice()).to_fallible();
        journal_inode.write_at(0, &mut reader)?;
        journal_inode.sync_all()?;
        self.flush_device()?;
        self.super_block.write().clear_journal_recovery();
        self.sync_recovery_superblock()?;
        let sb = **self.super_block.read();
        let descriptor_segment = self.group_descriptors_segment.clone();
        let descriptor_bio =
            BioSegment::new_from_segment(descriptor_segment.into(), BioDirection::FromDevice);
        if self
            .block_device
            .read_blocks(Bid::new(sb.group_descriptors_bid(0) as u64), descriptor_bio)?
            != BioStatus::Complete
        {
            return_errno_with_message!(Errno::EIO, "failed to refresh ext4 group descriptors");
        }
        for group in &self.block_groups {
            group.refresh_after_recovery(&sb)?;
        }
        self.flush_device()?;
        Ok(())
    }

    fn read_journal_block(&self, inode: &Arc<Inode>, index: u32) -> Result<Vec<u8>> {
        let mut block = vec![0; BLOCK_SIZE];
        let mut writer = VmWriter::from(block.as_mut_slice()).to_fallible();
        if inode.read_at(
            index as usize * BLOCK_SIZE,
            &mut writer,
            StatusFlags::O_NOATIME,
        )? != BLOCK_SIZE
        {
            return_errno_with_message!(Errno::EUCLEAN, "truncated ext4 journal block");
        }
        Ok(block)
    }

    fn validate_journal_uuid(&self, journal: JournalSuperBlock) -> Result<()> {
        let expected = self.super_block.read().journal_uuid();
        if expected != [0; 16] && expected != journal.uuid {
            return_errno_with_message!(
                Errno::EUCLEAN,
                "ext4 journal UUID does not match superblock"
            );
        }
        Ok(())
    }

    /// Writes one encoded JBD2 transaction and publishes it as recoverable.
    ///
    /// The journal blocks are durable before the superblock's `start` field is
    /// changed, so a crash can expose either a clean journal or a committed
    /// transaction that recovery can replay. Home-block writes must happen
    /// before [`Self::checkpoint_journal`] is called.
    pub(super) fn begin_journal_transaction(&self) -> Result<JournalTransaction> {
        if self.fs_flags().contains(FsFlags::RDONLY) {
            return_errno_with_message!(Errno::EROFS, "read-only ext4 journal write");
        }
        let (journal_ino, journal_dev) = {
            let super_block = self.super_block.read();
            (super_block.journal_inode(), super_block.journal_device())
        };
        if journal_ino == 0 || journal_dev != 0 {
            return_errno_with_message!(Errno::EOPNOTSUPP, "external ext4 journals are unsupported");
        }
        let inode = self.read_inode(journal_ino)?;
        let journal = JournalSuperBlock::parse(&self.read_journal_block(&inode, 0)?)?;
        self.validate_journal_uuid(journal)?;
        if journal.needs_recovery() {
            return_errno_with_message!(Errno::EBUSY, "ext4 journal has an outstanding transaction");
        }
        JournalTransaction::new(journal.sequence, journal.uuid)
    }

    pub(super) fn write_journal_transaction(&self, transaction: JournalTransaction) -> Result<()> {
        if self.fs_flags().contains(FsFlags::RDONLY) {
            return_errno_with_message!(Errno::EROFS, "read-only ext4 journal write");
        }
        let (journal_inode, journal_dev) = {
            let super_block = self.super_block.read();
            (super_block.journal_inode(), super_block.journal_device())
        };
        if journal_inode == 0 || journal_dev != 0 {
            return_errno_with_message!(Errno::EOPNOTSUPP, "external ext4 journals are unsupported");
        }
        let inode = self.read_inode(journal_inode)?;
        let superblock = self.read_journal_block(&inode, 0)?;
        let journal = JournalSuperBlock::parse(&superblock)?;
        self.validate_journal_uuid(journal)?;
        if journal.needs_recovery() {
            return_errno_with_message!(Errno::EBUSY, "ext4 journal has an outstanding transaction");
        }
        if transaction.sequence() != journal.sequence {
            return_errno_with_message!(Errno::EAGAIN, "stale ext4 journal sequence");
        }
        let encoded = transaction.encode()?;
        let mut ring = JournalRing::new(journal)?;
        let positions = ring.reserve(encoded.len())?;
        for (position, block) in positions.iter().zip(encoded.iter()) {
            let mut reader = VmReader::from(block.as_slice()).to_fallible();
            if inode.write_at(*position as usize * BLOCK_SIZE, &mut reader)? != BLOCK_SIZE {
                return_errno_with_message!(Errno::EIO, "short ext4 journal write");
            }
        }
        inode.sync_all()?;
        self.flush_device()?;
        inject_journal_fault(FAULT_AFTER_DESCRIPTOR);

        let mut published = superblock;
        published[JBD2_SEQUENCE_OFFSET..JBD2_SEQUENCE_OFFSET + 4]
            .copy_from_slice(&journal.sequence.to_be_bytes());
        published[JBD2_START_OFFSET..JBD2_START_OFFSET + 4]
            .copy_from_slice(&positions[0].to_be_bytes());
        let mut reader = VmReader::from(published.as_slice()).to_fallible();
        if inode.write_at(0, &mut reader)? != BLOCK_SIZE {
            return_errno_with_message!(Errno::EIO, "short ext4 journal superblock write");
        }
        inode.sync_all()?;
        self.flush_device()?;
        inject_journal_fault(FAULT_AFTER_COMMIT);
        Ok(())
    }

    /// Writes one filesystem metadata block through JBD2 when an internal
    /// journal is present, falling back to a direct write for ext2 volumes.
    /// The home block is not made visible until the committed journal copy is
    /// durable; it is checkpointed only after the home write and device flush.
    pub(super) fn write_metadata_block(&self, bid: Ext2Bid, payload: &[u8]) -> Result<()> {
        if payload.len() != BLOCK_SIZE {
            return_errno_with_message!(Errno::EINVAL, "invalid filesystem metadata block size");
        }
        if !self
            .super_block
            .read()
            .feature_compat()
            .contains(FeatureCompatSet::HAS_JOURNAL)
        {
            self.sync_new_allocations()?;
            return self.write_metadata_blocks(&[(bid, payload)]);
        }
        self.stage_metadata_block(bid, payload);
        Ok(())
    }

    pub(super) fn stage_metadata_block(&self, bid: Ext2Bid, payload: &[u8]) {
        let mut pending = self.pending_metadata.lock();
        if let Some((_, previous)) = pending.iter_mut().find(|(target, _)| *target == bid) {
            previous.copy_from_slice(payload);
        } else {
            pending.push((bid, payload.to_vec()));
        }
    }

    /// Drops journal payloads for blocks that are being released. A directory
    /// mutation may have staged a page-cache snapshot before truncation frees
    /// the block; retaining that snapshot would let the next owner of the
    /// physical block receive stale contents at the next journal commit.
    fn discard_pending_metadata_range(&self, start: Ext2Bid, count: u32) {
        let end = start.saturating_add(count);
        self.pending_metadata
            .lock()
            .retain(|(bid, _)| *bid < start || *bid >= end);
    }

    pub(super) fn has_journal(&self) -> bool {
        self.super_block
            .read()
            .feature_compat()
            .contains(FeatureCompatSet::HAS_JOURNAL)
    }

    /// Commits all supplied metadata blocks in one JBD2 transaction. No home
    /// block is written before publication, and the journal remains recoverable
    /// if a home write or its durability barrier fails. Callers must supply a
    /// consistent snapshot and prevent independent cache writeback of it.
    pub(super) fn write_metadata_blocks(&self, blocks: &[(Ext2Bid, &[u8])]) -> Result<()> {
        if self.fs_flags().contains(FsFlags::RDONLY) {
            return_errno_with_message!(Errno::EROFS, "read-only filesystem metadata write");
        }
        if blocks.is_empty() {
            return_errno_with_message!(Errno::EINVAL, "empty filesystem metadata transaction");
        }
        let total_blocks = self.super_block.read().total_blocks();
        for (index, &(bid, payload)) in blocks.iter().enumerate() {
            if payload.len() != BLOCK_SIZE || bid >= total_blocks {
                return_errno_with_message!(Errno::EINVAL, "invalid filesystem metadata block");
            }
            if blocks[..index].iter().any(|&(previous, _)| previous == bid) {
                return_errno_with_message!(Errno::EEXIST, "duplicate filesystem metadata block");
            }
        }
        let _guard = self.journal_write_lock.lock();
        let transaction = match self.begin_journal_transaction() {
            Ok(transaction) => Some(transaction),
            Err(err) if err.error() == Errno::EOPNOTSUPP => None,
            Err(err) => return Err(err),
        };
        let Some(mut transaction) = transaction else {
            for &(bid, payload) in blocks {
                self.block_device
                    .write_bytes(Bid::new(bid as u64).to_offset(), payload)
                    .map_err(|_| {
                        Error::with_message(Errno::EIO, "failed to write metadata block")
                    })?;
            }
            return Ok(());
        };
        for &(bid, payload) in blocks {
            transaction.add_block(bid, payload)?;
        }
        let sequence = transaction.sequence();
        self.write_journal_transaction(transaction)?;
        for &(bid, payload) in blocks {
            self.block_device
                .write_bytes(Bid::new(bid as u64).to_offset(), payload)
                .map_err(|_| {
                    Error::with_message(Errno::EIO, "failed to write journaled metadata block")
                })?;
        }
        inject_journal_fault(FAULT_BEFORE_HOME_FLUSH);
        self.flush_device()?;
        inject_journal_fault(FAULT_BEFORE_CHECKPOINT);
        self.checkpoint_journal(sequence)
    }

    /// Checks completion as well as submission of the durability barrier.
    fn flush_device(&self) -> Result<()> {
        if self.block_device.sync()? != BioStatus::Complete {
            return_errno_with_message!(Errno::EIO, "failed to flush ext2 block device");
        }
        Ok(())
    }

    /// Marks a previously published transaction checkpointed after all home
    /// blocks have reached stable storage.
    pub(super) fn checkpoint_journal(&self, sequence: u32) -> Result<()> {
        let journal_ino = self.super_block.read().journal_inode();
        if journal_ino == 0 {
            return_errno_with_message!(Errno::EOPNOTSUPP, "filesystem has no internal journal");
        }
        let inode = self.read_inode(journal_ino)?;
        let mut block = self.read_journal_block(&inode, 0)?;
        let journal = JournalSuperBlock::parse(&block)?;
        if !journal.needs_recovery() || journal.sequence != sequence {
            return_errno_with_message!(Errno::EAGAIN, "journal checkpoint sequence mismatch");
        }
        block[JBD2_SEQUENCE_OFFSET..JBD2_SEQUENCE_OFFSET + 4]
            .copy_from_slice(&sequence.wrapping_add(1).to_be_bytes());
        block[JBD2_START_OFFSET..JBD2_START_OFFSET + 4].fill(0);
        let mut reader = VmReader::from(block.as_slice()).to_fallible();
        if inode.write_at(0, &mut reader)? != BLOCK_SIZE {
            return_errno_with_message!(Errno::EIO, "short ext4 journal checkpoint write");
        }
        inode.sync_all()?;
        self.flush_device()?;
        Ok(())
    }

    fn sync_recovery_superblock(&self) -> Result<()> {
        let mut sb_guard = self.super_block.write();
        if !sb_guard.is_dirty() {
            return Ok(());
        }
        sb_guard.set_wtime(utils::now());
        let raw_sb = RawSuperBlock::from(&**sb_guard);
        let nr_block_groups = sb_guard.nr_block_groups() as usize;
        let primary_offset = SUPER_BLOCK_OFFSET;
        if self
            .block_device
            .write_bytes(primary_offset, raw_sb.as_bytes())
            .is_err()
        {
            return_errno_with_message!(Errno::EIO, "failed to write ext4 recovery superblock");
        }
        for group_idx in 1..nr_block_groups {
            if !sb_guard.is_backup_group(group_idx) {
                continue;
            }
            let offset = Bid::new(sb_guard.bid(group_idx) as u64).to_offset();
            if self
                .block_device
                .write_bytes(offset, raw_sb.as_bytes())
                .is_err()
            {
                return_errno_with_message!(
                    Errno::EIO,
                    "failed to write ext4 recovery backup superblock"
                );
            }
        }
        sb_guard.clear_dirty();
        Ok(())
    }

    /// Returns the block device.
    pub(super) fn block_device(&self) -> &dyn BlockDevice {
        self.block_device.as_ref()
    }

    /// Returns the maximum regular file size supported by this ext2 instance.
    pub(super) fn max_file_size(&self) -> usize {
        self.super_block.read().max_file_size()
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
        if old_flags.contains(FsFlags::RDONLY) && !flags.contains(FsFlags::RDONLY) {
            let state = self.super_block.read().state();
            if !state.contains(FsState::VALID) || state.contains(FsState::ERROR) {
                return_errno_with_message!(
                    Errno::EUCLEAN,
                    "ext2 requires repair before writable remount"
                );
            }
        }
        if !old_flags.contains(FsFlags::RDONLY) && flags.contains(FsFlags::RDONLY) {
            self.sync_all()?;
            if self.block_device.sync()? != BioStatus::Complete {
                return_errno_with_message!(Errno::EIO, "failed to flush block device");
            }
        }
        self.flags.store(flags, Ordering::Relaxed);
        Ok(())
    }

    /// Reads every group's block and inode bitmaps.
    ///
    /// Mount defers bitmap loading (`BlockGroup::ensure_bitmaps_loaded` loads
    /// them on first use), so test fixtures call this to preserve mount-time
    /// validation of deliberately malformed images.
    #[cfg(ktest)]
    pub(super) fn warm_all_group_bitmaps(&self) -> Result<()> {
        for group in &self.block_groups {
            group.ensure_bitmaps_loaded()?;
        }
        Ok(())
    }

    /// Returns a reference to the block group at `group_idx`.
    pub(super) fn block_group(&self, group_idx: usize) -> &BlockGroup {
        &self.block_groups[group_idx]
    }

    /// Returns a read guard of the superblock.
    pub(super) fn super_block(&self) -> RwMutexReadGuard<'_, Dirty<SuperBlock>> {
        self.super_block.read()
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
    pub(super) fn read_inode(&self, ino: Ext2Ino) -> Result<Arc<Inode>> {
        if ino == 0 {
            return_errno_with_message!(Errno::ENOENT, "inode 0 is not valid in ext2");
        }
        if ino > self.super_block.read().total_inodes() {
            return_errno_with_message!(Errno::EIO, "inode number outside filesystem");
        }
        let group = self
            .find_group(ino)
            .ok_or_else(|| Error::with_message(Errno::EIO, "block group index out of range"))?;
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
    pub(super) fn remove_inode(&self, ino: Ext2Ino) -> Option<Arc<Inode>> {
        if ino == 0 {
            return None;
        }
        self.find_group(ino)
            .and_then(|group| group.remove_inode(ino))
    }

    /// Writes an inode descriptor to the group's `PageCache`.
    pub(super) fn write_back_inode_desc(&self, ino: Ext2Ino, raw_inode: &RawInode) -> Result<()> {
        {
            let sb = self.super_block.read();
            // Apply ext2 inode-number validity rules before indexing groups.
            let journal_ino = sb.journal_inode();
            if (ino != ROOT_INO && ino != journal_ino && ino < sb.first_ino())
                || ino > sb.total_inodes()
            {
                return_errno_with_message!(Errno::EINVAL, "inode number out of valid range");
            }
        }

        let group = self
            .find_group(ino)
            .ok_or_else(|| Error::with_message(Errno::EIO, "block group index out of range"))?;

        let journal_ino = self.super_block.read().journal_inode();
        let has_journal = self.has_journal();

        // Serialize page-cache read/modify/stage snapshots without taking the
        // journal publication lock, which is also used by checkpointing.
        if has_journal && ino != journal_ino {
            let _inode_table_guard = self.inode_table_write_lock.lock();
            let (block_bid, block) = {
                group.write_back_inode_desc(ino, raw_inode)?;
                let inode_idx =
                    ((ino - 1) % self.super_block.read().nr_inodes_per_group()) as usize;
                let inode_offset = inode_idx.checked_mul(group.inode_size()).ok_or_else(|| {
                    Error::with_message(Errno::EIO, "inode table offset overflow")
                })?;
                let block_offset = inode_offset / BLOCK_SIZE;
                let in_block_offset = inode_offset % BLOCK_SIZE;
                if in_block_offset + size_of::<RawInode>() > BLOCK_SIZE {
                    return_errno_with_message!(
                        Errno::EUCLEAN,
                        "inode crosses filesystem block boundary"
                    );
                }
                let block_bid = group
                    .inode_table_bid()
                    .checked_add(block_offset as u32)
                    .ok_or_else(|| Error::with_message(Errno::EIO, "inode table block overflow"))?;
                let mut block = vec![0u8; BLOCK_SIZE];
                group.read_inode_table_block(block_offset, &mut block)?;
                block[in_block_offset..in_block_offset + size_of::<RawInode>()]
                    .copy_from_slice(raw_inode.as_bytes());
                (block_bid, block)
            };
            self.stage_metadata_block(block_bid, &block);
            return Ok(());
        }

        group.write_back_inode_desc(ino, raw_inode)?;

        // The journal inode is the backing store for journal transactions. Its
        // descriptor must be written directly; trying to journal this write
        // would recursively start a transaction through the same inode.
        if ino == self.super_block.read().journal_inode() {
            return Ok(());
        }

        if !has_journal {
            return Ok(());
        }
        Ok(())
    }

    /// Allocates up to `count` contiguous blocks.
    pub(super) fn alloc_blocks(&self, count: u32, goal: Ext2Bid) -> Result<Range<Ext2Bid>> {
        if count == 0 {
            return_errno_with_message!(Errno::EINVAL, "zero block allocation requested");
        }

        let _metadata_sync_guard = self.metadata_sync_lock.lock();
        let mut sb = self.super_block.write();
        let nr_block_groups = sb.nr_block_groups() as usize;
        let sb_free_blocks = sb.free_blocks_count();
        let first_data_block = sb.first_data_block();
        let nr_blocks_per_group = sb.nr_blocks_per_group();
        if sb.free_blocks_count() == 0 {
            return_errno_with_message!(Errno::ENOSPC, "no free blocks on device");
        }

        if !Self::can_alloc(
            sb_free_blocks,
            sb.reserved_blocks_count(),
            sb.default_reserved_uid(),
            sb.default_reserved_gid(),
        ) {
            return_errno_with_message!(
                Errno::ENOSPC,
                "no free blocks available for unprivileged user"
            );
        }

        let goal_group = if goal > first_data_block {
            ((goal - first_data_block) / nr_blocks_per_group) as usize
        } else {
            0
        }
        .min(nr_block_groups - 1);

        for group_search_offset in 0..nr_block_groups {
            let group_idx = (goal_group + group_search_offset) % nr_block_groups;
            let group = &self.block_groups[group_idx];

            let range = group.alloc_blocks(count, sb_free_blocks)?;
            if !range.is_empty() {
                let allocated_count = range.end - range.start;
                sb.dec_free_blocks(allocated_count)?;
                return Ok(range);
            }
        }

        return_errno_with_message!(Errno::ENOSPC, "no free blocks available in any group");
    }

    /// Frees a range of blocks starting at `start`.
    pub(super) fn free_blocks(&self, start: Ext2Bid, count: u32) -> Result<()> {
        if count == 0 {
            return Ok(());
        }

        let _metadata_sync_guard = self.metadata_sync_lock.lock();
        let mut sb = self.super_block.write();
        if !sb.is_data_block_valid(start, count) {
            return_errno_with_message!(Errno::EIO, "freeing invalid data block range");
        }
        let end = start
            .checked_add(count)
            .ok_or_else(|| Error::with_message(Errno::EIO, "free block range overflow"))?;
        if sb
            .free_blocks_count()
            .checked_add(count)
            .is_none_or(|new_count| new_count > sb.total_blocks())
        {
            return_errno_with_message!(Errno::EIO, "free block count overflow in filesystem");
        }
        let nr_blocks_per_group = sb.nr_blocks_per_group();
        let first_data_block = sb.first_data_block();

        // Allocated runs normally stay within one group. For a caller-supplied
        // cross-group range, reject any bad segment before freeing the first.
        let first_group_idx = (start - first_data_block) / nr_blocks_per_group;
        let last_group_idx = (end - 1 - first_data_block) / nr_blocks_per_group;
        if first_group_idx != last_group_idx {
            let mut current_block = start;
            let mut remaining_blocks = count;
            while remaining_blocks > 0 {
                let group_idx = ((current_block - first_data_block) / nr_blocks_per_group) as usize;
                let group = &self.block_groups[group_idx];
                let group_start_bit = current_block - group.first_block();
                let blocks_in_group = remaining_blocks.min(group.last_block() - current_block + 1);
                group.validate_free_blocks(group_start_bit..(group_start_bit + blocks_in_group))?;
                current_block += blocks_in_group;
                remaining_blocks -= blocks_in_group;
            }
        } else {
            let group = &self.block_groups[first_group_idx as usize];
            let group_start_bit = start - group.first_block();
            group.validate_free_blocks(group_start_bit..(group_start_bit + count))?;
        }

        // Invalidate staged snapshots only after the entire range has been
        // validated. Otherwise a failed free request could discard a payload
        // for a block that remains allocated.
        self.discard_pending_metadata_range(start, count);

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
                sb.inc_free_blocks(freed_count)?;
            }
            current_block += blocks_in_group;
            remaining_blocks -= blocks_in_group;
        }

        Ok(())
    }

    /// Allocates and initializes a new inode.
    pub(super) fn create_inode(
        &self,
        parent_ino: Ext2Ino,
        inode_type: InodeType,
        perm: FilePerm,
        inherited_gid: Option<u32>,
    ) -> Result<Arc<Inode>> {
        if inode_type == InodeType::Unknown {
            return_errno_with_message!(Errno::EINVAL, "cannot create inode with unknown type");
        }

        let ino = self.alloc_ino(parent_ino, inode_type)?;
        let link_count = if inode_type.is_directory() { 2 } else { 1 };
        let (uid, caller_gid) = Thread::current()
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
        let gid = inherited_gid.unwrap_or(caller_gid);
        let now = utils::now();
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let inode_desc = InodeDesc::new(inode_type, perm, uid, gid, link_count, generation, now);
        let raw_inode = RawInode::from(&inode_desc);

        let block_group = self
            .find_group(ino)
            .ok_or_else(|| Error::with_message(Errno::EIO, "block group index out of range"))?;

        // A newly allocated inode must not be published through its own journal
        // transaction before the parent directory entry is durable.  Stage it
        // in the inode-table cache instead; the filesystem sync path flushes
        // the inode, directory, and allocation metadata as one writeback unit.
        if let Err(err) = self.stage_inode_desc(ino, &raw_inode) {
            let _ = self.free_inode(ino, inode_type);
            return Err(err);
        }

        let block_group_idx = block_group.group_idx();
        Ok(Inode::new(
            ino,
            inode_desc.type_(),
            Dirty::new(inode_desc),
            block_group_idx,
            self.self_ref.clone(),
        ))
    }

    pub(super) fn stage_inode_desc(&self, ino: Ext2Ino, raw_inode: &RawInode) -> Result<()> {
        self.write_back_inode_desc(ino, raw_inode)
    }

    /// Reclaims up to `max_pages` clean, unmapped regular-file data pages across block groups.
    pub(super) fn reclaim_clean_pages(&self, max_pages: usize) -> usize {
        let nr_groups = self.block_groups.len();
        if nr_groups == 0 || max_pages == 0 {
            return 0;
        }
        let start = self.reclaim_group_cursor.load(Ordering::Relaxed) % nr_groups;
        let mut remaining = max_pages;
        let mut total_reclaimed = 0usize;
        let mut next_cursor = start;
        for step in 0..nr_groups {
            if remaining == 0 {
                break;
            }
            let group_idx = (start + step) % nr_groups;
            next_cursor = (group_idx + 1) % nr_groups;
            let reclaimed = self.block_groups[group_idx].reclaim_clean_pages(remaining);
            total_reclaimed = total_reclaimed.saturating_add(reclaimed);
            remaining = remaining.saturating_sub(reclaimed);
        }
        self.reclaim_group_cursor
            .store(next_cursor, Ordering::Relaxed);
        total_reclaimed
    }

    /// Frees an inode by number.
    pub(super) fn free_inode(&self, ino: Ext2Ino, inode_type: InodeType) -> Result<()> {
        let _metadata_sync_guard = self.metadata_sync_lock.lock();
        let mut sb = self.super_block.write();
        let total_inodes = sb.total_inodes();
        let first_ino = sb.first_ino();
        if ino < first_ino || ino > total_inodes {
            return_errno_with_message!(Errno::EIO, "inode number out of valid range for free");
        }
        if sb.free_inodes_count() >= total_inodes {
            return_errno_with_message!(Errno::EIO, "free inode count overflow in filesystem");
        }

        let group = self
            .find_group(ino)
            .ok_or_else(|| Error::with_message(Errno::EIO, "block group index out of range"))?;

        group.free_inode(ino, inode_type)?;
        sb.inc_free_inodes()?;

        Ok(())
    }

    /// Submits an asynchronous block read starting at `bid`.
    pub(super) fn read_blocks_async(
        &self,
        bid: Ext2Bid,
        bio_segment: BioSegment,
        complete_fn: Option<BioCompleteFn>,
        io_batch: &mut IoBatch,
    ) -> Result<()> {
        self.block_device.read_blocks_async(
            Bid::new(bid as u64),
            bio_segment,
            complete_fn,
            io_batch,
        )?;
        Ok(())
    }

    /// Reads blocks synchronously starting at `bid`.
    pub(super) fn read_blocks(&self, bid: Ext2Bid, bio_segment: BioSegment) -> Result<()> {
        let bio_status = self
            .block_device
            .read_blocks(Bid::new(bid as u64), bio_segment)?;
        match bio_status {
            BioStatus::Complete => Ok(()),
            _ => {
                return_errno_with_message!(Errno::EIO, "failed to read blocks from block device")
            }
        }
    }

    /// Returns the maximum number of segments a single BIO may carry on the
    /// underlying block device.
    pub(super) fn max_bio_segments(&self) -> usize {
        self.block_device.metadata().max_nr_segments_per_bio
    }

    /// Submits an asynchronous block write starting at `bid`.
    pub(super) fn write_blocks_async(
        &self,
        bid: Ext2Bid,
        bio_segment: BioSegment,
        complete_fn: Option<BioCompleteFn>,
        io_batch: &mut IoBatch,
    ) -> Result<()> {
        self.block_device.write_blocks_async(
            Bid::new(bid as u64),
            bio_segment,
            complete_fn,
            io_batch,
        )?;
        Ok(())
    }

    /// Submits one asynchronous multi-segment write for a physically contiguous run.
    pub(super) fn write_blocks_multi_async(
        &self,
        bid: Ext2Bid,
        segments: Vec<BioSegment>,
        complete_fn: Option<BioCompleteFn>,
        io_batch: &mut IoBatch,
    ) -> Result<()> {
        self.block_device.write_blocks_multi_async(
            Bid::new(bid as u64),
            segments,
            complete_fn,
            io_batch,
        )?;
        Ok(())
    }

    /// Writes blocks synchronously starting at `bid`.
    pub(super) fn write_blocks(&self, bid: Ext2Bid, bio_segment: BioSegment) -> Result<()> {
        let bio_status = self
            .block_device
            .write_blocks(Bid::new(bid as u64), bio_segment)?;
        match bio_status {
            BioStatus::Complete => Ok(()),
            _ => {
                return_errno_with_message!(Errno::EIO, "failed to write blocks to block device")
            }
        }
    }

    /// Syncs cached inodes and block-group-local metadata in all groups.
    pub(super) fn sync_all(&self) -> Result<()> {
        self.sync_all_if_dirty().map(|_| ())
    }

    /// Syncs cached inodes and block-group-local metadata, returning `Ok(true)`
    /// when any dirty data or metadata was written back.
    pub(super) fn sync_all_if_dirty(&self) -> Result<bool> {
        if self.has_journal() {
            let mut synced_any = false;
            for group in &self.block_groups {
                synced_any |= group.sync_inodes_without_table()?;
            }
            let wrote_meta = self.sync_allocation_metadata()?;
            return Ok(synced_any || wrote_meta);
        }

        let _ordered_sync_guard = self.ordered_sync_lock.lock();
        {
            let _reclaim_guard = self.reclaim_capture_lock.lock();
            if self.ordered_reclaim_failed.load(Ordering::Relaxed) {
                return_errno_with_message!(Errno::EIO, "ext2 orphan reclaim failed");
            }
            let _metadata_sync_guard = self.metadata_sync_lock.lock();
            for group in &self.block_groups {
                group.capture_frees();
            }
        }
        // Inode writeback takes inode locks before the allocator lock. Sweep
        // outside the allocator lock and retain frees that raced with it.
        let mut synced_any = false;
        for group in &self.block_groups {
            synced_any |= group.sync_inodes_without_table()?;
        }

        let _metadata_sync_guard = self.metadata_sync_lock.lock();
        let wrote_allocations = self.publish_new_allocations()?;
        let mut wrote_inode_table = false;
        for group in &self.block_groups {
            wrote_inode_table |= group.sync_inode_table()?;
        }
        let wrote_first_phase = synced_any || wrote_allocations || wrote_inode_table;
        if wrote_first_phase {
            self.flush_device()?;
        }
        let mut group_desc_dirty = false;
        for group in &self.block_groups {
            group_desc_dirty |= group.publish_captured_frees(&self.group_descriptors_segment)?;
        }
        let wrote_metadata = self.sync_metadata(group_desc_dirty, false)?;
        if wrote_metadata {
            self.flush_device()?;
        }
        for group in &self.block_groups {
            group.frees_are_durable();
        }
        Ok(wrote_first_phase || wrote_metadata)
    }

    /// Persist allocation before a directory or indirect block may publish a
    /// new inode or block reference.
    pub(super) fn sync_new_allocations(&self) -> Result<()> {
        if self.has_journal() {
            return Ok(());
        }
        let _metadata_sync_guard = self.metadata_sync_lock.lock();
        self.publish_new_allocations().map(|_| ())
    }

    fn publish_new_allocations(&self) -> Result<bool> {
        let mut wrote_allocations = false;
        for group in &self.block_groups {
            wrote_allocations |= group.publish_new_allocations(&self.group_descriptors_segment)?;
        }
        if wrote_allocations {
            self.sync_metadata(true, true)?;
            self.flush_device()?;
            for group in &self.block_groups {
                group.allocations_are_durable();
            }
        }
        Ok(wrote_allocations)
    }

    pub(super) fn sync_ordered_inode_table(&self, group: &BlockGroup) -> Result<()> {
        let _metadata_sync_guard = self.metadata_sync_lock.lock();
        let wrote_allocations = self.publish_new_allocations()?;
        let wrote_table = group.sync_inode_table()?;
        if wrote_allocations || wrote_table {
            self.flush_device()?;
        }
        Ok(())
    }

    pub(super) fn reclaim_deferred_space(&self) -> Result<bool> {
        if self.has_journal() || !self.block_groups.iter().any(BlockGroup::has_deferred_frees) {
            return Ok(false);
        }
        self.sync_all()?;
        Ok(true)
    }

    pub(super) fn mark_ordered_reclaim_failed(&self) {
        self.ordered_reclaim_failed.store(true, Ordering::Relaxed);
    }

    /// Persists allocation bitmaps, group descriptors, and the superblock
    /// before an inode-level fsync reports that its block flush completed.
    pub(super) fn sync_allocation_metadata(&self) -> Result<bool> {
        debug_assert!(self.has_journal());
        let _metadata_sync_guard = self.metadata_sync_lock.lock();
        let mut bitmap_payloads = Vec::new();
        let mut group_desc_dirty = false;
        for group in &self.block_groups {
            bitmap_payloads.extend(group.allocation_bitmap_snapshots());
            group_desc_dirty |= group.stage_descriptor(&self.group_descriptors_segment)?;
        }
        // Stage the superblock and descriptors in the same journal transaction.
        let staged_meta = self.sync_metadata(group_desc_dirty, false)?;
        let pending = core::mem::take(&mut *self.pending_metadata.lock());
        let pending_for_restore = pending.clone();
        let wrote_journal = !pending.is_empty() || !bitmap_payloads.is_empty();
        if wrote_journal {
            let mut metadata_payloads = pending;
            metadata_payloads.extend(bitmap_payloads);
            let blocks: Vec<(Ext2Bid, &[u8])> = metadata_payloads
                .iter()
                .map(|(bid, payload)| (*bid, payload.as_slice()))
                .collect();
            if let Err(err) = self.write_metadata_blocks(&blocks) {
                self.pending_metadata.lock().extend(pending_for_restore);
                return Err(err);
            }
            for group in &self.block_groups {
                group.clear_allocation_bitmap_dirty();
            }
        }
        Ok(staged_meta || wrote_journal)
    }

    /// Allocates a new inode number.
    fn alloc_ino(&self, parent_ino: Ext2Ino, inode_type: InodeType) -> Result<Ext2Ino> {
        let _metadata_sync_guard = self.metadata_sync_lock.lock();
        let mut sb = self.super_block.write();
        let nr_block_groups = sb.nr_block_groups() as usize;
        let nr_inodes_per_group = sb.nr_inodes_per_group();
        let total_inodes = sb.total_inodes();
        if parent_ino < ROOT_INO || parent_ino > total_inodes {
            return_errno_with_message!(Errno::EIO, "parent inode number out of range");
        }
        if sb.free_inodes_count() == 0 {
            return_errno_with_message!(Errno::ENOSPC, "no free inodes on device");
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
                group.free_inode(ino, inode_type)?;
                return_errno_with_message!(Errno::EIO, "allocated inode number out of valid range");
            }
            sb.dec_free_inodes()?;

            return Ok(ino);
        }

        return_errno_with_message!(Errno::ENOSPC, "no free inodes available in any group");
    }

    /// Finds the block group that owns an inode number.
    fn find_group(&self, ino: Ext2Ino) -> Option<&BlockGroup> {
        debug_assert!(ino > 0);
        let group_idx = ((ino - 1) / self.nr_inodes_per_group) as usize;
        self.block_groups.get(group_idx)
    }

    /// Checks whether the current caller may allocate blocks.
    ///
    /// Non-privileged users are denied when free blocks fall below the reserved
    /// threshold, unless they have `CAP_SYS_RESOURCE` or match `s_resuid`/`s_resgid`.
    fn can_alloc(
        free_blocks: u32,
        reserved_blocks: u32,
        reserved_uid: u32,
        reserved_gid: u32,
    ) -> bool {
        if free_blocks > reserved_blocks {
            return true;
        }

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

    /// Flushes the superblock and all dirty group descriptors to the device.
    fn sync_metadata(&self, group_desc_dirty: bool, hold_captured: bool) -> Result<bool> {
        let mut sb_guard = self.super_block.write();

        if !sb_guard.is_dirty() && !group_desc_dirty {
            return Ok(false);
        }

        let nr_block_groups = sb_guard.nr_block_groups() as usize;

        let mut total_free_blocks: u32 = 0;
        let mut total_free_inodes: u32 = 0;
        let has_journal = sb_guard
            .feature_compat()
            .contains(FeatureCompatSet::HAS_JOURNAL);
        for group in &self.block_groups {
            let (blocks, inodes) = if has_journal {
                (group.free_blocks_count(), group.free_inodes_count())
            } else {
                group.ordered_free_counts(hold_captured)
            };
            total_free_blocks += blocks as u32;
            total_free_inodes += inodes as u32;
        }
        if has_journal {
            sb_guard.set_free_blocks_count(total_free_blocks);
            sb_guard.set_free_inodes_count(total_free_inodes);
        }
        sb_guard.set_wtime(utils::now());

        let mut writes = Vec::new();
        let mut raw_sb = RawSuperBlock::from(&**sb_guard);
        raw_sb.free_blocks_count = total_free_blocks;
        raw_sb.free_inodes_count = total_free_inodes;
        writes.push((
            raw_sb,
            SUPER_BLOCK_OFFSET,
            sb_guard.group_descriptors_bid(0),
        ));
        for group_idx in 1..nr_block_groups {
            if !sb_guard.is_backup_group(group_idx) {
                continue;
            }
            let mut backup_sb = raw_sb;
            backup_sb.block_group_idx = group_idx as u16;
            writes.push((
                backup_sb,
                Bid::new(sb_guard.bid(group_idx) as u64).to_offset(),
                sb_guard.group_descriptors_bid(group_idx),
            ));
        }

        drop(sb_guard);
        for (raw_sb, sb_offset, group_desc_bid) in writes {
            self.write_sb_and_group_descs(&raw_sb, sb_offset, group_desc_bid)?;
        }
        self.super_block.write().clear_dirty();
        Ok(true)
    }

    /// Persists one copy of the superblock and group descriptor table into the given block group.
    fn write_sb_and_group_descs(
        &self,
        raw_sb: &RawSuperBlock,
        sb_offset: usize,
        group_desc_bid: Ext2Bid,
    ) -> Result<()> {
        if raw_sb.feature_compat & FeatureCompatSet::HAS_JOURNAL.bits() != 0 {
            let group_desc_bytes = self.group_descriptors_segment.size();
            let mut blocks = Vec::with_capacity(group_desc_bytes.div_ceil(BLOCK_SIZE) + 1);
            for index in 0..group_desc_bytes.div_ceil(BLOCK_SIZE) {
                let mut payload = vec![0; BLOCK_SIZE];
                let offset = index * BLOCK_SIZE;
                let len = (group_desc_bytes - offset).min(BLOCK_SIZE);
                self.group_descriptors_segment
                    .read_bytes(offset, &mut payload[..len])?;
                blocks.push((group_desc_bid + index as u32, payload));
            }

            // The superblock lives at byte 1024 inside its containing block.
            // Preserve unrelated bytes while journaling the complete home block.
            let superblock_bid = (sb_offset / BLOCK_SIZE) as u32;
            let superblock_base = superblock_bid as usize * BLOCK_SIZE;
            let mut superblock_payload = vec![0; BLOCK_SIZE];
            self.block_device
                .read_bytes(superblock_base, &mut superblock_payload)
                .map_err(|_| Error::with_message(Errno::EIO, "failed to read superblock block"))?;
            let superblock_offset = sb_offset - superblock_base;
            let raw_superblock = raw_sb.as_bytes();
            if superblock_offset + raw_superblock.len() > BLOCK_SIZE {
                return_errno_with_message!(Errno::EUCLEAN, "superblock crosses block boundary");
            }
            superblock_payload[superblock_offset..superblock_offset + raw_superblock.len()]
                .copy_from_slice(raw_superblock);
            blocks.push((superblock_bid, superblock_payload));

            for (bid, payload) in blocks {
                self.stage_metadata_block(bid, &payload);
            }
            return Ok(());
        }

        let group_desc_segment = self.group_descriptors_segment.clone();
        let bio_segment = BioSegment::new_from_segment(group_desc_segment, BioDirection::ToDevice);
        self.write_blocks(group_desc_bid, bio_segment)
            .map_err(|_| {
                Error::with_message(Errno::EIO, "failed to write group descriptor table")
            })?;
        if self
            .block_device
            .write_bytes(sb_offset, raw_sb.as_bytes())
            .is_err()
        {
            return_errno_with_message!(Errno::EIO, "failed to write superblock");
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
            fs_impls::ext2::test_utils::{
                BlockBitmapInit, Ext2FixtureBuilder, Ext2MemoryDisk, InodeBitmapInit,
                RawInodeBuilder, assert_errno, create_file, default_fixture, make_valid_group_desc,
                make_valid_raw_super_block, make_valid_super_block,
            },
            vfs::file_system::FileSystem as FileSystemTrait,
        },
        time::clocks,
    };

    #[ktest]
    fn journal_revoke_applies_across_transactions() {
        let revokes = vec![(77, 12)];
        assert!(journal_revoke_supersedes(77, 11, &revokes));
        assert!(journal_revoke_supersedes(77, 12, &revokes));
        assert!(!journal_revoke_supersedes(77, 13, &revokes));
        assert!(!journal_revoke_supersedes(78, 11, &revokes));
    }

    #[ktest]
    fn journal_revoke_sequence_wrap_is_ordered() {
        let revokes = vec![(77, 1)];
        assert!(journal_revoke_supersedes(77, u32::MAX, &revokes));
        assert!(!journal_revoke_supersedes(77, 2, &revokes));
    }

    #[ktest]
    fn journal_barrier_propagates_completion_failure() {
        let fixture = Ext2FixtureBuilder::new(1, 128).build().unwrap();
        fixture.ext2.flush_device().unwrap();
        fixture.disk.set_fail_flush(true);
        assert_errno!(fixture.ext2.flush_device(), Errno::EIO);
        fixture.disk.set_fail_flush(false);
        fixture.ext2.flush_device().unwrap();
    }

    #[ktest]
    fn ext4_entry_point_reports_ext4_name() {
        let fixture = Ext2FixtureBuilder::new(1, 128).build().unwrap();
        let ext4 = Ext2::open(fixture.disk.clone(), FsFlags::empty(), None, true).unwrap();
        assert_eq!(fixture.ext2.name(), "ext2");
        assert_eq!(ext4.name(), "ext4");
    }

    #[ktest]
    fn total_metadata_blocks_counts_reserved_gdt_blocks() {
        let base = SuperBlock::try_from(make_valid_raw_super_block(1))
            .unwrap()
            .total_metadata_blocks();
        let mut raw = make_valid_raw_super_block(1);
        raw.reserved_gdt_blocks = 5;
        let with_reserved = SuperBlock::try_from(raw).unwrap().total_metadata_blocks();
        assert_eq!(with_reserved, base + 5);
    }

    #[ktest]
    fn metadata_batch_validates_all_targets_before_writing() {
        let fixture = Ext2FixtureBuilder::new(1, 128).build().unwrap();
        let payload = [0x5a; BLOCK_SIZE];
        let bid = fixture.sb.total_blocks() - 1;
        let offset = Bid::new(bid as u64).to_offset();
        let mut original = [0; BLOCK_SIZE];
        fixture
            .disk
            .segment()
            .read_bytes(offset, &mut original)
            .unwrap();
        assert_errno!(
            fixture
                .ext2
                .write_metadata_blocks(&[(bid, &payload), (bid, &payload)]),
            Errno::EEXIST
        );
        assert_errno!(
            fixture
                .ext2
                .write_metadata_blocks(&[(bid, &payload), (bid - 1, &payload[..1])]),
            Errno::EINVAL
        );
        assert_errno!(
            fixture
                .ext2
                .write_metadata_blocks(&[(bid, &payload), (fixture.sb.total_blocks(), &payload)]),
            Errno::EINVAL
        );
        let mut actual = [0; BLOCK_SIZE];
        fixture
            .disk
            .segment()
            .read_bytes(offset, &mut actual)
            .unwrap();
        assert_eq!(actual, original);
        fixture
            .ext2
            .write_metadata_blocks(&[(bid, &payload), (bid - 1, &payload)])
            .unwrap();
        fixture
            .disk
            .segment()
            .read_bytes(offset, &mut actual)
            .unwrap();
        assert_eq!(actual, payload);
    }

    #[ktest]
    fn unclean_ext2_allows_readonly_but_rejects_writable_mount() {
        clocks::init_for_ktest();
        let fixture = Ext2FixtureBuilder::new(1, 128).build().unwrap();
        let disk = fixture.disk.clone();
        let mut raw = disk
            .segment()
            .read_val::<RawSuperBlock>(SUPER_BLOCK_OFFSET)
            .unwrap();

        for state in [
            FsState::empty(),
            FsState::ERROR,
            FsState::VALID | FsState::ERROR,
        ] {
            raw.state = state.bits();
            disk.write_super_block(&raw);
            assert_errno!(
                Ext2::open(
                    disk.clone() as Arc<dyn BlockDevice>,
                    FsFlags::empty(),
                    None,
                    false,
                ),
                Errno::EUCLEAN
            );
            let readonly = Ext2::open(
                disk.clone() as Arc<dyn BlockDevice>,
                FsFlags::RDONLY,
                None,
                false,
            )
            .unwrap();
            assert_errno!(readonly.set_fs_flags(FsFlags::empty()), Errno::EUCLEAN);
            disk.set_fail_flush(true);
            FileSystemTrait::sync(readonly.as_ref()).unwrap();
            let root = readonly.root_inode().unwrap();
            crate::fs::vfs::inode::Inode::sync_all(root.as_ref()).unwrap();
            crate::fs::vfs::inode::Inode::sync_data(root.as_ref()).unwrap();
            disk.set_fail_flush(false);
        }

        raw.state = FsState::VALID.bits();
        disk.write_super_block(&raw);
        let readwrite = Ext2::open(
            disk.clone() as Arc<dyn BlockDevice>,
            FsFlags::empty(),
            None,
            false,
        )
        .unwrap();
        disk.set_fail_flush(true);
        assert_errno!(readwrite.set_fs_flags(FsFlags::RDONLY), Errno::EIO);
        assert!(!readwrite.fs_flags().contains(FsFlags::RDONLY));
        disk.set_fail_flush(false);
        readwrite.set_fs_flags(FsFlags::RDONLY).unwrap();
        readwrite.set_fs_flags(FsFlags::empty()).unwrap();
    }

    fn expected_overhead_blocks(sb: &SuperBlock) -> u32 {
        let nr_block_groups = sb.nr_block_groups() as usize;
        let gdb_count = ((nr_block_groups * sb.group_desc_size()).div_ceil(BLOCK_SIZE)) as u32;
        let mut overhead = sb.first_data_block();

        for group_idx in 0..nr_block_groups {
            if group_idx == 0 || sb.is_backup_group(group_idx) {
                overhead += 1 + gdb_count;
            }
        }

        overhead + sb.nr_block_groups() * (2 + sb.nr_inode_table_blocks_per_group())
    }

    fn make_raw_inode(mode: u16, link_count: u16, dtime: u32) -> RawInode {
        RawInodeBuilder::new(mode)
            .link_count(link_count)
            .dtime(dtime)
            .build()
    }

    #[ktest]
    fn stat_bsddf_subtracts_overhead() {
        let f = Ext2FixtureBuilder::new(3, 512).build().unwrap();

        let stat = FileSystemTrait::sb(f.ext2.as_ref());
        let expected_overhead = expected_overhead_blocks(&f.sb);

        assert_eq!(
            stat.blocks,
            (f.sb.total_blocks() - expected_overhead) as usize
        );
        assert!(stat.blocks < f.sb.total_blocks() as usize);
    }

    #[ktest]
    fn stat_minixdf_reports_total() {
        let f = Ext2FixtureBuilder::new(3, 512).build().unwrap();
        let ext2 = Ext2::open(
            f.disk.clone() as Arc<dyn BlockDevice>,
            FsFlags::empty(),
            Some("minixdf"),
            false,
        )
        .unwrap();

        let stat = FileSystemTrait::sb(ext2.as_ref());
        assert_eq!(stat.blocks, f.sb.total_blocks() as usize);
    }

    #[ktest]
    fn sync_metadata_writes_primary_and_backup() {
        clocks::init_for_ktest();
        let fixture = Ext2FixtureBuilder::new(3, 512)
            .with_free_blocks(0, 10)
            .with_free_inodes(16, 16)
            .build()
            .unwrap();
        let ext2 = &fixture.ext2;
        let disk = &fixture.disk;
        let sb = &fixture.sb;

        let _allocated_ino = ext2.alloc_ino(ROOT_INO, InodeType::File).unwrap();
        let expected_free_inodes = ext2.super_block().free_inodes_count();
        assert!(ext2.block_group(0).is_desc_dirty());

        ext2.sync_all().unwrap();

        assert!(!ext2.super_block().is_dirty());
        assert!(!ext2.block_group(0).is_desc_dirty());

        let nr_block_groups = sb.nr_block_groups() as usize;
        let desc_bytes = nr_block_groups * sb.group_desc_size();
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
    }

    #[ktest]
    fn block_alloc_and_free_single_group_ok() {
        // Happy path: allocate a contiguous run and then free it back.
        let f = Ext2FixtureBuilder::new(1, 128)
            .with_free_blocks(31, 31)
            .block_bitmap(BlockBitmapInit::MetadataOnly)
            .build()
            .unwrap();

        let before_sb_free = f.ext2.super_block().free_blocks_count();
        let before_group_free = f.ext2.block_group(0).free_blocks_count();

        let goal = f.sb.group_first_block_no(0);
        let range = f.ext2.alloc_blocks(8, goal).unwrap();
        let alloc_len = range.end - range.start;
        assert!((1..=8).contains(&alloc_len));

        {
            let sb = f.ext2.super_block();
            assert!(sb.is_data_block_valid(range.start, alloc_len));
            let first_data = sb.first_data_block();
            let start_group = (range.start - first_data) / sb.nr_blocks_per_group();
            let end_group = (range.end - 1 - first_data) / sb.nr_blocks_per_group();
            assert_eq!(start_group, end_group);
        }

        assert_eq!(
            f.ext2.block_group(0).free_blocks_count(),
            before_group_free - alloc_len as u16
        );
        assert_eq!(
            f.ext2.super_block().free_blocks_count(),
            before_sb_free - alloc_len
        );

        f.ext2.free_blocks(range.start, alloc_len).unwrap();
        assert_eq!(f.ext2.block_group(0).free_blocks_count(), before_group_free);
        assert_eq!(f.ext2.super_block().free_blocks_count(), before_sb_free);
    }

    #[ktest]
    fn block_free_rejects_already_free_bit_without_partial_release() {
        clocks::init_for_ktest();
        let f = Ext2FixtureBuilder::new(1, 128)
            .with_free_blocks(31, 31)
            .block_bitmap(BlockBitmapInit::MetadataOnly)
            .build()
            .unwrap();
        let goal = f.sb.group_first_block_no(0);
        let range = f.ext2.alloc_blocks(2, goal).unwrap();
        assert_eq!(range.len(), 2);

        f.ext2.free_blocks(range.start, 1).unwrap();
        let sb_free = f.ext2.super_block().free_blocks_count();
        let group = f.ext2.block_group(0);
        let group_free = group.free_blocks_count();

        assert_errno!(f.ext2.free_blocks(range.start, 2), Errno::EIO);
        assert_eq!(f.ext2.super_block().free_blocks_count(), sb_free);
        assert_eq!(group.free_blocks_count(), group_free);
        let second_bit = (range.start + 1 - group.first_block()) as u16;
        assert!(group.metadata().block_bitmap.is_allocated(second_bit));

        f.ext2.free_blocks(range.start + 1, 1).unwrap();
    }

    #[ktest]
    fn block_alloc_and_free_invalid_returns_err() {
        // No-space and invalid-request checks.
        let f_nospc = Ext2FixtureBuilder::new(1, 128)
            .with_free_blocks(0, 0)
            .block_bitmap(BlockBitmapInit::MetadataOnly)
            .build()
            .unwrap();
        assert_errno!(
            f_nospc.ext2.alloc_blocks(1, f_nospc.sb.first_data_block()),
            Errno::ENOSPC
        );
        assert_errno!(
            f_nospc.ext2.alloc_blocks(0, f_nospc.sb.first_data_block()),
            Errno::EINVAL
        );

        // Inconsistent counters/bitmap shape should surface as EIO on allocation.
        let f_corrupt = Ext2FixtureBuilder::new(1, 128)
            .with_free_blocks(1, 1)
            .block_bitmap(BlockBitmapInit::Full)
            .build()
            .unwrap();
        assert_errno!(
            f_corrupt
                .ext2
                .alloc_blocks(1, f_corrupt.sb.first_data_block()),
            Errno::EIO
        );

        // Free-path boundary and system-zone guards.
        let f_free = Ext2FixtureBuilder::new(1, 128)
            .with_free_blocks(31, 31)
            .block_bitmap(BlockBitmapInit::MetadataOnly)
            .build()
            .unwrap();
        assert!(f_free.ext2.free_blocks(10, 0).is_ok());
        assert_errno!(
            f_free.ext2.free_blocks(f_free.sb.first_data_block(), 1),
            Errno::EIO
        );
    }

    #[ktest]
    fn inode_alloc_and_free_single_group_ok() {
        // Allocate one directory inode and verify bitmap/counter transitions.
        let f = Ext2FixtureBuilder::new(1, 128)
            .with_free_inodes(16, 16)
            .inode_bitmap(InodeBitmapInit::ReservedOnly)
            .build()
            .unwrap();

        let before_sb_free = f.ext2.super_block().free_inodes_count();
        let before_group_free = f.ext2.block_group(0).free_inodes_count();
        let before_used_dirs = {
            let metadata = f.ext2.block_group(0).metadata();
            metadata.desc.used_dirs_count
        };

        let ino = f.ext2.alloc_ino(ROOT_INO, InodeType::Dir).unwrap();
        assert!(ino >= f.sb.first_ino() && ino <= f.sb.total_inodes());

        let bit = ((ino - 1) % f.sb.nr_inodes_per_group()) as u16;
        let metadata = f.ext2.block_group(0).metadata();
        assert!(metadata.inode_bitmap.is_allocated(bit));
        drop(metadata);
        assert_eq!(f.ext2.super_block().free_inodes_count(), before_sb_free - 1);
        assert_eq!(
            f.ext2.block_group(0).free_inodes_count(),
            before_group_free - 1
        );
        assert_eq!(
            f.ext2.block_group(0).metadata().desc.used_dirs_count,
            before_used_dirs + 1
        );

        // Free path now takes caller-provided inode type; no inode-table read is needed.
        let raw_dir = make_raw_inode(0o040755, 1, 0);
        f.ext2.write_back_inode_desc(ino, &raw_dir).unwrap();
        f.ext2.free_inode(ino, InodeType::Dir).unwrap();
        assert_eq!(f.ext2.super_block().free_inodes_count(), before_sb_free);
        assert_eq!(f.ext2.block_group(0).free_inodes_count(), before_group_free);
        assert_eq!(
            f.ext2.block_group(0).metadata().desc.used_dirs_count,
            before_used_dirs
        );
    }

    #[ktest]
    fn inode_alloc_and_free_invalid_returns_err() {
        clocks::init_for_ktest();
        // No free inode counter means ENOSPC without bitmap scan.
        let f_nospc = Ext2FixtureBuilder::new(1, 128)
            .with_free_inodes(0, 0)
            .inode_bitmap(InodeBitmapInit::ReservedOnly)
            .build()
            .unwrap();
        assert_errno!(
            f_nospc.ext2.alloc_ino(ROOT_INO, InodeType::File),
            Errno::ENOSPC
        );
        assert_errno!(
            f_nospc
                .ext2
                .alloc_ino(f_nospc.sb.total_inodes() + 1, InodeType::File),
            Errno::EIO
        );

        // A zero group count with free bitmap bits is corruption, even when
        // the filesystem-wide counter still claims free inodes.
        let f_zero_group = Ext2FixtureBuilder::new(1, 128)
            .with_free_inodes(1, 0)
            .inode_bitmap(InodeBitmapInit::ReservedOnly)
            .build()
            .unwrap();
        assert_errno!(
            f_zero_group.ext2.alloc_ino(ROOT_INO, InodeType::File),
            Errno::EIO
        );

        let f_clean_full = Ext2FixtureBuilder::new(1, 128)
            .with_free_inodes(0, 0)
            .inode_bitmap(InodeBitmapInit::Full)
            .build()
            .unwrap();
        assert_errno!(
            f_clean_full.ext2.alloc_ino(ROOT_INO, InodeType::File),
            Errno::ENOSPC
        );

        // A positive free count and a full bitmap disagree: report corruption.
        let f_full = Ext2FixtureBuilder::new(1, 128)
            .with_free_inodes(8, 8)
            .inode_bitmap(InodeBitmapInit::Full)
            .build()
            .unwrap();
        assert_errno!(f_full.ext2.alloc_ino(ROOT_INO, InodeType::File), Errno::EIO);

        let f_free = Ext2FixtureBuilder::new(1, 128)
            .with_free_inodes(8, 8)
            .inode_bitmap(InodeBitmapInit::ReservedOnly)
            .build()
            .unwrap();
        assert_errno!(
            f_free
                .ext2
                .free_inode(f_free.sb.first_ino() - 1, InodeType::File),
            Errno::EIO
        );

        // An already-free inode is corruption, not a successful reclaim.
        let target_ino = f_free.sb.first_ino();
        let raw_file = make_raw_inode(0o100644, 1, 0);
        f_free
            .ext2
            .write_back_inode_desc(target_ino, &raw_file)
            .unwrap();

        let before_sb = f_free.ext2.super_block().free_inodes_count();
        let before_group = f_free.ext2.block_group(0).free_inodes_count();
        assert_errno!(
            f_free.ext2.free_inode(target_ino, InodeType::File),
            Errno::EIO
        );
        assert_eq!(f_free.ext2.super_block().free_inodes_count(), before_sb);
        assert_eq!(f_free.ext2.block_group(0).free_inodes_count(), before_group);
    }

    #[ktest]
    fn inode_alloc_invalid_reserved_bit_leaves_bitmap_and_counts_unchanged() {
        clocks::init_for_ktest();
        let f = Ext2FixtureBuilder::new(1, 128)
            .with_free_inodes(1000, 1000)
            .inode_bitmap(InodeBitmapInit::Empty)
            .build()
            .unwrap();
        let group = f.ext2.block_group(0);
        assert!(!group.is_inode_allocated(1).unwrap());

        assert_errno!(f.ext2.alloc_ino(ROOT_INO, InodeType::File), Errno::EIO);
        assert!(!group.is_inode_allocated(1).unwrap());
        assert_eq!(group.free_inodes_count(), 1000);
        assert_eq!(f.ext2.super_block().free_inodes_count(), 1000);
        f.ext2.sync_all().unwrap();
    }

    #[ktest]
    fn inode_free_rejects_superblock_counter_overflow_without_bitmap_change() {
        clocks::init_for_ktest();
        let target_ino = make_valid_super_block(1).first_ino();
        let f = Ext2FixtureBuilder::new(1, 128)
            .with_free_inodes(1024, 1013)
            .inode_bitmap(InodeBitmapInit::ReservedPlus(vec![target_ino]))
            .build()
            .unwrap();
        let group = f.ext2.block_group(0);
        assert!(group.is_inode_allocated(target_ino).unwrap());

        assert_errno!(f.ext2.free_inode(target_ino, InodeType::File), Errno::EIO);
        assert!(group.is_inode_allocated(target_ino).unwrap());
        assert_eq!(group.free_inodes_count(), 1013);
        assert_eq!(f.ext2.super_block().free_inodes_count(), 1024);
    }

    #[ktest]
    fn load_group_descs_valid_image_ok() {
        let sb = make_valid_super_block(3);
        let descs = (0..sb.nr_block_groups() as usize)
            .map(|idx| make_valid_group_desc(&sb, idx))
            .collect::<Vec<_>>();
        let disk = Ext2MemoryDisk::new(64);
        disk.write_group_desc_table(&sb, &descs);

        let desc_offset = Bid::new(sb.group_descriptors_bid(0) as u64).to_offset();
        let first_desc = disk
            .segment()
            .read_val::<RawBlockGroup>(desc_offset)
            .unwrap();

        assert_eq!(first_desc.block_bitmap_bid, descs[0].block_bitmap_bid);
        assert_eq!(first_desc.inode_bitmap_bid, descs[0].inode_bitmap_bid);
        assert_eq!(first_desc.inode_table_bid, descs[0].inode_table_bid);
    }

    #[ktest]
    fn persist_and_reload_inode() {
        let (f, root) = default_fixture();

        let child = create_file(&root, "cache_file");
        let child_ino = child.ino();

        let cached = f.ext2.read_inode(child_ino).unwrap();
        assert!(Arc::ptr_eq(&child, &cached));

        drop(cached);
        drop(child);
        f.ext2.sync_all().unwrap();

        let metadata = f.ext2.block_group(0).metadata();
        assert!(metadata.inode_bitmap.is_allocated((child_ino - 1) as u16));
        drop(metadata);

        let reloaded = f.ext2.read_inode(child_ino).unwrap();
        assert_eq!(reloaded.ino(), child_ino);
    }

    #[ktest]
    fn load_block_bitmap_valid_image_ok() {
        let f = Ext2FixtureBuilder::new(2, 128)
            .block_bitmap(BlockBitmapInit::MetadataOnly)
            .build()
            .unwrap();
        let group = f.ext2.block_group(0);
        let first = f.sb.group_first_block_no(0);

        let metadata = group.metadata();
        // Block bitmap, inode bitmap, and inode table blocks must be marked.
        let bb = (f.descs[0].block_bitmap_bid - first) as u16;
        let ib = (f.descs[0].inode_bitmap_bid - first) as u16;
        let it = (f.descs[0].inode_table_bid - first) as u16;
        assert!(metadata.block_bitmap.is_allocated(bb));
        assert!(metadata.block_bitmap.is_allocated(ib));
        assert!(metadata.block_bitmap.is_allocated(it));
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Deterministic direct-write/cache races using an in-memory ext2 device.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use aster_block::{
    BlockDeviceMeta,
    bio::{BioEnqueueError, BioType, SubmittedBio},
};
use device_id::DeviceId;
use ostd::prelude::ktest;

use super::*;
use crate::{
    fs::{
        ext2::{
            fs::ROOT_INO,
            test_utils::{Ext2FixtureBuilder, Ext2MemoryDisk, create_file, reset_disk_clean_state},
        },
        vfs::file_system::FsFlags,
    },
    thread::{Thread, kernel_thread::ThreadOptions},
    time::clocks,
    vm::page_cache::VmoMapMode,
};

const MAX_WAIT_YIELDS: usize = 1_000_000;

#[derive(Debug)]
struct PausedWriteDisk {
    disk: Arc<Ext2MemoryDisk>,
    armed: AtomicBool,
    target_offset: AtomicUsize,
    reject_offset: AtomicUsize,
    rejected: AtomicBool,
    pending: Mutex<Option<SubmittedBio>>,
}

impl PausedWriteDisk {
    fn wait_for_write(&self) {
        for _ in 0..MAX_WAIT_YIELDS {
            if self.pending.lock().is_some() {
                return;
            }
            Thread::yield_now();
        }
        panic!("direct write was not submitted");
    }

    fn complete_write(&self, success: bool) {
        let bio = self.pending.lock().take().unwrap();
        if success {
            self.disk.enqueue(bio).unwrap();
            return;
        }
        // A failed request may have modified part of its destination. Model
        // that explicitly, so an error cannot hide stale cache contents.
        let offset = bio.sid_range().start.to_offset();
        let segment = &bio.segments()[0];
        let mut bytes = vec![0; BLOCK_SIZE / 2];
        segment.dma_slice().read_bytes(0, &mut bytes).unwrap();
        self.disk.segment().write_bytes(offset, &bytes).unwrap();
        bio.complete(BioStatus::IoError);
    }
}

impl BlockDevice for PausedWriteDisk {
    fn enqueue(&self, bio: SubmittedBio) -> core::result::Result<(), BioEnqueueError> {
        if bio.type_() == BioType::Write
            && bio.sid_range().start.to_offset() == self.reject_offset.load(Ordering::Acquire)
        {
            self.rejected.store(true, Ordering::Release);
            return Err(BioEnqueueError::Refused);
        }
        if bio.type_() == BioType::Write
            && bio.sid_range().start.to_offset() == self.target_offset.load(Ordering::Acquire)
            && self.armed.swap(false, Ordering::AcqRel)
        {
            assert!(self.pending.lock().replace(bio).is_none());
            return Ok(());
        }
        self.disk.enqueue(bio)
    }

    fn metadata(&self) -> BlockDeviceMeta {
        self.disk.metadata()
    }
    fn name(&self) -> &str {
        "ext2-paused-write"
    }
    fn id(&self) -> DeviceId {
        self.disk.id()
    }
}

fn paused_fixture() -> (Arc<PausedWriteDisk>, Arc<Ext2>) {
    clocks::init_for_ktest();
    let fixture = Ext2FixtureBuilder::new(1, 256)
        .with_free_blocks(64, 64)
        .with_free_inodes(1000, 1000)
        .build()
        .unwrap();
    let disk = Arc::new(PausedWriteDisk {
        disk: fixture.disk.clone(),
        armed: AtomicBool::new(false),
        target_offset: AtomicUsize::new(usize::MAX),
        reject_offset: AtomicUsize::new(usize::MAX),
        rejected: AtomicBool::new(false),
        pending: Mutex::new(None),
    });
    reset_disk_clean_state(&fixture.disk);
    let fs = Ext2::open(disk.clone(), FsFlags::empty(), None, false).unwrap();
    (disk, fs)
}

#[ktest]
fn direct_write_invalidates_racing_cache_on_success_and_error() {
    for (success, growth) in [(true, false), (false, false), (false, true)] {
        let (disk, fs) = paused_fixture();
        let file = create_file(&fs.read_inode(ROOT_INO).unwrap(), "direct-race");
        let initial = vec![0x11; BLOCK_SIZE];
        let mut reader = VmReader::from(initial.as_slice()).to_fallible();
        file.write_direct_at(0, &mut reader).unwrap();
        let free_before = fs.super_block().free_blocks_count();
        let vmo = file.page_cache().unwrap();
        let outcome = Arc::new(Mutex::new(None));
        let bid = file
            .inner
            .read()
            .block_manager()
            .unwrap()
            .lookup_block(0)
            .unwrap()
            .unwrap();
        disk.target_offset
            .store(bid as usize * BLOCK_SIZE, Ordering::Release);
        disk.armed.store(true, Ordering::Release);
        let writer = {
            let file = file.clone();
            let outcome = outcome.clone();
            ThreadOptions::new(move || {
                let payload = vec![0x22; BLOCK_SIZE * if growth { 2 } else { 1 }];
                let mut reader = VmReader::from(payload.as_slice()).to_fallible();
                *outcome.lock() = Some(file.write_direct_at(0, &mut reader));
            })
            .spawn()
        };
        disk.wait_for_write();
        // VM faults use the block-manager backend without acquiring the
        // outer inode lock held by the direct writer.
        vmo.commit_on(0, VmoMapMode::Private).unwrap();
        let (page, _) = vmo.try_commit_page(0, VmoMapMode::Private).unwrap();
        let mut old = vec![0; BLOCK_SIZE];
        page.read_bytes(0, &mut old).unwrap();
        disk.complete_write(success);
        writer.join();
        let result = outcome.lock().take().unwrap();
        let result_correct = if success {
            result.is_ok_and(|n| n == BLOCK_SIZE)
        } else {
            result.is_err_and(|e| e.error() == Errno::EIO)
        };
        let mut expected = vec![0x22; BLOCK_SIZE];
        if !success {
            expected[BLOCK_SIZE / 2..].fill(0x11);
        }
        let mut buffered = vec![0; BLOCK_SIZE];
        let mut output = VmWriter::from(buffered.as_mut_slice()).to_fallible();
        file.read_at(0, &mut output, None).unwrap();
        let mut direct = vec![0; BLOCK_SIZE];
        let mut output = VmWriter::from(direct.as_mut_slice()).to_fallible();
        file.read_direct_at(0, &mut output).unwrap();
        assert_eq!(old, initial);
        assert_eq!(buffered, expected);
        assert_eq!(direct, expected);
        assert!(result_correct, "success={success}, growth={growth}");
        assert_eq!(file.file_size(), BLOCK_SIZE);
        assert_eq!(fs.super_block().free_blocks_count(), free_before);
        fs.sync_all().unwrap();
    }
}

/// A second submission failure must not let rollback race the first DMA write.
#[ktest]
fn direct_write_drains_submitted_io_before_returning_error() {
    let (disk, fs) = paused_fixture();
    let root = fs.read_inode(ROOT_INO).unwrap();
    let file = create_file(&root, "drain");
    let spacer = create_file(&root, "spacer");
    let initial = vec![0x11; BLOCK_SIZE];
    for (target, offset) in [(&file, 0), (&spacer, 0), (&file, BLOCK_SIZE)] {
        let mut reader = VmReader::from(initial.as_slice()).to_fallible();
        target.write_direct_at(offset, &mut reader).unwrap();
    }
    let manager = file.inner.read().block_manager().unwrap().clone();
    let first = manager.lookup_block(0).unwrap().unwrap();
    let second = manager.lookup_block(1).unwrap().unwrap();
    assert_ne!(second, first + 1, "test requires two separate I/O runs");
    let free_before = fs.super_block().free_blocks_count();
    disk.target_offset
        .store(first as usize * BLOCK_SIZE, Ordering::Release);
    disk.reject_offset
        .store(second as usize * BLOCK_SIZE, Ordering::Release);
    disk.armed.store(true, Ordering::Release);
    let finished = Arc::new(AtomicBool::new(false));
    let result = Arc::new(Mutex::new(None));
    let writer = {
        let file = file.clone();
        let result = result.clone();
        let finished = finished.clone();
        ThreadOptions::new(move || {
            let payload = vec![0x22; BLOCK_SIZE * 2];
            let mut reader = VmReader::from(payload.as_slice()).to_fallible();
            let outcome = file.write_direct_at(0, &mut reader);
            *result.lock() = Some(outcome);
            finished.store(true, Ordering::Release);
        })
        .cpu_affinity(ostd::cpu::CpuId::current_racy().into())
        .spawn()
    };
    disk.wait_for_write();
    // With fixed affinity, cpu=None after the rejection means the writer
    // blocked waiting for the first BIO, rather than migrating to another CPU.
    let mut observed_stop = false;
    for _ in 0..MAX_WAIT_YIELDS {
        if disk.rejected.load(Ordering::Acquire)
            && (finished.load(Ordering::Acquire)
                || writer.task().schedule_info().cpu.get().is_none())
        {
            observed_stop = true;
            break;
        }
        Thread::yield_now();
    }
    let returned_early = finished.load(Ordering::Acquire);
    disk.complete_write(true);
    writer.join();
    let outcome = result.lock().take().unwrap();
    let mut bytes = vec![0; BLOCK_SIZE * 2];
    let mut output = VmWriter::from(bytes.as_mut_slice()).to_fallible();
    file.read_direct_at(0, &mut output).unwrap();
    let mut expected = vec![0x22; BLOCK_SIZE * 2];
    expected[BLOCK_SIZE..].fill(0x11);
    assert!(disk.rejected.load(Ordering::Acquire));
    assert!(
        observed_stop,
        "writer never reached a terminal or blocked state"
    );
    assert!(!returned_early);
    assert!(outcome.is_err());
    assert_eq!(bytes, expected);
    assert_eq!(file.file_size(), BLOCK_SIZE * 2);
    assert_eq!(fs.super_block().free_blocks_count(), free_before);
    disk.reject_offset.store(usize::MAX, Ordering::Release);
    fs.sync_all().unwrap();
}

/// Preparation may allocate a tail before the initial cache flush fails.
#[ktest]
fn direct_write_rolls_back_growth_when_initial_flush_fails() {
    let (disk, fs) = paused_fixture();
    let file = create_file(&fs.read_inode(ROOT_INO).unwrap(), "initial-flush-error");
    let initial = vec![0x11; BLOCK_SIZE];
    let mut reader = VmReader::from(initial.as_slice()).to_fallible();
    file.write_direct_at(0, &mut reader).unwrap();
    let dirty = vec![0x33; BLOCK_SIZE];
    let mut reader = VmReader::from(dirty.as_slice()).to_fallible();
    file.write_at(0, &mut reader).unwrap();
    let vmo = file.page_cache().unwrap();
    let bid = file
        .inner
        .read()
        .block_manager()
        .unwrap()
        .lookup_block(0)
        .unwrap()
        .unwrap();
    let free_before = fs.super_block().free_blocks_count();
    disk.target_offset
        .store(bid as usize * BLOCK_SIZE, Ordering::Release);
    disk.armed.store(true, Ordering::Release);
    let result = Arc::new(Mutex::new(None));
    let writer = {
        let file = file.clone();
        let result = result.clone();
        ThreadOptions::new(move || {
            let bytes = vec![0x22; BLOCK_SIZE * 2];
            let mut reader = VmReader::from(bytes.as_slice()).to_fallible();
            let outcome = file.write_direct_at(0, &mut reader);
            *result.lock() = Some(outcome);
        })
        .spawn()
    };
    disk.wait_for_write();
    disk.complete_write(false);
    writer.join();
    let result = result.lock().take().unwrap();
    let restored = file.file_size() == BLOCK_SIZE
        && vmo.size() == BLOCK_SIZE
        && fs.super_block().free_blocks_count() == free_before;
    assert!(result.is_err_and(|error| error.error() == Errno::EIO));
    assert!(restored);
    fs.sync_all().unwrap();
}

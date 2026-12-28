// SPDX-License-Identifier: MPL-2.0

//! A bounded, opt-in volatile block device for temporary filesystems.

use core::{
    fmt,
    sync::atomic::{AtomicU32, Ordering},
};

use aster_block::{
    BLOCK_SIZE, BlockDevice, BlockDeviceMeta, MajorIdOwner, SECTOR_SIZE,
    bio::{BioEnqueueError, BioStatus, BioType, SubmittedBio},
};
use device_id::{DeviceId, MajorId, MinorId};

use crate::prelude::*;

static SIZE_KIB: AtomicU32 = AtomicU32::new(0);
aster_cmdline::define_kv_param!("asterinas.ramdisk_kib", SIZE_KIB);

const MAX_KIB: usize = 16 * 1024;

pub(super) fn init_in_first_kthread() {
    let kib = SIZE_KIB.load(Ordering::Relaxed) as usize;
    if kib == 0 {
        return;
    }

    if kib > MAX_KIB || !(kib * 1024).is_multiple_of(BLOCK_SIZE) {
        warn!("invalid ramdisk size in KiB: {}", kib);
        return;
    }

    let Some(disk) = RamDisk::new(kib * 1024) else {
        warn!("could not allocate ram0");
        return;
    };
    if aster_block::register(Arc::new(disk)).is_err() {
        warn!("could not register ram0");
    }
}

struct RamDisk {
    stats: aster_block::IoStats,
    major: MajorIdOwner,
    size: usize,
    blocks: Mutex<Vec<Vec<u8>>>,
}

impl RamDisk {
    fn new(size: usize) -> Option<Self> {
        let major = aster_block::acquire_major(MajorId::new(1), "ramdisk").ok()?;
        // Avoid a multi-megabyte contiguous allocation on small systems.
        let mut blocks = Vec::new();
        blocks.try_reserve_exact(size / BLOCK_SIZE).ok()?;
        for _ in 0..size / BLOCK_SIZE {
            let mut block = Vec::new();
            block.try_reserve_exact(BLOCK_SIZE).ok()?;
            block.resize(BLOCK_SIZE, 0);
            blocks.push(block);
        }
        Some(Self {
            stats: aster_block::IoStats::default(),
            major,
            size,
            blocks: Mutex::new(blocks),
        })
    }

    fn transfer(&self, bio: &SubmittedBio) -> BioStatus {
        // Serialize a complete request, including a flush, with earlier writes.
        let mut blocks = self.blocks.lock();
        let op = bio.type_();
        if op == BioType::Flush {
            return BioStatus::Complete;
        }

        let range = bio.sid_range();
        if bio.sid_offset() != 0
            || range.start > range.end
            || range.end.to_raw() > (self.size / SECTOR_SIZE) as u64
        {
            return BioStatus::IoError;
        }
        let mut offset = range.start.to_raw() as usize * SECTOR_SIZE;
        let end = range.end.to_raw() as usize * SECTOR_SIZE;
        if bio
            .segments()
            .iter()
            .try_fold(offset, |pos, seg| pos.checked_add(seg.nbytes()))
            != Some(end)
        {
            return BioStatus::IoError;
        }

        for segment in bio.segments() {
            let mut pos = 0;
            while pos < segment.nbytes() {
                let start = offset % BLOCK_SIZE;
                let bytes = (BLOCK_SIZE - start).min(segment.nbytes() - pos);
                let slice = &mut blocks[offset / BLOCK_SIZE][start..start + bytes];
                let result = match op {
                    BioType::Read => segment.write_from_device(pos, slice),
                    BioType::Write => segment.read_for_device(pos, slice),
                    BioType::Flush => unreachable!(),
                };
                if result.is_err() {
                    return BioStatus::IoError;
                }
                offset += bytes;
                pos += bytes;
            }
        }
        BioStatus::Complete
    }
}

impl Debug for RamDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RamDisk").field("size", &self.size).finish()
    }
}

impl BlockDevice for RamDisk {
    fn enqueue(&self, bio: SubmittedBio) -> core::result::Result<(), BioEnqueueError> {
        let status = self.transfer(&bio);
        // Completion may submit another request and must run without the lock.
        bio.complete(status);
        Ok(())
    }

    fn metadata(&self) -> BlockDeviceMeta {
        BlockDeviceMeta {
            max_nr_segments_per_bio: self.size / SECTOR_SIZE,
            nr_sectors: self.size / SECTOR_SIZE,
        }
    }

    fn name(&self) -> &str {
        "ram0"
    }

    fn io_stats(&self) -> Option<&aster_block::IoStats> {
        Some(&self.stats)
    }

    fn id(&self) -> DeviceId {
        DeviceId::new(self.major.get(), MinorId::new(0))
    }
}

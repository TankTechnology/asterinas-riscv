// SPDX-License-Identifier: MPL-2.0

use aster_block::{
    BlockDevice, BlockDeviceMeta, IoStats, SECTOR_SIZE,
    bio::{Bio, BioEnqueueError, BioStatus, BioType, SubmittedBio},
    id::Sid,
};
use device_id::{DeviceId, MajorId, MinorId};
use io_util::batch::IoBatch;
use ostd::prelude::ktest;

use crate::prelude::*;

#[derive(Debug)]
struct TestDisk {
    stats: IoStats,
    parent: Option<Arc<TestDisk>>,
    reject: bool,
    pending: Mutex<Vec<SubmittedBio>>,
}

impl Default for TestDisk {
    fn default() -> Self {
        Self {
            stats: IoStats::default(),
            parent: None,
            reject: false,
            pending: Mutex::new(Vec::new()),
        }
    }
}

impl BlockDevice for TestDisk {
    fn enqueue(&self, bio: SubmittedBio) -> core::result::Result<(), BioEnqueueError> {
        if self.reject {
            return Err(BioEnqueueError::Refused);
        }
        if let Some(parent) = &self.parent {
            return parent.enqueue(bio);
        }
        self.pending.lock().push(bio);
        Ok(())
    }

    fn metadata(&self) -> BlockDeviceMeta {
        BlockDeviceMeta::default()
    }

    fn name(&self) -> &str {
        "test-disk"
    }

    fn id(&self) -> DeviceId {
        DeviceId::new(
            MajorId::new(0),
            MinorId::new(u32::from(self.parent.is_some())),
        )
    }

    fn io_stats(&self) -> Option<&IoStats> {
        Some(&self.stats)
    }

    fn whole_disk(&self) -> Option<&dyn BlockDevice> {
        self.parent.as_deref().map(|d| d as &dyn BlockDevice)
    }
}

impl TestDisk {
    fn counters(&self) -> Vec<u64> {
        let line = alloc::format!("{}", self.stats);
        let fields: Vec<_> = line
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(fields.len(), 17);
        fields
    }

    fn finish(&self, status: BioStatus) {
        let bio = self.pending.lock().pop().unwrap();
        bio.complete(status);
    }
}

fn flush() -> Bio {
    Bio::new(BioType::Flush, Sid::new(0), Vec::new(), None)
}

#[ktest]
fn rejected_and_failed_bios_leave_no_flight() {
    let mut disk = TestDisk {
        reject: true,
        ..Default::default()
    };
    let mut batch = IoBatch::new();
    assert_eq!(
        flush().submit(&disk, &mut batch),
        Err(BioEnqueueError::Refused)
    );
    assert_eq!(disk.counters()[8], 0);
    disk.reject = false;
    flush().submit(&disk, &mut batch).unwrap();
    assert_eq!(disk.counters()[8], 1);
    disk.finish(BioStatus::IoError);
    assert!(batch.wait_all().is_err());
    assert_eq!(disk.counters()[8], 0);
    assert_eq!(disk.counters()[15], 0);
}

#[ktest]
fn partition_and_disk_account_once_per_completion() {
    let disk = Arc::new(TestDisk::default());
    let part = TestDisk {
        parent: Some(disk.clone()),
        ..Default::default()
    };
    let mut batch = IoBatch::new();
    flush().submit(disk.as_ref(), &mut batch).unwrap();
    flush().submit(&part, &mut batch).unwrap();
    assert_eq!(disk.counters()[8], 2);
    assert_eq!(part.counters()[8], 1);
    disk.finish(BioStatus::Complete);
    assert_eq!(disk.counters()[8], 1);
    assert_eq!(part.counters()[8], 0);
    disk.finish(BioStatus::Complete);
    batch.wait_all().unwrap();
    assert_eq!(disk.counters()[15], 2);
    assert_eq!(part.counters()[15], 1);
}

#[ktest]
fn recycled_device_id_does_not_inherit_pending_io() {
    let old = TestDisk::default();
    let new = TestDisk::default();
    assert_eq!(old.id(), new.id());
    let mut batch = IoBatch::new();
    flush().submit(&old, &mut batch).unwrap();
    assert_eq!(new.counters()[8], 0);
    old.finish(BioStatus::Complete);
    batch.wait_all().unwrap();
    assert_eq!(old.counters()[15], 1);
    assert_eq!(new.counters()[15], 0);
}

#[derive(Debug)]
struct RmwMemDisk {
    data: Mutex<Vec<u8>>,
}

impl BlockDevice for RmwMemDisk {
    fn enqueue(&self, bio: SubmittedBio) -> core::result::Result<(), BioEnqueueError> {
        let mut data = self.data.lock();
        let mut offset = bio.sid_range().start.to_offset();
        let mut status = BioStatus::Complete;
        for segment in bio.segments() {
            let mut pos = 0;
            while pos < segment.nbytes() {
                let n = SECTOR_SIZE.min(segment.nbytes() - pos);
                let slice = &mut data[offset..offset + n];
                let ok = match bio.type_() {
                    BioType::Read => segment.write_from_device(pos, slice),
                    BioType::Write => segment.read_for_device(pos, slice),
                    _ => {
                        status = BioStatus::NotSupported;
                        break;
                    }
                };
                if ok.is_err() {
                    status = BioStatus::IoError;
                    break;
                }
                offset += n;
                pos += n;
            }
            if status != BioStatus::Complete {
                break;
            }
        }
        bio.complete(status);
        Ok(())
    }

    fn metadata(&self) -> BlockDeviceMeta {
        BlockDeviceMeta {
            max_nr_segments_per_bio: 16,
            nr_sectors: self.data.lock().len() / SECTOR_SIZE,
        }
    }

    fn name(&self) -> &str {
        "rmw-mem-disk"
    }

    fn id(&self) -> DeviceId {
        DeviceId::new(MajorId::new(0), MinorId::new(99))
    }
}

#[ktest]
fn partial_sector_write_rmw_preserves_neighbors_and_writes_target() {
    use ostd::mm::{VmIo, VmReader, VmWriter};

    let initial: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
    let disk: Arc<dyn BlockDevice> = Arc::new(RmwMemDisk {
        data: Mutex::new(initial.clone()),
    });
    let mut expected = initial.clone();

    for (offset, payload) in [
        (1082usize, &[0xdeu8, 0xad, 0xbe, 0xef][..]),
        (1022usize, &[0xaa, 0xbb, 0xcc, 0xdd][..]),
    ] {
        let mut reader = VmReader::from(payload).to_fallible();
        VmIo::write(disk.as_ref(), offset, &mut reader).unwrap();
        expected[offset..offset + payload.len()].copy_from_slice(payload);

        let mut read_back = vec![0u8; 8192];
        let mut w = VmWriter::from(read_back.as_mut_slice()).to_fallible();
        VmIo::read(disk.as_ref(), 0, &mut w).unwrap();
        assert_eq!(read_back, expected);
    }
}

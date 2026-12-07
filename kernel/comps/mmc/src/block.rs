// SPDX-License-Identifier: MPL-2.0

use alloc::{
    format,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    fmt,
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};

use aster_block::{
    BlockDeviceMeta, EXTENDED_DEVICE_ID_ALLOCATOR, PartitionInfo, PartitionNode, SECTOR_SIZE,
    bio::{BioEnqueueError, BioSegment, BioStatus, BioType, SubmittedBio, bio_segment_pool_init},
};
use device_id::{DeviceId, MinorId};
use ostd::sync::{Mutex, SpinLock};

use crate::{
    MMC_BLOCK_MAJOR_ID, MMC_LAYOUT_32G, MMC_WRITE_PARTITION2, MMC_WRITE_PARTITION3,
    arch::MmioHost,
    card::{CacheState, Card},
    sdhci::{Command, HostError},
};

const DEVICE_MINORS: u32 = 16;
// Match the standard SDHCI 512-KiB request boundary while remaining far below
// the controller's 16-bit block-count limit.
const PIO_TRANSFER_SECTORS: usize = 1024;
const PIO_TRANSFER_BYTES: usize = PIO_TRANSFER_SECTORS * SECTOR_SIZE;
const P2_START_LBA: u64 = 0x000f_a022;
const P2_NR_SECTORS: u64 = 0x0080_0000;
const P2_END_LBA: u64 = P2_START_LBA + P2_NR_SECTORS;

const MIGRATED_P2_END_LBA: u64 = P2_START_LBA + (32 << 30) / SECTOR_SIZE as u64;
const MIGRATED_P3_END_LBA: u64 = P2_END_LBA + 0x0e53_0fbd;
const MIGRATED_DISK_NR_SECTORS: u64 = MIGRATED_P3_END_LBA + 33;
const MIGRATED_GPT_LAYOUT: [Range<u64>; 3] = [
    34..P2_START_LBA,
    P2_START_LBA..MIGRATED_P2_END_LBA,
    MIGRATED_P2_END_LBA..MIGRATED_P3_END_LBA,
];

fn physical_lba(logical_lba: u64, sid_offset: u64, upper_bound: u64) -> Option<u64> {
    let physical = sid_offset.checked_add(logical_lba)?;
    (physical < upper_bound).then_some(physical)
}

fn partition2_geometry_matches(start_lba: u64, nr_sectors: u64) -> bool {
    start_lba == P2_START_LBA && nr_sectors == P2_NR_SECTORS
}

fn migrated_layout_matches(
    card_sectors: u64,
    entries: impl Iterator<Item = (usize, Option<Range<u64>>)>,
) -> bool {
    card_sectors == MIGRATED_DISK_NR_SECTORS
        && entries.eq(MIGRATED_GPT_LAYOUT.into_iter().map(Some).enumerate())
}

fn partition_write_allowed(
    armed: bool,
    geometry_matches: bool,
    window: Range<u64>,
    sid_offset: u64,
    first_lba: u64,
    nr_sectors: u64,
) -> bool {
    armed
        && geometry_matches
        && sid_offset == window.start
        && nr_sectors != 0
        && sid_offset
            .checked_add(first_lba)
            .and_then(|start| start.checked_add(nr_sectors))
            .is_some_and(|end| end <= window.end)
}

fn pio_transfer_buffer_len(segment_len: usize) -> usize {
    segment_len.min(PIO_TRANSFER_BYTES)
}

struct MmcBlockState {
    host: MmioHost,
    card: Card,
    cache: Option<CacheState>,
    pio_buffer: Vec<u8>,
    chunks: Vec<(usize, usize, usize)>,
}

pub(super) fn register(host: MmioHost, card: Card) -> Result<(), ()> {
    let id = DeviceId::new(MMC_BLOCK_MAJOR_ID.get().unwrap().get(), MinorId::new(0));
    let partition2_write_armed = MMC_WRITE_PARTITION2.load(Ordering::Relaxed);
    let migrated_layout = MMC_LAYOUT_32G.load(Ordering::Relaxed);
    let partition3_write_armed = migrated_layout && MMC_WRITE_PARTITION3.load(Ordering::Relaxed);
    let card_sectors = card.nr_sectors();
    let device = Arc::new_cyclic(|weak_self| MegrezMmcBlock {
        state: Mutex::new(MmcBlockState {
            host,
            card,
            cache: None,
            pio_buffer: Vec::new(),
            chunks: Vec::with_capacity(32),
        }),
        id,
        partitions: SpinLock::new(None),
        weak_self: weak_self.clone(),
        partition2_write_armed,
        partition3_write_armed,
        migrated_layout,
        card_sectors,
        geometry_matches: AtomicBool::new(false),
    });
    aster_block::register(device).map_err(|_| ())?;
    bio_segment_pool_init();
    if partition2_write_armed {
        ostd::warn!("[mmc] mmcblk0 registered with partition-2 writes armed");
    }
    if partition3_write_armed {
        ostd::warn!("[mmc] mmcblk0 registered with partition-3 writes armed");
    }
    if !partition2_write_armed && !partition3_write_armed {
        ostd::info!("[mmc] mmcblk0 registered read-only");
    }
    Ok(())
}

struct MegrezMmcBlock {
    state: Mutex<MmcBlockState>,
    id: DeviceId,
    partitions: SpinLock<Option<Vec<Arc<PartitionNode>>>>,
    weak_self: Weak<Self>,
    partition2_write_armed: bool,
    partition3_write_armed: bool,
    migrated_layout: bool,
    card_sectors: u64,
    geometry_matches: AtomicBool,
}

impl fmt::Debug for MegrezMmcBlock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MegrezMmcBlock")
            .field("name", &"mmcblk0")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl aster_block::BlockDevice for MegrezMmcBlock {
    fn enqueue(&self, bio: SubmittedBio) -> Result<(), BioEnqueueError> {
        let status = match bio.type_() {
            BioType::Write => self.write_bio(&bio),
            BioType::Flush => self.flush_bio(),
            BioType::Read => self.read_bio(&bio),
        };
        bio.complete(status);
        Ok(())
    }

    fn metadata(&self) -> BlockDeviceMeta {
        BlockDeviceMeta {
            max_nr_segments_per_bio: usize::MAX,
            nr_sectors: self.state.lock().card.nr_sectors() as usize,
        }
    }

    fn name(&self) -> &str {
        "mmcblk0"
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn set_partitions(&self, infos: Vec<Option<PartitionInfo>>) {
        let geometry_matches = if self.migrated_layout {
            let entries = infos
                .iter()
                .enumerate()
                .filter_map(|(index, info)| Some((index, info.as_ref()?.gpt_sector_range())));
            migrated_layout_matches(self.card_sectors, entries)
        } else {
            infos.get(1).and_then(Option::as_ref).is_some_and(|info| {
                partition2_geometry_matches(info.start_sector(), info.total_sectors())
            })
        };
        self.geometry_matches
            .store(geometry_matches, Ordering::Relaxed);
        if (self.partition2_write_armed || self.partition3_write_armed) && !geometry_matches {
            ostd::error!("[mmc] partition geometry mismatch; writes remain disabled");
        }
        let mut partitions = self.partitions.lock();
        if let Some(old) = partitions.take() {
            for partition in old {
                let _ = aster_block::unregister(partition.id());
            }
        }
        let mut new = Vec::new();
        for (position, info) in infos.into_iter().enumerate() {
            let Some(info) = info else { continue };
            let number = position as u32 + 1;
            let id = if number < DEVICE_MINORS {
                DeviceId::new(
                    self.id.major(),
                    MinorId::new(self.id.minor().get() + number),
                )
            } else {
                EXTENDED_DEVICE_ID_ALLOCATOR.get().unwrap().allocate()
            };
            let name = format!("mmcblk0p{}", number);
            let whole = self.weak_self.upgrade().unwrap();
            new.push(Arc::new(PartitionNode::new(id, name, whole, info)));
        }
        for partition in &new {
            let _ = aster_block::register(partition.clone());
        }
        *partitions = Some(new);
    }

    fn partitions(&self) -> Option<Vec<Arc<dyn aster_block::BlockDevice>>> {
        self.partitions.lock().as_ref().map(|partitions| {
            partitions
                .iter()
                .map(|partition| partition.clone() as Arc<dyn aster_block::BlockDevice>)
                .collect()
        })
    }
}

impl MegrezMmcBlock {
    fn cache_state(
        host: &mut MmioHost,
        card: Card,
        state: &mut Option<CacheState>,
    ) -> Result<CacheState, HostError> {
        if let Some(state) = state {
            return Ok(*state);
        }
        let detected = card.detect_cache(host)?;
        ostd::info!("[mmc] SD cache state: {:?}", detected);
        *state = Some(detected);
        Ok(detected)
    }

    fn flush_bio(&self) -> BioStatus {
        let mut state = self.state.lock();
        let MmcBlockState {
            host, card, cache, ..
        } = &mut *state;
        let result =
            Self::cache_state(host, *card, cache).and_then(|cache| card.flush_cache(host, cache));
        match result {
            Ok(()) => BioStatus::Complete,
            Err(error) => {
                ostd::error!("[mmc] SD cache flush failed: {:?}", error);
                BioStatus::IoError
            }
        }
    }

    fn read_bio(&self, bio: &SubmittedBio) -> BioStatus {
        let total_len: usize = bio.segments().iter().map(|segment| segment.nbytes()).sum();
        if total_len == 0 {
            return BioStatus::Complete;
        }
        if !total_len.is_multiple_of(SECTOR_SIZE) {
            return BioStatus::IoError;
        }

        let logical_lba = bio.sid_range().start.to_raw();
        let mut state = self.state.lock();
        let MmcBlockState {
            host,
            card,
            pio_buffer,
            chunks,
            ..
        } = &mut *state;
        let Some(mut lba) = physical_lba(logical_lba, bio.sid_offset(), card.nr_sectors()) else {
            return BioStatus::IoError;
        };
        let total_sectors = (total_len / SECTOR_SIZE) as u64;
        let Some(end_lba) = lba.checked_add(total_sectors) else {
            return BioStatus::IoError;
        };
        if end_lba > card.nr_sectors() || end_lba > u32::MAX as u64 + 1 {
            return BioStatus::IoError;
        }

        let batch_limit = pio_transfer_buffer_len(total_len.max(SECTOR_SIZE));
        chunks.clear();
        let mut filled = 0;
        for (index, segment) in bio.segments().iter().enumerate() {
            if !segment.nbytes().is_multiple_of(SECTOR_SIZE) {
                chunks.clear();
                return BioStatus::IoError;
            }
            let mut offset = 0;
            while offset < segment.nbytes() {
                let length = (segment.nbytes() - offset).min(batch_limit - filled);
                chunks.push((index, offset, length));
                offset += length;
                filled += length;
                if filled == batch_limit {
                    let ok = Self::execute_read_batch(
                        host,
                        *card,
                        &mut lba,
                        filled,
                        pio_buffer,
                        chunks,
                        bio.segments(),
                    );
                    chunks.clear();
                    if !ok {
                        return BioStatus::IoError;
                    }
                    filled = 0;
                }
            }
        }
        if filled > 0 {
            let ok = Self::execute_read_batch(
                host,
                *card,
                &mut lba,
                filled,
                pio_buffer,
                chunks,
                bio.segments(),
            );
            chunks.clear();
            if !ok {
                return BioStatus::IoError;
            }
        }
        BioStatus::Complete
    }

    fn execute_read_batch(
        host: &mut MmioHost,
        card: Card,
        lba: &mut u64,
        filled: usize,
        pio_buffer: &mut Vec<u8>,
        chunks: &[(usize, usize, usize)],
        segments: &[BioSegment],
    ) -> bool {
        if filled == SECTOR_SIZE {
            let mut sector = [0u8; SECTOR_SIZE];
            if card.read_sector(host, *lba, &mut sector).is_err() {
                return false;
            }
            let mut position = 0;
            for &(index, offset, length) in chunks {
                if segments[index]
                    .write_from_device(offset, &sector[position..position + length])
                    .is_err()
                {
                    return false;
                }
                position += length;
            }
            *lba += 1;
            return true;
        }

        if host.has_sdma() {
            let block_count = filled / SECTOR_SIZE;
            let command = Command::read_multiple_blocks(*lba as u32, block_count as u16);
            if host.run_sdma_command(command, filled).is_err() {
                return false;
            }
            // Stage through a 4 KiB L1-cached stack buffer instead of copying
            // directly from the `PBMT_NC` SDMA alias to a `PBMT_NC`
            // `BioSegmentPool` alias: interleaved NC loads and NC stores flush
            // the SiFive P550 write-combining buffer on every 8-byte word.
            let mut stage = [0u8; 4096];
            let mut sdma_pos = 0;
            for &(index, offset, length) in chunks {
                let segment = &segments[index];
                let mut done = 0;
                while done < length {
                    let step = (length - done).min(stage.len());
                    if host
                        .read_sdma_bytes(sdma_pos + done, &mut stage[..step])
                        .is_err()
                    {
                        return false;
                    }
                    if segment
                        .write_from_device(offset + done, &stage[..step])
                        .is_err()
                    {
                        return false;
                    }
                    done += step;
                }
                sdma_pos += length;
            }
            *lba += block_count as u64;
            return true;
        }

        if pio_buffer.len() < filled {
            pio_buffer.resize(filled, 0);
        }
        let transfer = &mut pio_buffer[..filled];
        if card.read_sectors(host, *lba, transfer).is_err() {
            return false;
        }
        let mut position = 0;
        for &(index, offset, length) in chunks {
            if segments[index]
                .write_from_device(offset, &transfer[position..position + length])
                .is_err()
            {
                return false;
            }
            position += length;
        }
        *lba += (filled / SECTOR_SIZE) as u64;
        true
    }

    fn write_bio(&self, bio: &SubmittedBio) -> BioStatus {
        let first_lba = bio.sid_range().start.to_raw();
        let nr_sectors = bio.sid_range().end.to_raw().saturating_sub(first_lba);
        let geometry_matches = self.geometry_matches.load(Ordering::Relaxed);
        let boundary = if self.migrated_layout {
            MIGRATED_P2_END_LBA
        } else {
            P2_END_LBA
        };
        let p2_allowed = partition_write_allowed(
            self.partition2_write_armed,
            geometry_matches,
            P2_START_LBA..boundary,
            bio.sid_offset(),
            first_lba,
            nr_sectors,
        );
        let p3_allowed = partition_write_allowed(
            self.partition3_write_armed,
            geometry_matches,
            MIGRATED_P2_END_LBA..MIGRATED_P3_END_LBA,
            bio.sid_offset(),
            first_lba,
            nr_sectors,
        );
        if !p2_allowed && !p3_allowed {
            return BioStatus::NotSupported;
        }

        let total_len: usize = bio.segments().iter().map(|segment| segment.nbytes()).sum();
        if total_len == 0 {
            return BioStatus::Complete;
        }
        if !total_len.is_multiple_of(SECTOR_SIZE) {
            return BioStatus::IoError;
        }

        let mut state = self.state.lock();
        let MmcBlockState {
            host,
            card,
            cache,
            pio_buffer,
            chunks,
        } = &mut *state;
        if let Err(error) = Self::cache_state(host, *card, cache) {
            ostd::error!("[mmc] refusing SD write without cache state: {:?}", error);
            return BioStatus::IoError;
        }
        let Some(mut lba) = physical_lba(first_lba, bio.sid_offset(), card.nr_sectors()) else {
            return BioStatus::IoError;
        };
        let total_sectors = (total_len / SECTOR_SIZE) as u64;
        let Some(end_lba) = lba.checked_add(total_sectors) else {
            return BioStatus::IoError;
        };
        if end_lba > card.nr_sectors() || end_lba > u32::MAX as u64 + 1 {
            return BioStatus::IoError;
        }

        let batch_limit = pio_transfer_buffer_len(total_len.max(SECTOR_SIZE));
        chunks.clear();
        let mut filled = 0;
        for (index, segment) in bio.segments().iter().enumerate() {
            if !segment.nbytes().is_multiple_of(SECTOR_SIZE) {
                chunks.clear();
                return BioStatus::IoError;
            }
            let mut offset = 0;
            while offset < segment.nbytes() {
                let length = (segment.nbytes() - offset).min(batch_limit - filled);
                chunks.push((index, offset, length));
                offset += length;
                filled += length;
                if filled == batch_limit {
                    let ok = Self::execute_write_batch(
                        host,
                        *card,
                        &mut lba,
                        filled,
                        pio_buffer,
                        chunks,
                        bio.segments(),
                    );
                    chunks.clear();
                    if !ok {
                        return BioStatus::IoError;
                    }
                    filled = 0;
                }
            }
        }
        if filled > 0 {
            let ok = Self::execute_write_batch(
                host,
                *card,
                &mut lba,
                filled,
                pio_buffer,
                chunks,
                bio.segments(),
            );
            chunks.clear();
            if !ok {
                return BioStatus::IoError;
            }
        }
        BioStatus::Complete
    }

    fn execute_write_batch(
        host: &mut MmioHost,
        card: Card,
        lba: &mut u64,
        filled: usize,
        pio_buffer: &mut Vec<u8>,
        chunks: &[(usize, usize, usize)],
        segments: &[BioSegment],
    ) -> bool {
        if filled == SECTOR_SIZE {
            let mut sector = [0u8; SECTOR_SIZE];
            let mut position = 0;
            for &(index, offset, length) in chunks {
                if segments[index]
                    .read_for_device(offset, &mut sector[position..position + length])
                    .is_err()
                {
                    return false;
                }
                position += length;
            }
            if card.write_sector(host, *lba, &sector).is_err() {
                return false;
            }
            *lba += 1;
            return true;
        }

        if host.has_sdma() {
            let block_count = filled / SECTOR_SIZE;
            let mut stage = [0u8; 4096];
            let mut sdma_pos = 0;
            for &(index, offset, length) in chunks {
                let segment = &segments[index];
                let mut done = 0;
                while done < length {
                    let step = (length - done).min(stage.len());
                    if segment
                        .read_for_device(offset + done, &mut stage[..step])
                        .is_err()
                    {
                        return false;
                    }
                    if host
                        .write_sdma_bytes(sdma_pos + done, &stage[..step])
                        .is_err()
                    {
                        return false;
                    }
                    done += step;
                }
                sdma_pos += length;
            }
            let command = Command::write_multiple_blocks(*lba as u32, block_count as u16);
            if host.run_sdma_command(command, filled).is_err() {
                return false;
            }
            *lba += block_count as u64;
            return true;
        }

        if pio_buffer.len() < filled {
            pio_buffer.resize(filled, 0);
        }
        let transfer = &mut pio_buffer[..filled];
        let mut position = 0;
        for &(index, offset, length) in chunks {
            if segments[index]
                .read_for_device(offset, &mut transfer[position..position + length])
                .is_err()
            {
                return false;
            }
            position += length;
        }
        if card.write_sectors(host, *lba, transfer).is_err() {
            return false;
        }
        *lba += (filled / SECTOR_SIZE) as u64;
        true
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn translates_partition_relative_sectors_once() {
        assert_eq!(
            physical_lba(0, P2_START_LBA, P2_END_LBA),
            Some(P2_START_LBA)
        );
        assert_eq!(
            physical_lba(P2_NR_SECTORS - 1, P2_START_LBA, P2_END_LBA),
            Some(P2_END_LBA - 1)
        );
        assert_eq!(physical_lba(P2_NR_SECTORS, P2_START_LBA, P2_END_LBA), None);
        assert_eq!(physical_lba(u64::MAX, 1, u64::MAX), None);
    }

    #[ktest]
    fn arms_writes_only_for_the_frozen_partition_two_range() {
        let allowed = |armed, geometry, offset, first, count| {
            partition_write_allowed(
                armed,
                geometry,
                P2_START_LBA..P2_END_LBA,
                offset,
                first,
                count,
            )
        };
        assert!(!allowed(false, true, P2_START_LBA, 0, 1));
        assert!(!allowed(true, false, P2_START_LBA, 0, 1));
        assert!(allowed(true, true, P2_START_LBA, 0, 1));
        assert!(allowed(true, true, P2_START_LBA, P2_NR_SECTORS - 1, 1));

        for (offset, first, count) in [
            (0, P2_START_LBA, 1),
            (P2_START_LBA - 1, 0, 1),
            (P2_START_LBA + 1, 0, 1),
            (P2_START_LBA, P2_NR_SECTORS, 1),
            (P2_START_LBA, P2_NR_SECTORS - 1, 2),
            (P2_START_LBA, u64::MAX, 2),
        ] {
            assert!(!allowed(true, true, offset, first, count));
        }
    }

    #[ktest]
    fn requires_the_entire_migrated_disk_layout() {
        let valid_entries = || MIGRATED_GPT_LAYOUT.into_iter().map(Some).enumerate();
        assert!(migrated_layout_matches(
            MIGRATED_DISK_NR_SECTORS,
            valid_entries()
        ));
        assert!(!migrated_layout_matches(
            MIGRATED_DISK_NR_SECTORS - 1,
            valid_entries()
        ));
        assert!(!migrated_layout_matches(
            MIGRATED_DISK_NR_SECTORS,
            valid_entries().skip(1)
        ));
        let wrong_entries = valid_entries().map(|(index, range)| {
            if index == 2 {
                (index, None)
            } else {
                (index, range)
            }
        });
        assert!(!migrated_layout_matches(
            MIGRATED_DISK_NR_SECTORS,
            wrong_entries
        ));
        assert!(!migrated_layout_matches(
            MIGRATED_DISK_NR_SECTORS,
            valid_entries().chain([(3, Some(1..2))]),
        ));
    }

    #[ktest]
    fn keeps_migrated_partition_writes_between_their_boundaries() {
        let end_of_p2 = MIGRATED_P2_END_LBA - P2_START_LBA;
        let p2 = |offset, first, count| {
            partition_write_allowed(
                true,
                true,
                P2_START_LBA..MIGRATED_P2_END_LBA,
                offset,
                first,
                count,
            )
        };
        let p3 = |offset, first, count| {
            partition_write_allowed(
                true,
                true,
                MIGRATED_P2_END_LBA..MIGRATED_P3_END_LBA,
                offset,
                first,
                count,
            )
        };
        assert!(p2(P2_START_LBA, end_of_p2 - 1, 1));
        assert!(!p2(P2_START_LBA, end_of_p2 - 1, 2));
        assert!(!p2(MIGRATED_P2_END_LBA, 0, 1));
        assert!(p3(MIGRATED_P2_END_LBA, 0, 1));
        assert!(!p3(P2_END_LBA, 0, 1));
        assert!(!p3(MIGRATED_P2_END_LBA, 0, 0));
        assert!(!p3(MIGRATED_P2_END_LBA, u64::MAX, 1));
    }

    #[ktest]
    fn requires_the_exact_partition_two_geometry() {
        assert!(partition2_geometry_matches(P2_START_LBA, P2_NR_SECTORS));
        assert!(!partition2_geometry_matches(
            P2_START_LBA - 1,
            P2_NR_SECTORS
        ));
        assert!(!partition2_geometry_matches(
            P2_START_LBA,
            P2_NR_SECTORS - 1
        ));
    }

    #[ktest]
    fn bounds_pio_batches_at_the_standard_sdhci_request_size() {
        assert_eq!(PIO_TRANSFER_SECTORS, 1024);
        assert_eq!(pio_transfer_buffer_len(512), 512);
        assert_eq!(pio_transfer_buffer_len(4096), 4096);
        assert_eq!(pio_transfer_buffer_len(1024 * 1024), 512 * 1024);
    }
}

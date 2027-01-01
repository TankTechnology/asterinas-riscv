// SPDX-License-Identifier: MPL-2.0

use core::ops::Range;

use spin::Once;

use crate::{
    Error, Result,
    arch::boot::DEVICE_TREE,
    io::{IoMem, IoMemAllocatorBuilder, Sensitive},
    mm::{CachePolicy, Paddr},
};

const CACHE_LINE_SIZE: usize = 64;

// These addresses and the cache-line command contract come from ESWIN's U-Boot
// commit a69ce946b3787e7f24e876799cb3bd0c233d8a2d, file
// arch/riscv/cpu/eic770x/cache.c. This is an independent Rust implementation of
// that hardware interface; no source implementation is copied here.
const DIE0_DRAM_START: usize = 0x8000_0000;
const DIE0_DRAM_END: usize = 0x4_8000_0000;
const DIE0_CCACHE_CTRL_BASE: usize = 0x0201_0000;
const DIE0_CCACHE_CTRL_SIZE: usize = 0x0c;
const CCACHE_CONFIG_OFFSET: usize = 0x00;
const CCACHE_WAY_ENABLE_OFFSET: usize = 0x08;
const DIE0_L3_FLUSH_REGISTER: usize = 0x0201_0200;
const DIE0_UNCACHED_ALIAS_START: usize = 0xc0_0000_0000;
const DIE0_UNCACHED_ALIAS_END: usize = 0xc4_0000_0000;

/// Computes the target `WAY_ENABLE` index (`ways - 1`) for the SiFive Composable
/// L3 Cache (`sifive,ccache1`) when fewer than all hardware ways are enabled.
const fn target_ccache_way_enable(config: u32, current_way_enable: u32) -> Option<u32> {
    let ways = (config >> 8) & 0xff;
    if ways == 0 {
        return None;
    }
    let max_way_index = ways - 1;
    if current_way_enable < max_way_index {
        Some(max_way_index)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UncachedDmaPath {
    PageBased,
    PlatformAlias,
}

pub(super) const fn select_uncached_dma_path(
    has_svpbmt: bool,
    has_platform_alias: bool,
) -> Option<UncachedDmaPath> {
    if has_svpbmt {
        Some(UncachedDmaPath::PageBased)
    } else if has_platform_alias {
        Some(UncachedDmaPath::PlatformAlias)
    } else {
        None
    }
}

// SiFive Composable Cache `FLUSH64` (`0x0201_0200`) is a stateless 64-bit
// write-only command register: each aligned 64-bit store atomically enqueues
// one cache-line flush in hardware. Accessing it lock-free matches Linux's
// `sifive_ccache_flush_range()` and avoids both same-CPU IRQ/softirq
// self-deadlocks (e.g., DWMAC DMA sync interrupting DC8200 framebuffer clean)
// and multi-millisecond preemption stalls across all cores.
static L3_FLUSH_REGISTER: Once<IoMem<Sensitive>> = Once::new();

/// Returns whether one device-tree `compatible` string identifies an ESWIN
/// EIC7700 SoC.
///
/// This is the predicate behind the sole gate that decides whether the
/// EIC7700-specific L3 cache flush register is reserved. It is kept as a pure
/// function so that the isolation behavior (non-EIC7700 boards must not touch
/// the register) can be unit-tested without a device tree.
fn is_eic7700_compatible(compatible: &str) -> bool {
    compatible == "eswin,eic7700"
}

pub(super) fn init(io_mem_builder: &IoMemAllocatorBuilder) {
    let is_eic7700 = DEVICE_TREE
        .get()
        .unwrap()
        .root()
        .compatible()
        .all()
        .any(is_eic7700_compatible);
    if !is_eic7700 {
        return;
    }

    let ccache_ctrl = io_mem_builder.reserve(
        DIE0_CCACHE_CTRL_BASE..DIE0_CCACHE_CTRL_BASE + DIE0_CCACHE_CTRL_SIZE,
        CachePolicy::Uncacheable,
    );
    // SAFETY: `DIE0_CCACHE_CTRL_BASE..+0x0c` maps the documented SiFive
    // Composable Cache `CONFIG` (`+0x00`) and `WAY_ENABLE` (`+0x08`) 32-bit
    // registers on EIC7700. Raising `WAY_ENABLE` to `ways - 1` matches Linux's
    // `sifive_ccache` initialization so all 16 L3 ways (4 MiB) are active.
    let (config, way_before, way_after) = unsafe {
        let cfg: u32 = ccache_ctrl.read_once(CCACHE_CONFIG_OFFSET);
        let before: u32 = ccache_ctrl.read_once(CCACHE_WAY_ENABLE_OFFSET);
        if let Some(target) = target_ccache_way_enable(cfg, before) {
            ccache_ctrl.write_once(CCACHE_WAY_ENABLE_OFFSET, &target);
            crate::arch::device::io_mem::fence();
        }
        let after: u32 = ccache_ctrl.read_once(CCACHE_WAY_ENABLE_OFFSET);
        (cfg, before, after)
    };

    let flush_register = io_mem_builder.reserve(
        DIE0_L3_FLUSH_REGISTER..DIE0_L3_FLUSH_REGISTER + size_of::<u64>(),
        CachePolicy::Uncacheable,
    );
    L3_FLUSH_REGISTER.call_once(|| flush_register);
    crate::info!(
        "EIC7700 L3 cache flush registered (ccache config={:#010x}, way_enable {}->{})",
        config,
        way_before,
        way_after
    );
}

pub(super) fn sync_to_device(range: Range<Paddr>) -> Result<()> {
    let lines = checked_cache_line_range(range).ok_or(Error::InvalidArgs)?;
    let flush_register = L3_FLUSH_REGISTER.get().ok_or(Error::AccessDenied)?;

    // Order all prior cacheable DRAM stores before submitting flush commands to
    // the SiFive ccache MMIO aperture (PMA Strongly-Ordered I/O preserves
    // store order across consecutive `FLUSH64` writes, matching Linux's
    // `drivers/cache/sifive_ccache.c:ccache_flush64_range`).
    crate::arch::device::io_mem::fence();
    for line in lines.step_by(CACHE_LINE_SIZE) {
        // SAFETY: Initialization reserves the documented 64-bit EIC7700 L3 flush
        // register. Each submitted value is a checked, aligned Die 0 DRAM address.
        unsafe { flush_register.write_once(0, &(line as u64)) };
    }
    crate::arch::device::io_mem::fence();

    Ok(())
}

pub(super) fn sync_rect_to_device(
    first_row_start: Paddr,
    pitch: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<()> {
    if rows == 0 || row_bytes == 0 || row_bytes > pitch {
        return Err(Error::InvalidArgs);
    }
    let last_row_offset = rows
        .checked_sub(1)
        .and_then(|r| r.checked_mul(pitch))
        .ok_or(Error::InvalidArgs)?;
    let last_row_start = first_row_start
        .checked_add(last_row_offset)
        .ok_or(Error::InvalidArgs)?;
    let last_row_end = last_row_start
        .checked_add(row_bytes)
        .ok_or(Error::InvalidArgs)?;
    // Validate that the entire span from first row to last row lies within Die 0 DRAM.
    let _ = checked_cache_line_range(first_row_start..last_row_end).ok_or(Error::InvalidArgs)?;

    let flush_register = L3_FLUSH_REGISTER.get().ok_or(Error::AccessDenied)?;
    crate::arch::device::io_mem::fence();
    for row_idx in 0..rows {
        let row_addr = first_row_start + row_idx * pitch;
        let line_start = row_addr & !(CACHE_LINE_SIZE - 1);
        let line_end = (row_addr + row_bytes + (CACHE_LINE_SIZE - 1)) & !(CACHE_LINE_SIZE - 1);
        for line in (line_start..line_end).step_by(CACHE_LINE_SIZE) {
            // SAFETY: Every row lies within the validated `[first_row_start, last_row_end)`
            // Die 0 DRAM interval, and `line` is 64-byte aligned.
            unsafe { flush_register.write_once(0, &(line as u64)) };
        }
    }
    crate::arch::device::io_mem::fence();

    Ok(())
}

pub(super) fn has_uncached_dram_alias() -> bool {
    L3_FLUSH_REGISTER.get().is_some()
}

pub(super) fn uncached_alias_range(range: Range<Paddr>) -> Option<Range<Paddr>> {
    if range.start >= range.end || range.start < DIE0_DRAM_START || range.end > DIE0_DRAM_END {
        return None;
    }
    let start = DIE0_UNCACHED_ALIAS_START.checked_add(range.start - DIE0_DRAM_START)?;
    let end = DIE0_UNCACHED_ALIAS_START.checked_add(range.end - DIE0_DRAM_START)?;
    (end <= DIE0_UNCACHED_ALIAS_END).then_some(start..end)
}

fn checked_cache_line_range(range: Range<Paddr>) -> Option<Range<Paddr>> {
    if range.start >= range.end || range.start < DIE0_DRAM_START || range.end > DIE0_DRAM_END {
        return None;
    }

    let start = range.start & !(CACHE_LINE_SIZE - 1);
    let end = range.end.checked_add(CACHE_LINE_SIZE - 1)? & !(CACHE_LINE_SIZE - 1);
    (end <= DIE0_DRAM_END).then_some(start..end)
}

#[cfg(ktest)]
mod tests {
    use super::{
        DIE0_DRAM_END, DIE0_DRAM_START, UncachedDmaPath, checked_cache_line_range,
        is_eic7700_compatible, select_uncached_dma_path, target_ccache_way_enable,
        uncached_alias_range,
    };
    use crate::prelude::ktest;

    #[ktest]
    fn computes_full_16_way_ccache_enable_index() {
        // Megrez live hardware CONFIG = 0x060a1004 (4 banks, 16 ways, 1024 sets, 64B blocks).
        assert_eq!(target_ccache_way_enable(0x060a_1004, 0), Some(15));
        assert_eq!(target_ccache_way_enable(0x060a_1004, 1), Some(15));
        assert_eq!(target_ccache_way_enable(0x060a_1004, 15), None);
        assert_eq!(target_ccache_way_enable(0, 0), None);
    }

    #[ktest]
    fn detects_eic7700_from_root_compatible() {
        assert!(is_eic7700_compatible("eswin,eic7700"));
    }

    #[ktest]
    fn rejects_non_eic7700_platforms() {
        // QEMU virt and SiFive board root compatibles must not trigger the
        // EIC7700 L3 flush register reservation.
        assert!(!is_eic7700_compatible("riscv-virtio"));
        assert!(!is_eic7700_compatible("sifive,hifive-unleashed-a00"));
        assert!(!is_eic7700_compatible("eswin,eic7700-prefix"));
        assert!(!is_eic7700_compatible("eswin,eic7701"));
    }

    #[ktest]
    fn aligns_flush_range_outward_to_64_bytes() {
        assert_eq!(
            checked_cache_line_range(DIE0_DRAM_START + 1..DIE0_DRAM_START + 65),
            Some(DIE0_DRAM_START..DIE0_DRAM_START + 128)
        );
    }

    #[ktest]
    fn accepts_die0_framebuffer_range() {
        assert_eq!(
            checked_cache_line_range(0xfd80_0000..0xfe00_0000),
            Some(0xfd80_0000..0xfe00_0000)
        );
    }

    #[ktest]
    fn rejects_ranges_outside_die0_dram() {
        assert!(checked_cache_line_range(0x0201_0200..0x0201_0240).is_none());
        assert!(checked_cache_line_range(DIE0_DRAM_END - 32..DIE0_DRAM_END + 1).is_none());
    }

    #[ktest]
    fn rejects_empty_reversed_and_overflowing_ranges() {
        assert!(checked_cache_line_range(DIE0_DRAM_START..DIE0_DRAM_START).is_none());
        let reversed = core::ops::Range {
            start: DIE0_DRAM_START + 64,
            end: DIE0_DRAM_START,
        };
        assert!(checked_cache_line_range(reversed).is_none());
        assert!(checked_cache_line_range(usize::MAX - 31..usize::MAX).is_none());
    }

    #[ktest]
    fn selects_one_real_uncached_dma_path_or_fails_closed() {
        assert_eq!(
            select_uncached_dma_path(true, false),
            Some(UncachedDmaPath::PageBased)
        );
        assert_eq!(
            select_uncached_dma_path(false, true),
            Some(UncachedDmaPath::PlatformAlias)
        );
        assert_eq!(select_uncached_dma_path(false, false), None);
    }

    #[ktest]
    fn maps_die0_dram_into_the_hardware_uncached_alias() {
        assert_eq!(
            uncached_alias_range(0x2_a082_a000..0x2_a082_b000),
            Some(0xc2_2082_a000..0xc2_2082_b000)
        );
        assert_eq!(
            uncached_alias_range(DIE0_DRAM_START..DIE0_DRAM_START + 0x1000),
            Some(0xc0_0000_0000..0xc0_0000_1000)
        );
        assert_eq!(
            uncached_alias_range(DIE0_DRAM_END - 0x1000..DIE0_DRAM_END),
            Some(0xc3_ffff_f000..0xc4_0000_0000)
        );
    }

    #[ktest]
    fn rejects_non_dram_and_empty_uncached_alias_ranges() {
        assert!(uncached_alias_range(0x1000..0x2000).is_none());
        assert!(uncached_alias_range(DIE0_DRAM_START..DIE0_DRAM_START).is_none());
        assert!(uncached_alias_range(DIE0_DRAM_END..DIE0_DRAM_END + 0x1000).is_none());
    }
}

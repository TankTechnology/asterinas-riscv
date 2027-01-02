// SPDX-License-Identifier: MPL-2.0

//! Direct Memory Access (DMA).
//!
//! This module provides [`DmaCoherent`] and [`DmaStream`] abstractions for
//! managing DMA memory regions with different remapping, caching and
//! synchronization requirements.
//!
//! # Usage in IRQs
//!
//! Creating DMA objects (via `alloc`, `alloc_uninit`, or `map` constructors)
//! requires IRQs to be enabled, to avoid deadlocks during cross-CPU TLB
//! flushes. Note that it means DMA objects cannot be created from (hard)
//! interrupt context.
//!
//! Other operations on DMA objects may still be performed in any context,
//! even with IRQs disabled. For example, it is valid to drop a [`DmaStream`]
//! from an IRQ handler after the device has finished processing it.

#[cfg(target_arch = "riscv64")]
use core::ops::Range;

#[cfg(target_arch = "riscv64")]
use crate::{Error, io::IoMem, mm::Paddr};

#[cfg(ktest)]
mod test;

mod dma_coherent;
mod dma_stream;
mod dma_window;
mod uncached_view;
#[cfg(target_arch = "riscv64")]
mod usb_kernel_op;
mod util;

pub use dma_coherent::DmaCoherent;
pub use dma_stream::{DmaDirection, DmaStream, FromAndToDevice, FromDevice, ToDevice};
pub use dma_window::DmaWindow;
pub use uncached_view::{UncachedView, sync_segment_rect_to_device, sync_segment_to_device};
#[cfg(target_arch = "riscv64")]
pub use usb_kernel_op::UsbKernelOp;

/// Cleans an EIC7700 Die 0 DRAM range written through a cacheable CPU mapping.
///
/// The caller must keep the contiguous backing allocated until the device is
/// finished reading it. This does not provide a DMA mapping or synchronize
/// concurrent CPU writes with the device.
#[cfg(target_arch = "riscv64")]
pub fn sync_eic7700_dram_to_device(physical_range: Range<Paddr>) -> Result<(), Error> {
    crate::arch::mm::sync_eic7700_dram_to_device(physical_range)
}

/// Cleans a 2D strided rectangle of EIC7700 Die 0 DRAM in one batched L3 flush.
#[cfg(target_arch = "riscv64")]
pub fn sync_eic7700_dram_rect_to_device(
    first_row_start: Paddr,
    pitch: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<(), Error> {
    crate::arch::mm::sync_eic7700_dram_rect_to_device(first_row_start, pitch, row_bytes, rows)
}

/// Maps an already-cleaned EIC7700 Die 0 DRAM range through the hardware
/// non-cacheable DRAM alias (`0xc0_0000_0000..0xc4_0000_0000`).
///
/// Returns `Ok(None)` when the running platform does not expose the EIC7700
/// uncached DRAM alias. The caller must keep the backing DRAM frames pinned
/// until all mappings derived from the returned [`IoMem`] are dropped.
#[cfg(target_arch = "riscv64")]
pub fn map_eic7700_uncached_dram_alias(
    physical_range: Range<Paddr>,
) -> Result<Option<IoMem>, Error> {
    crate::arch::mm::map_eic7700_uncached_dram_alias(physical_range)
}

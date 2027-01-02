// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic DMA-BUF & DMA-Heap core abstractions for zero-copy
//! cross-accelerator buffer sharing.
//!
//! This crate lives in Asterinas Layer 4 (`kernel/core/comps/`) with zero
//! board-specific or driver-specific dependencies:
//! - Any memory producer (DMA-Heap, DRM GEM/PRIME, PowerVR PMR, VPU, NPU, DSP,
//!   G2D, camera ISP) implements [`DmaBufBacking`] and wraps it in [`DmaBuf`].
//! - Any consumer imports `Arc<DmaBuf>` without knowing the producer's concrete
//!   type, eliminating `N x M` cross-driver coupling.
//! - Each [`DmaBuf`] carries an embedded [`aster_sync::DmaResv`] reservation
//!   for implicit and explicit cross-hardware synchronization.
//! - SoC-specific cache maintenance and uncached DRAM aliases plug in cleanly
//!   via [`PlatformDmaOps`] without polluting this crate.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

mod backing;
mod coherency;
mod heap;

pub use self::{
    backing::{
        CachePolicy, DmaBuf, DmaBufBacking, DmaBufError, DmaBufMmapPlan, DmaDirection, PhysSegment,
    },
    coherency::{
        CoherencyAction, CoherencyState, CoherencyStats, CoherencyTracker, DmaAccess,
        GlobalCoherencySnapshot, global_coherency_snapshot,
    },
    heap::{
        ContiguousBacking, DmaHeap, PlatformDmaOps, SystemContiguousHeap, alloc_contiguous,
        alloc_contiguous_with_cache, find_heap, map_platform_uncached_frames,
        map_platform_uncached_segment, platform_dma_ops, register_default_contiguous_heap,
        register_heap, register_platform_dma_ops, sync_platform_frames, sync_platform_segment,
    },
};

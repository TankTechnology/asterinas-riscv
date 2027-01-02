// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic asynchronous synchronization primitives (`DmaFence`,
//! `FenceTimeline`, `DmaResv`) for cross-accelerator pipelines.
//!
//! This crate sits in Asterinas Layer 4 (`kernel/core/comps/`) so that core
//! subsystems, VFS adapters (`sync_file`, `dma-buf`), and concrete accelerator
//! drivers (GPU, NPU, VPU, DSP, G2D, DMA engines) share one unified
//! synchronization contract with zero cross-driver dependencies.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

mod fence;
mod resv;

pub use self::{
    fence::{DmaFence, FenceInfoSnapshot, FenceState, FenceTimeline, alloc_fence_context},
    resv::{DmaResv, DmaResvUsage},
};

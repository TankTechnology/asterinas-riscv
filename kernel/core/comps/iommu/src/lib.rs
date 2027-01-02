// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic multi-domain DMA address translation (`DmaDomain`),
//! RAII mapping lifetime enforcement (`DomainMapping`), and reusable IOVA
//! mapping cache (`DomainMappingCache`).
//!
//! This Layer 4 crate (`kernel/core/comps/iommu`) unifies x86 VT-d, ARM/RISC-V
//! SMMUv3, accelerator-private MMUs (such as PowerVR GPU MMU), and direct
//! physical window domains behind one safe-Rust contract:
//! - Enforces hardware addressing limits (such as 32-bit DMA masks) before
//!   hardware submission (F5).
//! - Couples every device mapping to [`aster_dmabuf::DmaBuf`]'s
//!   [`aster_dmabuf::CoherencyTracker`] so pure device-to-device zero-copy
//!   handoffs perform zero CPU cache flushes (F4).
//! - Enforces strict RAII teardown order on [`DomainMapping`] drop:
//!   wait attached fences -> `unmap_and_invalidate` -> release backing frames (F2).

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

mod cache;
mod domain;
mod mapping;
#[cfg(ktest)]
mod tests;

pub use self::{
    cache::{CacheStats, DomainMappingCache},
    domain::{
        DeviceAddrRange, DmaDomain, DmaDomainError, DomainCapabilities, DomainId, IdentityDomain,
        IovaAllocator, WindowDomain, X86VtdDomain,
    },
    mapping::DomainMapping,
};

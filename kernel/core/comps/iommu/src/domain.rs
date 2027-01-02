// SPDX-License-Identifier: MPL-2.0

//! Multi-domain DMA translation trait ([`DmaDomain`]), built-in direct/window
//! domains, and a deterministic page-aligned [`IovaAllocator`].

use alloc::{collections::BTreeMap, vec::Vec};
use core::fmt;

use aster_dmabuf::{DmaAccess, DmaBufError};
use ostd::{
    mm::{
        HasPaddr, PAGE_SIZE, Paddr, UFrame,
        dma::{IommuMappedFrame, has_iommu_remapping},
    },
    sync::Mutex,
};

/// Globally unique identifier for a DMA translation domain (IOMMU group,
/// SMMUv3 StreamID, GPU address space, or physical bypass/window).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DomainId(pub u32);

/// Hardware addressing and coherency capabilities of a [`DmaDomain`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainCapabilities {
    /// Whether buffers mapped into this domain must be physically contiguous.
    pub requires_contiguous: bool,
    /// Lowest physical/device address reachable by this domain (inclusive).
    pub min_device_addr: u64,
    /// Highest physical/device address reachable by this domain (inclusive).
    pub max_device_addr: u64,
    /// Whether the hardware master snoops CPU caches coherently.
    pub is_cache_coherent: bool,
    /// Whether the domain provides scatter-gather page-table translation
    /// (e.g. x86 VT-d, ARM SMMUv3, PowerVR GPU-MMU).
    pub supports_scatter_gather: bool,
}

/// Device-visible address range produced by mapping a buffer into a [`DmaDomain`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceAddrRange {
    pub iova: u64,
    pub len: usize,
}

/// Errors produced when attaching or translating a [`aster_dmabuf::DmaBuf`] in a [`DmaDomain`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaDomainError {
    /// Domain requires physically contiguous memory, but the buffer is scattered.
    NotContiguous,
    /// Buffer frame falls outside the domain's reachable address window (F5).
    AddressOutOfWindow { paddr: u64, min: u64, max: u64 },
    /// Domain does not support scatter-gather translation for non-contiguous buffers.
    ScatterGatherUnsupported,
    /// Domain's IOVA allocator ran out of address space.
    OutOfIova,
    /// Backend page-table or hardware programming failed.
    MappingFailed,
    /// Underlying [`aster_dmabuf::DmaBuf`] operation failed.
    Backing(DmaBufError),
}

impl From<DmaBufError> for DmaDomainError {
    fn from(err: DmaBufError) -> Self {
        Self::Backing(err)
    }
}

/// Architecture-agnostic DMA address-translation domain.
///
/// Implemented by x86 VT-d domains, ARM/RISC-V SMMUv3 StreamID domains,
/// accelerator-private MMUs (such as PowerVR GPU MMU), and zero-cost
/// [`IdentityDomain`] / [`WindowDomain`] adapters.
pub trait DmaDomain: Send + Sync + fmt::Debug + 'static {
    /// Returns the domain's unique identifier (used for coherency tracking).
    fn id(&self) -> DomainId;

    /// Returns a human-readable domain name for diagnostics.
    fn name(&self) -> &'static str;

    /// Returns the hardware capabilities and address bounds of this domain.
    fn capabilities(&self) -> DomainCapabilities;

    /// Maps `frames` belonging to `buf_id` into this domain's device address space.
    fn map_frames(
        &self,
        buf_id: u64,
        frames: &[UFrame],
        access: DmaAccess,
    ) -> Result<DeviceAddrRange, DmaDomainError>;

    /// Unmaps `range` and completes all required hardware IOTLB/MMU invalidations
    /// before returning so backing frames can be safely released afterwards.
    fn unmap_and_invalidate(&self, range: DeviceAddrRange);
}

/// Direct physical-address bypass domain (zero page-table overhead).
#[derive(Debug)]
pub struct IdentityDomain {
    id: DomainId,
    name: &'static str,
    is_cache_coherent: bool,
}

impl IdentityDomain {
    /// Creates an identity-mapped domain (full 64-bit physical reachability).
    pub const fn new(id: DomainId, name: &'static str, is_cache_coherent: bool) -> Self {
        Self {
            id,
            name,
            is_cache_coherent,
        }
    }
}

impl DmaDomain for IdentityDomain {
    fn id(&self) -> DomainId {
        self.id
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn capabilities(&self) -> DomainCapabilities {
        DomainCapabilities {
            requires_contiguous: true,
            min_device_addr: 0,
            max_device_addr: u64::MAX,
            is_cache_coherent: self.is_cache_coherent,
            supports_scatter_gather: false,
        }
    }

    fn map_frames(
        &self,
        _buf_id: u64,
        frames: &[UFrame],
        _access: DmaAccess,
    ) -> Result<DeviceAddrRange, DmaDomainError> {
        let base = verify_contiguous_frames(frames)?;
        Ok(DeviceAddrRange {
            iova: base as u64,
            len: frames.len() * PAGE_SIZE,
        })
    }

    fn unmap_and_invalidate(&self, _range: DeviceAddrRange) {}
}

/// Direct physical domain constrained to a hardware address window
/// (for example EIC7700X Die-0 32-bit DRAM `0x8000_0000..=0xFFFF_FFFF`).
#[derive(Debug)]
pub struct WindowDomain {
    id: DomainId,
    name: &'static str,
    min_addr: u64,
    max_addr: u64,
    is_cache_coherent: bool,
}

impl WindowDomain {
    /// Creates a contiguous physical window domain with inclusive `[min_addr, max_addr]` bounds.
    pub const fn new(
        id: DomainId,
        name: &'static str,
        min_addr: u64,
        max_addr: u64,
        is_cache_coherent: bool,
    ) -> Self {
        Self {
            id,
            name,
            min_addr,
            max_addr,
            is_cache_coherent,
        }
    }
}

impl DmaDomain for WindowDomain {
    fn id(&self) -> DomainId {
        self.id
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn capabilities(&self) -> DomainCapabilities {
        DomainCapabilities {
            requires_contiguous: true,
            min_device_addr: self.min_addr,
            max_device_addr: self.max_addr,
            is_cache_coherent: self.is_cache_coherent,
            supports_scatter_gather: false,
        }
    }

    fn map_frames(
        &self,
        _buf_id: u64,
        frames: &[UFrame],
        _access: DmaAccess,
    ) -> Result<DeviceAddrRange, DmaDomainError> {
        let base = verify_contiguous_frames(frames)?;
        let len = frames.len() * PAGE_SIZE;
        let start = base as u64;
        let end = start
            .checked_add(len as u64)
            .and_then(|e| e.checked_sub(1))
            .ok_or(DmaDomainError::AddressOutOfWindow {
                paddr: start,
                min: self.min_addr,
                max: self.max_addr,
            })?;
        if start < self.min_addr || end > self.max_addr {
            return Err(DmaDomainError::AddressOutOfWindow {
                paddr: start,
                min: self.min_addr,
                max: self.max_addr,
            });
        }
        Ok(DeviceAddrRange { iova: start, len })
    }

    fn unmap_and_invalidate(&self, _range: DeviceAddrRange) {}
}

/// Checks that `frames` is non-empty and physically contiguous, returning its base address.
pub(crate) fn verify_contiguous_frames(frames: &[UFrame]) -> Result<Paddr, DmaDomainError> {
    let first = frames.first().ok_or(DmaDomainError::NotContiguous)?;
    let base = first.paddr();
    for (idx, frame) in frames.iter().enumerate() {
        if frame.paddr() != base + idx * PAGE_SIZE {
            return Err(DmaDomainError::NotContiguous);
        }
    }
    Ok(base)
}

/// Deterministic page-aligned IOVA range allocator with free-list coalescing
/// for IOMMU/SMMUv3/GPU-MMU domains.
#[derive(Debug)]
pub struct IovaAllocator {
    free_ranges: Mutex<Vec<(u64, u64)>>,
}

impl IovaAllocator {
    /// Creates an allocator managing the half-open page-aligned range `[start, end)`.
    pub fn new(start: u64, end: u64) -> Self {
        let mut ranges = Vec::new();
        if start < end {
            ranges.push((start, end - start));
        }
        Self {
            free_ranges: Mutex::new(ranges),
        }
    }

    /// Allocates a page-aligned IOVA span of `size` bytes.
    pub fn alloc(&self, size: usize) -> Result<u64, DmaDomainError> {
        let aligned = (size.div_ceil(PAGE_SIZE) * PAGE_SIZE) as u64;
        if aligned == 0 {
            return Err(DmaDomainError::OutOfIova);
        }
        let mut free = self.free_ranges.lock();
        for idx in 0..free.len() {
            let (start, len) = free[idx];
            if len >= aligned {
                if len == aligned {
                    free.remove(idx);
                } else {
                    free[idx] = (start + aligned, len - aligned);
                }
                return Ok(start);
            }
        }
        Err(DmaDomainError::OutOfIova)
    }

    /// Frees a previously allocated IOVA span and coalesces adjacent free runs.
    pub fn free(&self, start: u64, size: usize) {
        let aligned = (size.div_ceil(PAGE_SIZE) * PAGE_SIZE) as u64;
        if aligned == 0 {
            return;
        }
        let mut free = self.free_ranges.lock();
        free.push((start, aligned));
        free.sort_unstable_by_key(|&(s, _)| s);
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(free.len());
        for (s, l) in free.drain(..) {
            if let Some(last) = merged.last_mut()
                && last.0.saturating_add(last.1) == s
            {
                last.1 = last.1.saturating_add(l);
                continue;
            }
            merged.push((s, l));
        }
        *free = merged;
    }
}

/// Hardware Intel VT-d DMA-remapping [`DmaDomain`] backed by OSTD's
/// frame-capability-bound [`IommuMappedFrame`].
///
/// Allocates scatter-gather IOVAs from a high 39-bit window (`256 GiB..508 GiB`)
/// disjoint from OSTD's identity-mapped `DmaCoherent`/`DmaStream` addresses so
/// multi-domain scatter-gather `DmaBuf` attachments coexist cleanly with legacy
/// PCI DMA streams.
#[derive(Debug)]
pub struct X86VtdDomain {
    id: DomainId,
    name: &'static str,
    allocator: IovaAllocator,
    active: Mutex<BTreeMap<u64, Vec<IommuMappedFrame>>>,
}

impl X86VtdDomain {
    /// Start of the 39-bit VT-d dynamic scatter-gather IOVA window (256 GiB).
    pub const IOVA_WINDOW_START: u64 = 0x0000_0040_0000_0000;
    /// Exclusive end of the 39-bit VT-d dynamic scatter-gather IOVA window (508 GiB).
    pub const IOVA_WINDOW_END: u64 = 0x0000_007f_0000_0000;

    /// Returns `true` if OSTD initialized x86 VT-d DMA remapping.
    pub fn is_available() -> bool {
        has_iommu_remapping()
    }

    /// Creates a new [`X86VtdDomain`] managing the default 39-bit dynamic IOVA window.
    pub fn new(id: DomainId, name: &'static str) -> Self {
        Self::with_window(id, name, Self::IOVA_WINDOW_START, Self::IOVA_WINDOW_END)
    }

    /// Creates a new [`X86VtdDomain`] over a custom page-aligned `[start, end)` IOVA window.
    pub fn with_window(id: DomainId, name: &'static str, start: u64, end: u64) -> Self {
        Self {
            id,
            name,
            allocator: IovaAllocator::new(start, end),
            active: Mutex::new(BTreeMap::new()),
        }
    }
}

impl DmaDomain for X86VtdDomain {
    fn id(&self) -> DomainId {
        self.id
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn capabilities(&self) -> DomainCapabilities {
        DomainCapabilities {
            requires_contiguous: false,
            min_device_addr: Self::IOVA_WINDOW_START,
            max_device_addr: Self::IOVA_WINDOW_END - 1,
            is_cache_coherent: true,
            supports_scatter_gather: true,
        }
    }

    fn map_frames(
        &self,
        _buf_id: u64,
        frames: &[UFrame],
        _access: DmaAccess,
    ) -> Result<DeviceAddrRange, DmaDomainError> {
        if frames.is_empty() {
            return Err(DmaDomainError::NotContiguous);
        }
        if !has_iommu_remapping() {
            return Err(DmaDomainError::MappingFailed);
        }
        let len = frames.len() * PAGE_SIZE;
        let iova = self.allocator.alloc(len)?;
        let mut mapped = Vec::with_capacity(frames.len());
        for (idx, frame) in frames.iter().enumerate() {
            let page_iova = (iova as usize) + idx * PAGE_SIZE;
            match IommuMappedFrame::map(page_iova, frame.clone()) {
                Ok(entry) => mapped.push(entry),
                Err(_) => {
                    // Dropping `mapped` unmaps every previously installed page.
                    drop(mapped);
                    self.allocator.free(iova, len);
                    return Err(DmaDomainError::MappingFailed);
                }
            }
        }
        self.active.lock().insert(iova, mapped);
        Ok(DeviceAddrRange { iova, len })
    }

    fn unmap_and_invalidate(&self, range: DeviceAddrRange) {
        // Removing and dropping the `Vec<IommuMappedFrame>` invokes
        // `ostd::arch::iommu::unmap` on every page before releasing frames.
        let removed = self.active.lock().remove(&range.iova);
        drop(removed);
        self.allocator.free(range.iova, range.len);
    }
}

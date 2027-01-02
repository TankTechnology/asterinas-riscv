// SPDX-License-Identifier: MPL-2.0

//! RAII device mapping ([`DomainMapping`]) binding a [`DmaBuf`] to a [`DmaDomain`].

use alloc::{sync::Arc, vec::Vec};
use core::fmt;

use aster_dmabuf::{DmaAccess, DmaBuf};
use aster_sync::{DmaFence, DmaResvUsage};
use ostd::{mm::PAGE_SIZE, sync::Mutex};

use crate::{DeviceAddrRange, DmaDomain, DmaDomainError, domain::verify_contiguous_frames};

/// RAII handle representing one active mapping of a [`DmaBuf`] into a [`DmaDomain`].
///
/// Enforces the Framekernel heterogeneous DMA teardown invariant (F2):
/// 1. Any [`DmaFence`] attached to this mapping is waited on before unmapping.
/// 2. [`DmaDomain::unmap_and_invalidate`] completes hardware PTE teardown and
///    IOTLB invalidation before the backing [`Arc<DmaBuf>`] reference is dropped.
/// 3. Physical frames cannot be reclaimed while any hardware engine still holds
///    a translation or in-flight command referencing them.
pub struct DomainMapping {
    domain: Arc<dyn DmaDomain>,
    buf: Arc<DmaBuf>,
    range: DeviceAddrRange,
    access: DmaAccess,
    attached_fences: Mutex<Vec<Arc<DmaFence>>>,
}

impl fmt::Debug for DomainMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DomainMapping")
            .field("domain", &self.domain.name())
            .field("buf_id", &self.buf.id())
            .field("range", &self.range)
            .field("access", &self.access)
            .finish()
    }
}

impl DomainMapping {
    /// Validates domain constraints, transitions cache coherency ownership,
    /// and maps `buf` into `domain`.
    pub fn attach(
        domain: Arc<dyn DmaDomain>,
        buf: Arc<DmaBuf>,
        access: DmaAccess,
    ) -> Result<Self, DmaDomainError> {
        let caps = domain.capabilities();
        let (frames, paddrs) = buf.export_frames()?;
        if frames.is_empty() {
            return Err(DmaDomainError::NotContiguous);
        }

        // Enforce contiguity and scatter-gather constraints before programming hardware.
        if caps.requires_contiguous || !caps.supports_scatter_gather {
            let _ = verify_contiguous_frames(&frames)?;
        }

        // Enforce hardware physical address window bounds for direct-addressing
        // domains (F5: prevents silent 32-bit DMA truncation).
        if !caps.supports_scatter_gather {
            for &pa in &paddrs {
                let start = pa as u64;
                let end = start.checked_add(PAGE_SIZE as u64 - 1).ok_or(
                    DmaDomainError::AddressOutOfWindow {
                        paddr: start,
                        min: caps.min_device_addr,
                        max: caps.max_device_addr,
                    },
                )?;
                if start < caps.min_device_addr || end > caps.max_device_addr {
                    return Err(DmaDomainError::AddressOutOfWindow {
                        paddr: start,
                        min: caps.min_device_addr,
                        max: caps.max_device_addr,
                    });
                }
            }
        }

        // Transition buffer coherency state for this device domain (F4: skips
        // CPU L3 flushes on coherent masters, uncached buffers, and pure
        // device-to-device zero-copy handoffs).
        let _ = buf.prepare_for_device(domain.id().0, access, caps.is_cache_coherent);

        let range = domain.map_frames(buf.id(), &frames, access)?;

        Ok(Self {
            domain,
            buf,
            range,
            access,
            attached_fences: Mutex::new(Vec::new()),
        })
    }

    /// Returns the mapped device-visible IOVA / physical address range.
    pub const fn range(&self) -> DeviceAddrRange {
        self.range
    }

    /// Returns the mapped device base address.
    pub const fn iova(&self) -> u64 {
        self.range.iova
    }

    /// Returns the mapped length in bytes.
    pub const fn len(&self) -> usize {
        self.range.len
    }

    /// Returns `true` if the mapped length is zero.
    pub const fn is_empty(&self) -> bool {
        self.range.len == 0
    }

    /// Returns the underlying pinned [`DmaBuf`].
    pub fn buf(&self) -> &Arc<DmaBuf> {
        &self.buf
    }

    /// Returns the target [`DmaDomain`].
    pub fn domain(&self) -> &Arc<dyn DmaDomain> {
        &self.domain
    }

    /// Returns the access mode with which this mapping was created.
    pub const fn access(&self) -> DmaAccess {
        self.access
    }

    /// Attaches an in-flight hardware completion [`DmaFence`] both to the
    /// shared [`aster_sync::DmaResv`] and to this mapping's teardown barrier.
    pub fn attach_fence(&self, fence: Arc<DmaFence>) {
        let usage = if self.access.has_write() {
            DmaResvUsage::Write
        } else {
            DmaResvUsage::Read
        };
        self.buf.resv().add_fence(Arc::clone(&fence), usage);
        let mut list = self.attached_fences.lock();
        list.retain(|f| !f.is_signalled());
        if !fence.is_signalled() {
            list.push(fence);
        }
    }

    /// Re-validates coherency ownership before submitting another hardware job
    /// on an already-mapped cached [`DomainMapping`].
    pub fn prepare_submit(&self, access: DmaAccess) {
        let is_coherent = self.domain.capabilities().is_cache_coherent;
        let _ = self
            .buf
            .prepare_for_device(self.domain.id().0, access, is_coherent);
    }
}

impl Drop for DomainMapping {
    fn drop(&mut self) {
        // Step 1: Wait until all hardware jobs submitted through this mapping
        // have signalled completion before touching IOMMU/MMU page tables.
        let pending = core::mem::take(self.attached_fences.get_mut());
        for fence in pending {
            if !fence.is_signalled() {
                let _ = fence.wait();
            }
        }

        // Step 2: Tear down IOMMU/SMMU/GPU-MMU PTEs and complete hardware TLBI.
        self.domain.unmap_and_invalidate(self.range);

        // Step 3: `self.buf: Arc<DmaBuf>` drops automatically after this function
        // returns, guaranteeing physical frames are never freed while mapped.
    }
}

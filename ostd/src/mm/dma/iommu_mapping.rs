// SPDX-License-Identifier: MPL-2.0

//! Frame-capability-bound IOMMU page mapping primitive for Layer 4 `aster-iommu`.
//!
//! Encapsulates `ostd::arch::iommu::{map, unmap}` behind an RAII [`IommuMappedFrame`]
//! that requires an owned untyped [`UFrame`] as proof of memory safety and
//! guarantees `unmap(daddr)` executes *before* the backing frame's reference
//! count is released on drop.

#[cfg(target_arch = "x86_64")]
use crate::mm::HasPaddr;
use crate::{
    Error,
    mm::{Daddr, PAGE_SIZE, UFrame},
};

/// Returns `true` when the platform hardware IOMMU (for example Intel VT-d on
/// `x86_64`) has active DMA address remapping.
pub fn has_iommu_remapping() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        crate::arch::iommu::has_dma_remapping()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// An RAII hardware IOMMU single-page mapping pinned to an owned untyped [`UFrame`].
///
/// Dropping this handle unmaps `daddr` from the hardware IOMMU page table first
/// and only then drops `_frame`, making DMA use-after-free unrepresentable in
/// safe Rust.
#[derive(Debug)]
pub struct IommuMappedFrame {
    daddr: Daddr,
    _frame: UFrame,
}

impl IommuMappedFrame {
    /// Maps `frame` at page-aligned device IOVA `daddr` in the hardware IOMMU.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgs`] if `daddr` is not page-aligned, or
    /// [`Error::NotEnoughResources`] if hardware DMA remapping is unavailable
    /// or the IOMMU page table rejects the mapping.
    pub fn map(daddr: Daddr, frame: UFrame) -> Result<Self, Error> {
        if !daddr.is_multiple_of(PAGE_SIZE) {
            return Err(Error::InvalidArgs);
        }
        #[cfg(target_arch = "x86_64")]
        {
            let paddr = frame.paddr();
            // SAFETY: `frame` is an owned untyped `UFrame` whose physical page
            // remains pinned inside `Self::_frame` until `Drop` calls
            // `crate::arch::iommu::unmap(self.daddr)` first.
            unsafe { crate::arch::iommu::map(daddr, paddr) }
                .map_err(|_| Error::NotEnoughResources)?;
            Ok(Self {
                daddr,
                _frame: frame,
            })
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = (daddr, frame);
            Err(Error::NotEnoughResources)
        }
    }

    /// Returns the mapped device IOVA.
    pub fn daddr(&self) -> Daddr {
        self.daddr
    }
}

impl Drop for IommuMappedFrame {
    fn drop(&mut self) {
        #[cfg(target_arch = "x86_64")]
        {
            let _ = crate::arch::iommu::unmap(self.daddr);
        }
    }
}

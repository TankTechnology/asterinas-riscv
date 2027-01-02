// SPDX-License-Identifier: MPL-2.0

//! Per-open-file DMA-BUF IOVA pinning table for `/dev/es_vdec` / `/dev/hantrodec`.
//!
//! Imports buffers generically through [`crate::device::dmabuf::import_fd`]
//! with zero coupling to the NPU or any other producer driver, and attaches
//! them through [`aster_iommu::DomainMapping`] so Hantro VC8000D/VCMD
//! (`HANTRODEC_IOC_DMA_HEAP_GET_IOVA` / `PUT_IOVA`) automatically enforces
//! address-window validation (F5), ownership-driven coherency (F4), and
//! fence-before-release teardown (F2).

use alloc::{collections::BTreeMap, sync::Arc};

use aster_core::{device::dmabuf::import_fd, prelude::*};
use aster_dmabuf::DmaAccess;
use aster_iommu::{DmaDomain, DomainId, DomainMapping, WindowDomain};
use spin::Once;

/// EIC7700X Hantro VC8000D/VCMD 40-bit AXI DMA domain (`0x8000_0000..=0xFF_FFFF_FFFF`).
///
/// Unlike 32-bit-only masters (DC8000 / NPU E31), Hantro VC8000D uses 64-bit
/// `BASE_MSB`/`BASE_LSB` AXI addressing and directly accesses the 1.5 GiB
/// high-DRAM MMZ pool (`/dev/dma_heap/mmz_nid_0_part_{0,1}`) above 4 GiB.
const VPU_DOMAIN_ID: DomainId = DomainId(0x5650_5500);
const VPU_AXI_MIN_ADDR: u64 = 0x8000_0000;
const VPU_AXI_MAX_ADDR: u64 = 0x00ff_ffff_ffff;

static VPU_DMA_DOMAIN: Once<Arc<dyn DmaDomain>> = Once::new();

fn vpu_dma_domain() -> Arc<dyn DmaDomain> {
    Arc::clone(VPU_DMA_DOMAIN.call_once(|| {
        Arc::new(WindowDomain::new(
            VPU_DOMAIN_ID,
            "hantro-vc8000d-axi40",
            VPU_AXI_MIN_ADDR,
            VPU_AXI_MAX_ADDR,
            false,
        ))
    }))
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DmaBufCfg {
    pub(super) dmabuf_fd: i32,
    pub(super) _pad: u32,
    pub(super) iova: u64,
}

#[derive(Debug, Default)]
pub(super) struct VpuMemTable {
    pinned: BTreeMap<i32, DomainMapping>,
}

impl VpuMemTable {
    pub(super) fn get_iova(&mut self, dmabuf_fd: i32) -> Result<u64> {
        if let Some(existing) = self.pinned.get(&dmabuf_fd) {
            let domain = existing.domain();
            existing.buf().prepare_for_device(
                domain.id().0,
                DmaAccess::ReadWrite,
                domain.capabilities().is_cache_coherent,
            );
            return Ok(existing.iova());
        }

        let buf = import_fd(dmabuf_fd)?;
        let domain = vpu_dma_domain();
        let mapping = DomainMapping::attach(domain, buf, DmaAccess::ReadWrite).map_err(|err| {
            ostd::warn!(
                "ASTERINAS_VPU_MEM attach failed fd={} err={:?}",
                dmabuf_fd,
                err
            );
            errno!(EINVAL, "dma-buf cannot attach to VPU DMA domain")
        })?;
        let iova = mapping.iova();
        self.pinned.insert(dmabuf_fd, mapping);
        Ok(iova)
    }

    pub(super) fn put_iova(&mut self, dmabuf_fd: i32) -> Result<()> {
        let _ = self.pinned.remove(&dmabuf_fd);
        Ok(())
    }

    pub(super) fn clear(&mut self) {
        self.pinned.clear();
    }
}

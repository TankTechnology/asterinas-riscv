// SPDX-License-Identifier: MPL-2.0

//! Per-open-file DMA-BUF IOVA pinning table for `/dev/es_vdec` / `/dev/hantrodec`.
//!
//! Imports buffers generically through [`crate::device::dmabuf::import_fd`]
//! with zero coupling to the NPU or any other producer driver, and attaches
//! them through [`aster_iommu::DomainMapping`] so Hantro VC8000D/VCMD
//! (`HANTRODEC_IOC_DMA_HEAP_GET_IOVA` / `PUT_IOVA`) automatically enforces
//! address-window validation (F5), ownership-driven coherency (F4), and
//! fence-before-release teardown (F2).

use alloc::collections::BTreeMap;

use aster_core::{
    device::dmabuf::{default_system_domain, import_fd},
    prelude::*,
};
use aster_dmabuf::DmaAccess;
use aster_iommu::DomainMapping;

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
        let domain = default_system_domain();
        let mapping = DomainMapping::attach(domain, buf, DmaAccess::ReadWrite)
            .map_err(|_| errno!(EINVAL, "dma-buf cannot attach to VPU DMA domain"))?;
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

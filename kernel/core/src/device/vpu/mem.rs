// SPDX-License-Identifier: MPL-2.0

//! Per-open-file DMA-BUF IOVA pinning table for `/dev/es_vdec` / `/dev/hantrodec`.
//!
//! Imports buffers generically through [`crate::device::dmabuf::import_fd`]
//! with zero coupling to the NPU or any other producer driver, and translates
//! contiguous physical addresses for Hantro VC8000D/VCMD
//! (`HANTRODEC_IOC_DMA_HEAP_GET_IOVA` / `PUT_IOVA`).

use aster_dmabuf::DmaBuf;

use crate::{device::dmabuf::import_fd, prelude::*};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DmaBufCfg {
    pub(super) dmabuf_fd: i32,
    pub(super) _pad: u32,
    pub(super) iova: u64,
}

#[derive(Debug, Default)]
pub(super) struct VpuMemTable {
    pinned: BTreeMap<i32, Arc<DmaBuf>>,
}

impl VpuMemTable {
    pub(super) fn get_iova(&mut self, dmabuf_fd: i32) -> Result<u64> {
        if let Some(existing) = self.pinned.get(&dmabuf_fd) {
            existing.flush_cache();
            let paddr = existing
                .contiguous_paddr()
                .ok_or_else(|| errno!(EINVAL, "dma-buf is not physically contiguous"))?;
            return Ok(paddr as u64);
        }

        let buf = import_fd(dmabuf_fd)?;
        let paddr = buf
            .contiguous_paddr()
            .ok_or_else(|| errno!(EINVAL, "dma-buf is not physically contiguous"))?;
        buf.flush_cache();
        self.pinned.insert(dmabuf_fd, buf);
        Ok(paddr as u64)
    }

    pub(super) fn put_iova(&mut self, dmabuf_fd: i32) -> Result<()> {
        let _ = self.pinned.remove(&dmabuf_fd);
        Ok(())
    }

    pub(super) fn clear(&mut self) {
        self.pinned.clear();
    }
}

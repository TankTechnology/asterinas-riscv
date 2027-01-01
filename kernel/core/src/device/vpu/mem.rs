// SPDX-License-Identifier: MPL-2.0

//! Per-open-file DMA-BUF IOVA pinning table for `/dev/es_vdec` / `/dev/hantrodec`.
//!
//! Bridges ESWIN `libes_memory` (`/dev/dma_heap/mmz_nid_0_part_0`, `/dev/dma_heap/system`)
//! buffers into Hantro VC8000D/VCMD physical DMA addresses (`HANTRODEC_IOC_DMA_HEAP_GET_IOVA`
//! / `PUT_IOVA`).

use alloc::{collections::BTreeMap, sync::Arc};

use ostd::task::Task;

use crate::{device::npu::DmaHeapBuf, prelude::*};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DmaBufCfg {
    pub(super) dmabuf_fd: i32,
    pub(super) _pad: u32,
    pub(super) iova: u64,
}

#[derive(Debug, Default)]
pub(super) struct VpuMemTable {
    pinned: BTreeMap<i32, Arc<DmaHeapBuf>>,
}

impl VpuMemTable {
    pub(super) fn get_iova(&mut self, dmabuf_fd: i32) -> Result<u64> {
        if let Some(existing) = self.pinned.get(&dmabuf_fd) {
            existing.flush_cache();
            return Ok(existing.paddr() as u64);
        }

        let current_task = Task::current().ok_or_else(|| errno!(ESRCH))?;
        let thread_local = current_task
            .as_thread_local()
            .ok_or_else(|| errno!(ESRCH))?;
        let file_table = thread_local.borrow_file_table();
        let file_table_locked = file_table.read();
        let fd_num = dmabuf_fd
            .try_into()
            .map_err(|_| errno!(EBADF, "invalid dmabuf fd"))?;
        let file = file_table_locked
            .get_file(fd_num)
            .map_err(|_| errno!(EBADF, "dmabuf fd not found"))?;
        let heap_buf = crate::device::npu::lookup_dmabuf_file(&**file)
            .ok_or_else(|| errno!(EINVAL, "fd is not a DMA-Heap buffer"))?;

        heap_buf.flush_cache();
        let iova = heap_buf.paddr() as u64;
        self.pinned.insert(dmabuf_fd, heap_buf);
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

// SPDX-License-Identifier: MPL-2.0

//! EIC7700X platform DMA hooks (`PlatformDmaOps`), boot-reserved 1.5 GiB MMZ
//! contiguous heap pool, `/dev/dma_heap/mmz_nid_0_part_{0,1}`, and `/dev/mmz_vb`.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::ops::Range;

use aster_core::{
    device::{
        Device, DeviceType,
        dmabuf::{DMA_HEAP_MAJOR, import_fd, register_dma_heap_device},
        registry::char,
    },
    events::IoEvents,
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{PerOpenFileOps, StatusFlags},
        vfs::inode::FileOps,
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    util::ioctl::RawIoctl,
};
use aster_dmabuf::{
    ContiguousBacking, DmaBuf, DmaBufError, DmaDirection, DmaHeap, PlatformDmaOps,
    register_default_contiguous_heap, register_heap, register_platform_dma_ops,
};
use device_id::{DeviceId, MajorId, MinorId};
use ostd::{
    io::IoMem,
    mm::{FrameAllocOptions, HasSize, PAGE_SIZE, Paddr, USegment, VmReader, VmWriter},
    sync::Mutex,
};
use spin::Once;

const DIE0_DRAM_START: Paddr = 0x8000_0000;
const DIE0_DRAM_END: Paddr = 0x1_0000_0000;
const NPU_SPRAM_USABLE_SIZE: u64 = 0x0040_0000; // 4 MiB fallback for SRAM fd query

// ---------------------------------------------------------------------------
// EIC7700X PlatformDmaOps (Die-0 DRAM preference, L3 cache clean, uncached alias)
// ---------------------------------------------------------------------------

struct Eic7700DmaOps;

impl PlatformDmaOps for Eic7700DmaOps {
    fn preferred_dram_range(&self) -> Option<Range<Paddr>> {
        Some(DIE0_DRAM_START..DIE0_DRAM_END)
    }

    fn sync_dram_range(&self, range: Range<Paddr>, _dir: DmaDirection) {
        #[cfg(target_arch = "riscv64")]
        {
            let _ = ostd::mm::dma::sync_eic7700_dram_to_device(range);
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            let _ = range;
        }
    }

    fn map_uncached_alias(&self, range: Range<Paddr>) -> Option<IoMem> {
        #[cfg(target_arch = "riscv64")]
        {
            ostd::mm::dma::map_eic7700_uncached_dram_alias(range)
                .ok()
                .flatten()
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            let _ = range;
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Boot-reserved 1.5 GiB Contiguous MMZ Pool (mirrors Linux `eswin-mmz`)
// ---------------------------------------------------------------------------

struct MmzChunk {
    segment: USegment,
    free_ranges: Vec<(usize, usize)>,
}

struct MmzPool {
    chunks: Vec<MmzChunk>,
}

impl MmzPool {
    fn init_boot_pool() -> Self {
        let mut chunks = Vec::new();
        // Reserve up to 1.5 GiB in 512 MiB contiguous chunks (unzeroed -> <1 ms at boot).
        let target_chunk = 512 * 1024 * 1024;
        for _ in 0..3 {
            let nframes = target_chunk / PAGE_SIZE;
            if let Ok(seg) = FrameAllocOptions::new()
                .zeroed(false)
                .alloc_segment(nframes)
            {
                let useg: USegment = seg.into();
                let sz = useg.size();
                chunks.push(MmzChunk {
                    segment: useg,
                    free_ranges: vec![(0, sz)],
                });
            }
        }
        let total_mb: usize = chunks
            .iter()
            .map(|c| c.segment.size() / (1024 * 1024))
            .sum();
        ostd::info!(
            "ASTERINAS_EIC7700_MMZ_POOL status=ready chunks={} total_mib={}",
            chunks.len(),
            total_mb,
        );
        Self { chunks }
    }

    fn alloc(&mut self, size: usize) -> Option<(usize, usize, USegment)> {
        let aligned = size.div_ceil(PAGE_SIZE) * PAGE_SIZE;
        for (chunk_idx, chunk) in self.chunks.iter_mut().enumerate() {
            for i in 0..chunk.free_ranges.len() {
                let (start, len) = chunk.free_ranges[i];
                if len >= aligned {
                    if len == aligned {
                        chunk.free_ranges.remove(i);
                    } else {
                        chunk.free_ranges[i] = (start + aligned, len - aligned);
                    }
                    let slice = chunk.segment.slice(&(start..start + aligned));
                    return Some((chunk_idx, start, slice));
                }
            }
        }
        None
    }

    fn free(&mut self, chunk_idx: usize, offset: usize, size: usize) {
        let Some(chunk) = self.chunks.get_mut(chunk_idx) else {
            return;
        };
        let pos = chunk
            .free_ranges
            .partition_point(|&(start, _)| start < offset);
        chunk.free_ranges.insert(pos, (offset, size));
        // Coalesce with next
        if pos + 1 < chunk.free_ranges.len() {
            let (s0, l0) = chunk.free_ranges[pos];
            let (s1, l1) = chunk.free_ranges[pos + 1];
            if s0 + l0 == s1 {
                chunk.free_ranges[pos] = (s0, l0 + l1);
                chunk.free_ranges.remove(pos + 1);
            }
        }
        // Coalesce with previous
        if pos > 0 {
            let (s0, l0) = chunk.free_ranges[pos - 1];
            let (s1, l1) = chunk.free_ranges[pos];
            if s0 + l0 == s1 {
                chunk.free_ranges[pos - 1] = (s0, l0 + l1);
                chunk.free_ranges.remove(pos);
            }
        }
    }
}

static MMZ_POOL: Once<Mutex<MmzPool>> = Once::new();

#[derive(Debug)]
struct Eic7700MmzHeap {
    heap_name: &'static str,
}

impl DmaHeap for Eic7700MmzHeap {
    fn name(&self) -> &'static str {
        self.heap_name
    }

    fn alloc(&self, size: usize, uncached: bool) -> core::result::Result<Arc<DmaBuf>, DmaBufError> {
        if size == 0 || size > 512 * 1024 * 1024 {
            return Err(DmaBufError::InvalidArgument);
        }
        let nframes = size.div_ceil(PAGE_SIZE);
        let aligned_size = nframes * PAGE_SIZE;

        // Prefer the boot-reserved contiguous MMZ pool for >256 KiB buffers so
        // 25+ model weight allocations (including the 266 MiB Qwen2 LM head)
        // succeed deterministically without buddy fragmentation.
        let (segment, on_drop): (USegment, Option<Box<dyn FnOnce() + Send>>) = if aligned_size
            > 256 * 1024
            && let Some(pool) = MMZ_POOL.get()
            && let Some((chunk_idx, offset, segment)) = pool.lock().alloc(aligned_size)
        {
            let release: Box<dyn FnOnce() + Send> = Box::new(move || {
                if let Some(pool) = MMZ_POOL.get() {
                    pool.lock().free(chunk_idx, offset, aligned_size);
                }
            });
            (segment, Some(release))
        } else if aligned_size <= 4 * 1024 * 1024 {
            let seg: USegment = FrameAllocOptions::new()
                .alloc_segment_in(nframes, DIE0_DRAM_START..DIE0_DRAM_END)
                .or_else(|_| FrameAllocOptions::new().alloc_segment(nframes))
                .map_err(|_| DmaBufError::OutOfMemory)?
                .into();
            (seg, None)
        } else {
            let seg: USegment = FrameAllocOptions::new()
                .alloc_segment(nframes)
                .map_err(|_| DmaBufError::OutOfMemory)?
                .into();
            (seg, None)
        };

        let backing =
            ContiguousBacking::from_segment("eswin-mmz-dmabuf", segment, uncached, on_drop);
        Ok(DmaBuf::new(backing))
    }
}

// ---------------------------------------------------------------------------
// ESWIN `/dev/mmz_vb` compatibility character device (`include/uapi/linux/mmz_vb.h`)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct MmzRetrieveMemNodeCmd {
    fd: i32,
    _pad0: u32,
    cpu_vaddr: u64,
    numa_node: u32,
    _pad1: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct MmzDmabufSizeCmd {
    fd: i32,
    _pad0: u32,
    size: u64,
}

// ESWIN `/dev/mmz_vb` ioctls (`include/uapi/linux/mmz_vb.h`).
// Note: ESWIN's header encodes the first three with `_IOR` (`0x80..`) even
// though userspace passes `req.fd` in and expects the kernel to populate fields.
const MMZ_VB_IOCTL_DMABUF_REFCOUNT: u32 = 0x8010_4d0c;
const MMZ_VB_IOCTL_RETRIEVE_MEM_NODE: u32 = 0x8018_4d0d;
const MMZ_VB_IOCTL_DMABUF_SIZE: u32 = 0x8010_4d0e;
const MMZ_VB_IOCTL_FLUSH_ALL: u32 = 0x4004_4d0f;

#[derive(Debug)]
struct MmzVbFile;

impl Pollable for MmzVbFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for MmzVbFile {
    fn read_at(
        &self,
        _offset: usize,
        _writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Ok(0)
    }

    fn write_at(
        &self,
        _offset: usize,
        reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Ok(reader.remain())
    }
}

impl PerOpenFileOps for MmzVbFile {
    fn check_seekable(&self) -> Result<()> {
        Err(errno!(ESPIPE))
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl(&self, _path: &aster_core::fs::vfs::path::Path, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            MMZ_VB_IOCTL_RETRIEVE_MEM_NODE => {
                let mut req: MmzRetrieveMemNodeCmd = raw_ioctl.read_arg()?;
                if let Ok(buf) = import_fd(req.fd) {
                    buf.flush_cache();
                }
                req.numa_node = 0;
                raw_ioctl.write_arg(&req)?;
                Ok(0)
            }
            MMZ_VB_IOCTL_DMABUF_SIZE => {
                let mut req: MmzDmabufSizeCmd = raw_ioctl.read_arg()?;
                req.size = import_fd(req.fd)
                    .map(|b| b.size() as u64)
                    .unwrap_or(NPU_SPRAM_USABLE_SIZE);
                raw_ioctl.write_arg(&req)?;
                Ok(0)
            }
            MMZ_VB_IOCTL_DMABUF_REFCOUNT => {
                let mut req: MmzDmabufSizeCmd = raw_ioctl.read_arg()?;
                req.size = 1;
                raw_ioctl.write_arg(&req)?;
                Ok(0)
            }
            MMZ_VB_IOCTL_FLUSH_ALL => Ok(0),
            other => {
                ostd::info!("ASTERINAS_MMZ_VB unhandled ioctl cmd={:#x}", other);
                Err(errno!(ENOTTY))
            }
        }
    }
}

#[derive(Debug)]
struct MmzVbDevice {
    id: DeviceId,
}

impl Device for MmzVbDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::new_world_rw("mmz_vb").ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(MmzVbFile))
    }
}

pub(crate) fn init_platform_dma_and_pools() {
    register_platform_dma_ops(Arc::new(Eic7700DmaOps));
    MMZ_POOL.call_once(|| Mutex::new(MmzPool::init_boot_pool()));

    let default_mmz = Arc::new(Eic7700MmzHeap {
        heap_name: "system",
    });
    register_default_contiguous_heap(Arc::clone(&default_mmz) as Arc<dyn DmaHeap>);
    register_heap(default_mmz);
    register_heap(Arc::new(Eic7700MmzHeap {
        heap_name: "mmz_nid_0_part_0",
    }));
    register_heap(Arc::new(Eic7700MmzHeap {
        heap_name: "mmz_nid_0_part_1",
    }));
}

pub(crate) fn register_eic7700_heap_devices() {
    let _ = register_dma_heap_device(
        1,
        "dma_heap/mmz_nid_0_part_0",
        Arc::new(Eic7700MmzHeap {
            heap_name: "mmz_nid_0_part_0",
        }),
    );
    let _ = register_dma_heap_device(
        2,
        "dma_heap/mmz_nid_0_part_1",
        Arc::new(Eic7700MmzHeap {
            heap_name: "mmz_nid_0_part_1",
        }),
    );
    let mmz_dev = Arc::new(MmzVbDevice {
        id: DeviceId::new(MajorId::new(DMA_HEAP_MAJOR), MinorId::new(3)),
    });
    let _ = char::register(mmz_dev);
    ostd::info!(
        "ASTERINAS_EIC7700_DMA_HEAP status=registered nodes=/dev/dma_heap/{{system,mmz_nid_0_part_0,mmz_nid_0_part_1}},/dev/mmz_vb"
    );
}

// SPDX-License-Identifier: MPL-2.0

//! DMA-BUF heap (`/dev/dma_heap/mmz_nid_0_part_0`, `/dev/dma_heap/system`) and
//! NPU SPRAM mmap fd (`ES_NPU_IOCTL_GET_SRAM_FD`) for ESWIN `libes_memory` and
//! `libedla_runtime`.

use core::fmt;

use device_id::{DeviceId, MajorId, MinorId};
use ostd::{
    io::IoMem,
    mm::{FrameAllocOptions, HasPaddr, HasSize, PAGE_SIZE, USegment, VmIo, VmIoOnce},
    sync::Mutex,
};
use spin::Once;

use crate::{
    context::current_userspace,
    device::{Device, DeviceType, DevtmpfsNodeMeta, registry::char},
    events::IoEvents,
    fs::{
        file::{
            AccessMode, FileCommon, FileLike, Mappable, MappableObject, MappedObject,
            PerOpenFileOps, SeekFrom, StatusFlags,
            file_table::{FdFlags, FileTableInsert},
            mkmod,
        },
        pseudofs::AnonInodeFs,
        vfs::inode::FileOps,
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    util::ioctl::RawIoctl,
    vm::vmar::{FileMmapRequest, MapHandle},
};

const DMA_HEAP_MAJOR: u16 = 241;
const DIE0_DRAM_START: usize = 0x8000_0000;
const DIE0_DRAM_END: usize = 0x1_0000_0000;

// Linux UAPI `DMA_HEAP_IOCTL_ALLOC` (`_IOWR('H', 0x0, struct dma_heap_allocation_data)`)
const DMA_HEAP_IOCTL_ALLOC: u32 = 0xc018_4800;
// Linux UAPI `DMA_BUF_IOCTL_SYNC` (`_IOW('b', 0, struct dma_buf_sync)`)
const DMA_BUF_IOCTL_SYNC: u32 = 0x4008_6200;
// Linux UAPI `DMA_BUF_SET_NAME_A` / `DMA_BUF_SET_NAME_B` (`_IOW('b', 1, ...)`)
const DMA_BUF_SET_NAME_A: u32 = 0x4004_6201;
const DMA_BUF_SET_NAME_B: u32 = 0x4008_6201;

// ESWIN `/dev/mmz_vb` ioctls (`include/uapi/linux/mmz_vb.h`)
const MMZ_VB_IOCTL_DMABUF_REFCOUNT: u32 = 0x8010_4d0c;
const MMZ_VB_IOCTL_RETRIEVE_MEM_NODE: u32 = 0x8018_4d0d;
const MMZ_VB_IOCTL_DMABUF_SIZE: u32 = 0x8010_4d0e;
const MMZ_VB_IOCTL_FLUSH_ALL: u32 = 0x4004_4d0f;

pub(super) const NPU_SPRAM_USABLE_SIZE: u32 = 0x0040_0000; // 4 MiB (`spram-size = <0x400000>`)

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

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct DmaHeapAllocationData {
    len: u64,
    fd: u32,
    fd_flags: u32,
    heap_flags: u64,
}

/// Reserved boot-time contiguous MMZ/CMA pool (mirrors Linux `eswin-mmz`
/// `mmz_nid_0_part_0`) so multi-hundred-MiB NPU models (e.g. Qwen2 266 MiB
/// LM head + 24 Transformer blocks) allocate cleanly without buddy
/// fragmentation or power-of-two rounding waste.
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
        aster_logger::println!(
            "ASTERINAS_NPU_MMZ_POOL status=ready chunks={} total_mib={}",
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

// Linux UAPI `O_DSYNC | O_SYNC` on RISC-V (`SYS_CACHE_MODE_NOCACHE` in ESWIN `libes_memory`)
const O_SYNC_MASK: u32 = 0x0010_1000;

/// Contiguous Die-0 DMA-BUF backing object for ESWIN `libes_memory` & NPU DMA.
///
/// Honors `O_SYNC` (`SYS_CACHE_MODE_NOCACHE`) by mapping through EIC7700's
/// hardware uncached DRAM alias (`0xc0_0000_0000..0xc4_0000_0000`) for zero
/// runtime L3 flushes, while keeping `SYS_CACHE_MODE_CACHED` buffers
/// `CachePolicy::Writeback` so CPU-heavy loops (e.g. logits argmax) run at
/// full L1/L2 cache speed.
pub(in crate::device) struct NpuDmaBuf {
    segment: USegment,
    size: usize,
    mmz_slot: Option<(usize, usize)>,
    uncached_io: Option<IoMem>,
}

pub(in crate::device) type DmaHeapBuf = NpuDmaBuf;

impl Drop for NpuDmaBuf {
    fn drop(&mut self) {
        if let Some((chunk_idx, offset)) = self.mmz_slot
            && let Some(pool) = MMZ_POOL.get()
        {
            pool.lock().free(chunk_idx, offset, self.size);
        }
    }
}

impl NpuDmaBuf {
    pub(super) fn alloc(size: usize) -> Result<Arc<Self>> {
        Self::alloc_with_cache(size, false)
    }

    pub(super) fn alloc_with_cache(size: usize, uncached: bool) -> Result<Arc<Self>> {
        if size == 0 || size > 512 * 1024 * 1024 {
            return Err(errno!(EINVAL, "invalid dma-heap allocation size"));
        }
        let nframes = size.div_ceil(PAGE_SIZE);
        let aligned_size = nframes * PAGE_SIZE;

        // Prefer the boot-reserved contiguous MMZ pool for >256 KiB buffers so
        // 25+ model weight allocations (including the 266 MiB Qwen2 LM head)
        // succeed deterministically without buddy fragmentation.
        let (segment, mmz_slot) = if aligned_size > 256 * 1024
            && let Some(pool) = MMZ_POOL.get()
            && let Some((chunk_idx, offset, segment)) = pool.lock().alloc(aligned_size)
        {
            (segment, Some((chunk_idx, offset)))
        } else if aligned_size <= 4 * 1024 * 1024 {
            let seg: USegment = FrameAllocOptions::new()
                .alloc_segment_in(nframes, DIE0_DRAM_START..DIE0_DRAM_END)
                .or_else(|_| FrameAllocOptions::new().alloc_segment(nframes))
                .map_err(|_| errno!(ENOMEM, "failed to allocate contiguous Die-0 DMA buffer"))?
                .into();
            (seg, None)
        } else {
            let seg: USegment = FrameAllocOptions::new()
                .alloc_segment(nframes)
                .map_err(|_| errno!(ENOMEM, "failed to allocate contiguous Die-0 DMA buffer"))?
                .into();
            (seg, None)
        };

        let paddr = segment.paddr();
        let end = paddr + aligned_size;
        let _ = ostd::mm::dma::sync_eic7700_dram_to_device(paddr..end);
        let uncached_io = if uncached {
            ostd::mm::dma::map_eic7700_uncached_dram_alias(paddr..end)
                .ok()
                .flatten()
        } else {
            None
        };
        Ok(Arc::new(Self {
            segment,
            size: aligned_size,
            mmz_slot,
            uncached_io,
        }))
    }

    pub(in crate::device) fn paddr(&self) -> usize {
        self.segment.paddr()
    }

    pub(in crate::device) fn size(&self) -> usize {
        self.size
    }

    pub(in crate::device) fn segment(&self) -> &USegment {
        &self.segment
    }

    pub(in crate::device) fn flush_cache(&self) {
        if self.uncached_io.is_some() {
            return;
        }
        let paddr = self.segment.paddr();
        let _ = ostd::mm::dma::sync_eic7700_dram_to_device(paddr..paddr + self.size);
    }

    /// Flushes only the 64-byte cache-line aligned subrange `[offset..offset+len]`.
    pub(super) fn flush_range(&self, offset: usize, len: usize) {
        if self.uncached_io.is_some() || len == 0 || offset >= self.size {
            return;
        }
        let clamped_len = len.min(self.size - offset);
        let base = self.segment.paddr();
        let start = (base + offset) & !63usize;
        let end = ((base + offset + clamped_len + 63) & !63usize).min(base + self.size);
        if start < end {
            let _ = ostd::mm::dma::sync_eic7700_dram_to_device(start..end);
        }
    }

    pub(super) fn read_bytes(&self, offset: usize, dst: &mut [u8]) -> Result<()> {
        if let Some(ref io) = self.uncached_io {
            if offset.checked_add(dst.len()).is_none_or(|e| e > self.size) {
                return Err(errno!(EFAULT, "dmabuf uncached read out of bounds"));
            }
            let mut i = 0usize;
            if (offset & 7) == 0 {
                while i + 8 <= dst.len() {
                    let w = io
                        .read_once::<u64>(offset + i)
                        .map_err(|_| errno!(EFAULT, "dmabuf uncached read64 failed"))?;
                    dst[i..i + 8].copy_from_slice(&w.to_le_bytes());
                    i += 8;
                }
            }
            while i + 4 <= dst.len() {
                let w = io
                    .read_once::<u32>(offset + i)
                    .map_err(|_| errno!(EFAULT, "dmabuf uncached read32 failed"))?;
                dst[i..i + 4].copy_from_slice(&w.to_le_bytes());
                i += 4;
            }
            while i < dst.len() {
                dst[i] = io
                    .read_once::<u8>(offset + i)
                    .map_err(|_| errno!(EFAULT, "dmabuf uncached read8 failed"))?;
                i += 1;
            }
            return Ok(());
        }
        self.segment
            .read_bytes(offset, dst)
            .map_err(|_| errno!(EFAULT, "dmabuf read failed"))
    }

    pub(super) fn write_bytes(&self, offset: usize, src: &[u8]) -> Result<()> {
        if let Some(ref io) = self.uncached_io {
            if offset.checked_add(src.len()).is_none_or(|e| e > self.size) {
                return Err(errno!(EFAULT, "dmabuf uncached write out of bounds"));
            }
            let mut i = 0usize;
            if (offset & 7) == 0 {
                while i + 8 <= src.len() {
                    let w = u64::from_le_bytes([
                        src[i],
                        src[i + 1],
                        src[i + 2],
                        src[i + 3],
                        src[i + 4],
                        src[i + 5],
                        src[i + 6],
                        src[i + 7],
                    ]);
                    io.write_once(offset + i, &w)
                        .map_err(|_| errno!(EFAULT, "dmabuf uncached write64 failed"))?;
                    i += 8;
                }
            }
            while i + 4 <= src.len() {
                let w = u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]]);
                io.write_once(offset + i, &w)
                    .map_err(|_| errno!(EFAULT, "dmabuf uncached write32 failed"))?;
                i += 4;
            }
            while i < src.len() {
                io.write_once(offset + i, &src[i])
                    .map_err(|_| errno!(EFAULT, "dmabuf uncached write8 failed"))?;
                i += 1;
            }
            return Ok(());
        }
        self.segment
            .write_bytes(offset, src)
            .map_err(|_| errno!(EFAULT, "dmabuf write failed"))
    }
}

impl fmt::Debug for NpuDmaBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NpuDmaBuf")
            .field("paddr", &self.segment.paddr())
            .field("size", &self.size)
            .finish()
    }
}

#[derive(Debug)]
struct NpuDmaBufMapHandle(Arc<NpuDmaBuf>);

impl MappedObject for NpuDmaBufMapHandle {
    fn dup_at_offset(&self, _offset: usize) -> Box<dyn MappedObject> {
        Box::new(Self(Arc::clone(&self.0)))
    }
}

pub(super) struct NpuDmaBufFile {
    common: FileCommon,
    buf: Arc<NpuDmaBuf>,
}

impl NpuDmaBufFile {
    pub(super) fn new(buf: Arc<NpuDmaBuf>) -> Arc<Self> {
        Arc::new(Self {
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "dmabuf:[eswin-npu]".to_string()),
                AccessMode::O_RDWR,
                StatusFlags::empty(),
            ),
            buf,
        })
    }

    pub(super) fn dmabuf(&self) -> Arc<NpuDmaBuf> {
        Arc::clone(&self.buf)
    }
}

pub(super) fn dmabuf_from_fd(fd: i32) -> Result<Arc<NpuDmaBuf>> {
    let current_task = ostd::task::Task::current().ok_or_else(|| errno!(ESRCH))?;
    let thread_local = current_task
        .as_thread_local()
        .ok_or_else(|| errno!(ESRCH))?;
    let file_table = thread_local.borrow_file_table();
    let file_table_locked = file_table.read();
    let file = file_table_locked.get_file(fd.try_into().map_err(|_| errno!(EBADF))?)?;
    if let Some(npu_buf) = file.downcast_ref::<NpuDmaBufFile>() {
        Ok(npu_buf.dmabuf())
    } else {
        Err(errno!(EINVAL, "fd is not an NPU dma-buf"))
    }
}

impl fmt::Debug for NpuDmaBufFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NpuDmaBufFile")
            .field("paddr", &self.buf.paddr())
            .field("size", &self.buf.size())
            .finish()
    }
}

impl Mappable for NpuDmaBufFile {
    fn map(&self, offset: usize, mut handle: MapHandle) -> Result<Box<dyn MappedObject>> {
        if let Some(ref io) = self.buf.uncached_io {
            if offset >= self.buf.size {
                return Err(errno!(EINVAL, "dmabuf mmap offset out of range"));
            }
            let len = (self.buf.size - offset).min(handle.size());
            handle.map_iomem(0, io.slice(offset..offset + len));
            return Ok(Box::new(NpuDmaBufMapHandle(Arc::clone(&self.buf))));
        }
        let start_page = offset / PAGE_SIZE;
        for (i, frame) in self
            .buf
            .segment
            .clone()
            .into_iter()
            .skip(start_page)
            .enumerate()
        {
            handle.map_frame(i * PAGE_SIZE, frame);
        }
        self.buf.flush_cache();
        Ok(Box::new(NpuDmaBufMapHandle(Arc::clone(&self.buf))))
    }
}

impl Pollable for NpuDmaBufFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileLike for NpuDmaBufFile {
    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn mappable(&self, _request: FileMmapRequest) -> Result<MappableObject<'_>> {
        Ok(MappableObject::Device(self))
    }

    fn seek(&self, seek_from: SeekFrom) -> Result<usize> {
        match seek_from {
            SeekFrom::Start(0) | SeekFrom::Current(0) => Ok(0),
            SeekFrom::End(0) => Ok(self.buf.size()),
            _ => Err(errno!(EINVAL, "unsupported dma-buf seek")),
        }
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            DMA_BUF_IOCTL_SYNC => {
                // `struct dma_buf_sync { u64 flags; }`:
                // bit 0 = READ, bit 1 = WRITE, bit 2 = END (0 = START).
                // Only START|READ (invalidate before CPU read) and END|WRITE
                // (clean after CPU write) require a cache maintenance pass.
                let flags = current_userspace!()
                    .read_val::<u64>(raw_ioctl.arg())
                    .unwrap_or(0x7);
                let is_end = (flags & 0x4) != 0;
                let is_read = (flags & 0x1) != 0;
                let is_write = (flags & 0x2) != 0;
                if (!is_end && is_read) || (is_end && is_write) {
                    self.buf.flush_cache();
                }
                Ok(0)
            }
            DMA_BUF_SET_NAME_A | DMA_BUF_SET_NAME_B => Ok(0),
            _ => Err(errno!(ENOTTY)),
        }
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _fd_flags: FdFlags) -> Box<dyn fmt::Display> {
        struct Info(usize);
        impl fmt::Display for Info {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                writeln!(f, "size:\t{}", self.0)?;
                writeln!(f, "exp_name:\teswin-npu-dmabuf")
            }
        }
        Box::new(Info(self.buf.size()))
    }
}

/// Mmap-able NPU SPRAM file returned by `ES_NPU_IOCTL_GET_SRAM_FD`.
#[derive(Debug)]
struct NpuSramMapHandle;

impl MappedObject for NpuSramMapHandle {
    fn dup_at_offset(&self, _offset: usize) -> Box<dyn MappedObject> {
        Box::new(Self)
    }
}

pub(super) struct NpuSramFile {
    common: FileCommon,
    size: usize,
}

impl NpuSramFile {
    pub(super) fn new(size: usize) -> Arc<Self> {
        Arc::new(Self {
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "dmabuf:[eswin-npu-sram]".to_string()),
                AccessMode::O_RDWR,
                StatusFlags::empty(),
            ),
            size,
        })
    }
}

impl fmt::Debug for NpuSramFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NpuSramFile")
            .field("size", &self.size)
            .finish()
    }
}

impl Mappable for NpuSramFile {
    fn map(&self, offset: usize, mut handle: MapHandle) -> Result<Box<dyn MappedObject>> {
        if offset >= self.size {
            return Err(errno!(EINVAL, "sram mmap offset out of range"));
        }
        let len = self.size - offset;
        let spram = super::hw_io()
            .and_then(|io| io.spram_io.as_ref())
            .ok_or_else(|| errno!(ENODEV, "sram iomem unavailable"))?;
        let sliced = spram.slice(offset..offset + len);
        handle.map_iomem(0, sliced);
        Ok(Box::new(NpuSramMapHandle))
    }
}

impl Pollable for NpuSramFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileLike for NpuSramFile {
    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn mappable(&self, _request: FileMmapRequest) -> Result<MappableObject<'_>> {
        Ok(MappableObject::Device(self))
    }

    fn seek(&self, seek_from: SeekFrom) -> Result<usize> {
        match seek_from {
            SeekFrom::Start(0) | SeekFrom::Current(0) => Ok(0),
            SeekFrom::End(0) => Ok(self.size),
            _ => Err(errno!(EINVAL)),
        }
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            DMA_BUF_IOCTL_SYNC | DMA_BUF_SET_NAME_A | DMA_BUF_SET_NAME_B => Ok(0),
            _ => Err(errno!(ENOTTY)),
        }
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _fd_flags: FdFlags) -> Box<dyn fmt::Display> {
        struct Info(usize);
        impl fmt::Display for Info {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                writeln!(f, "size:\t{}", self.0)?;
                writeln!(f, "exp_name:\teswin-npu-sram")
            }
        }
        Box::new(Info(self.size))
    }
}

#[derive(Debug)]
struct DmaHeapFile;

impl Pollable for DmaHeapFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for DmaHeapFile {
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

impl PerOpenFileOps for DmaHeapFile {
    fn check_seekable(&self) -> Result<()> {
        Err(errno!(ESPIPE))
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl(&self, _path: &crate::fs::vfs::path::Path, raw_ioctl: RawIoctl) -> Result<i32> {
        if raw_ioctl.cmd() != DMA_HEAP_IOCTL_ALLOC {
            return Err(errno!(ENOTTY, "unsupported dma_heap ioctl"));
        }
        let mut req: DmaHeapAllocationData = current_userspace!().read_val(raw_ioctl.arg())?;
        let uncached = (req.fd_flags & O_SYNC_MASK) != 0;
        let dmabuf = NpuDmaBuf::alloc_with_cache(req.len as usize, uncached)?;
        let file = NpuDmaBufFile::new(dmabuf);

        let current_task = ostd::task::Task::current().ok_or_else(|| errno!(ESRCH))?;
        let thread_local = current_task
            .as_thread_local()
            .ok_or_else(|| errno!(ESRCH))?;
        let file_table = thread_local.borrow_file_table();
        let fd_flags = if (req.fd_flags & 0o2000000) != 0 {
            FdFlags::CLOEXEC
        } else {
            FdFlags::empty()
        };
        let fd = file_table.lock_and_insert(file, fd_flags)?;
        let fd_num: i32 = fd.into();
        req.fd = fd_num as u32;
        current_userspace!().write_val(raw_ioctl.arg(), &req)?;
        Ok(0)
    }
}

#[derive(Debug)]
struct DmaHeapDevice {
    id: DeviceId,
    node_name: &'static str,
}

impl Device for DmaHeapDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::with_mode(self.node_name, mkmod!(a+rw)).ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(DmaHeapFile))
    }
}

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

    fn ioctl(&self, _path: &crate::fs::vfs::path::Path, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            MMZ_VB_IOCTL_RETRIEVE_MEM_NODE => {
                let mut req: MmzRetrieveMemNodeCmd =
                    current_userspace!().read_val(raw_ioctl.arg())?;
                // Return flat Die-0 node 0; flush cache if it's an NPU dma-buf.
                if let Ok(buf) = dmabuf_from_fd(req.fd) {
                    buf.flush_cache();
                }
                req.numa_node = 0;
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            MMZ_VB_IOCTL_DMABUF_SIZE => {
                let mut req: MmzDmabufSizeCmd = current_userspace!().read_val(raw_ioctl.arg())?;
                req.size = dmabuf_from_fd(req.fd)
                    .map(|b| b.size() as u64)
                    .unwrap_or(NPU_SPRAM_USABLE_SIZE as u64);
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            MMZ_VB_IOCTL_DMABUF_REFCOUNT => {
                let mut req: MmzDmabufSizeCmd = current_userspace!().read_val(raw_ioctl.arg())?;
                req.size = 1;
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            MMZ_VB_IOCTL_FLUSH_ALL => Ok(0),
            other => {
                aster_logger::println!("ASTERINAS_MMZ_VB unhandled ioctl cmd={:#x}", other);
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
        DevtmpfsNodeMeta::with_mode("mmz_vb", mkmod!(a+rw)).ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(MmzVbFile))
    }
}

/// Extracts the underlying contiguous [`DmaHeapBuf`] from a DMA-BUF file
/// allocated via `/dev/dma_heap/{system,mmz_nid_0_part_0,mmz_nid_0_part_1}`.
pub(in crate::device) fn lookup_dmabuf_file(file: &dyn FileLike) -> Option<Arc<NpuDmaBuf>> {
    file.downcast_ref::<NpuDmaBufFile>().map(|f| f.dmabuf())
}

static DMA_HEAPS_REGISTERED: Once<()> = Once::new();

pub(super) fn register_dma_heaps() {
    DMA_HEAPS_REGISTERED.call_once(|| {
        MMZ_POOL.call_once(|| Mutex::new(MmzPool::init_boot_pool()));
        let heaps: &[(u32, &'static str)] = &[
            (0, "dma_heap/system"),
            (1, "dma_heap/mmz_nid_0_part_0"),
            (2, "dma_heap/mmz_nid_0_part_1"),
        ];
        for &(minor, node_name) in heaps {
            let dev = Arc::new(DmaHeapDevice {
                id: DeviceId::new(MajorId::new(DMA_HEAP_MAJOR), MinorId::new(minor)),
                node_name,
            });
            let _ = char::register(dev);
        }
        let mmz_dev = Arc::new(MmzVbDevice {
            id: DeviceId::new(MajorId::new(DMA_HEAP_MAJOR), MinorId::new(3)),
        });
        let _ = char::register(mmz_dev);
        aster_logger::println!(
            "ASTERINAS_NPU_DMA_HEAP status=registered nodes=/dev/dma_heap/{{system,mmz_nid_0_part_0,mmz_nid_0_part_1}},/dev/mmz_vb"
        );
    });
}

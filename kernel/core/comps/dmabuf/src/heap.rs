// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic DMA-Heap trait, contiguous buffer backing, and pluggable
//! platform DMA cache/alias hooks.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{any::Any, fmt, ops::Range};

use ostd::{
    io::IoMem,
    mm::{
        FrameAllocOptions, HasPaddr, HasSize, PAGE_SIZE, Paddr, UFrame, USegment, VmIo, VmIoOnce,
        dma::{UncachedView, sync_frames_to_device, sync_segment_to_device},
    },
    sync::Mutex,
};
use spin::Once;

use crate::{CachePolicy, DmaBuf, DmaBufBacking, DmaBufError, DmaDirection};

/// Optional board/SoC DMA maintenance & uncached-alias hooks registered by
/// platform code so `aster-dmabuf` stays 100% hardware-agnostic.
pub trait PlatformDmaOps: Send + Sync + 'static {
    /// Preferred physical memory range for small/medium contiguous DMA buffers
    /// (e.g. a 32-bit or Die-0 DRAM window), if any.
    fn preferred_dram_range(&self) -> Option<Range<Paddr>> {
        None
    }

    /// Cleans/invalidates a validated byte range within an owned contiguous
    /// [`USegment`] for non-coherent DMA devices.
    fn sync_segment(&self, segment: &USegment, range: Range<usize>, _dir: DmaDirection) {
        let _ = sync_segment_to_device(segment, range);
    }

    /// Cleans/invalidates a slice of owned [`UFrame`] pages for non-coherent
    /// DMA devices.
    fn sync_frames(&self, frames: &[UFrame], _dir: DmaDirection) {
        let _ = sync_frames_to_device(frames);
    }

    /// Maps an already-cleaned byte range of an owned [`USegment`] through a
    /// platform hardware uncached alias, if supported.
    fn map_uncached_segment(
        &self,
        segment: &USegment,
        range: Range<usize>,
    ) -> Option<UncachedView> {
        UncachedView::try_from_segment(segment, range)
            .ok()
            .flatten()
    }

    /// Maps a slice of owned [`UFrame`] pages through a platform hardware
    /// uncached alias (coalesced into contiguous runs), if supported.
    fn map_uncached_frames(&self, frames: &[UFrame]) -> Option<Vec<(usize, UncachedView)>> {
        UncachedView::try_from_frames(frames).ok().flatten()
    }
}

static PLATFORM_DMA_OPS: Once<Arc<dyn PlatformDmaOps>> = Once::new();

/// Registers the platform-specific DMA cache/alias provider (first writer wins).
pub fn register_platform_dma_ops(ops: Arc<dyn PlatformDmaOps>) {
    PLATFORM_DMA_OPS.call_once(|| ops);
}

/// Returns the registered [`PlatformDmaOps`], if any.
pub fn platform_dma_ops() -> Option<&'static Arc<dyn PlatformDmaOps>> {
    PLATFORM_DMA_OPS.get()
}

/// Dispatches a contiguous segment cache sync to the active [`PlatformDmaOps`]
/// (or directly to OSTD's frame-bound sync helper if none is registered).
pub fn sync_platform_segment(segment: &USegment, range: Range<usize>, dir: DmaDirection) {
    if let Some(ops) = PLATFORM_DMA_OPS.get() {
        ops.sync_segment(segment, range, dir);
    } else {
        let _ = sync_segment_to_device(segment, range);
    }
}

/// Dispatches a frame-slice cache sync to the active [`PlatformDmaOps`]
/// (or directly to OSTD's frame-bound sync helper if none is registered).
pub fn sync_platform_frames(frames: &[UFrame], dir: DmaDirection) {
    if let Some(ops) = PLATFORM_DMA_OPS.get() {
        ops.sync_frames(frames, dir);
    } else {
        let _ = sync_frames_to_device(frames);
    }
}

/// Attempts to map a byte range of an owned [`USegment`] through the platform's
/// hardware uncached DRAM alias.
pub fn map_platform_uncached_segment(
    segment: &USegment,
    range: Range<usize>,
) -> Option<UncachedView> {
    if let Some(ops) = PLATFORM_DMA_OPS.get() {
        ops.map_uncached_segment(segment, range)
    } else {
        UncachedView::try_from_segment(segment, range)
            .ok()
            .flatten()
    }
}

/// Attempts to map a slice of owned [`UFrame`] pages through the platform's
/// hardware uncached DRAM alias.
pub fn map_platform_uncached_frames(frames: &[UFrame]) -> Option<Vec<(usize, UncachedView)>> {
    if let Some(ops) = PLATFORM_DMA_OPS.get() {
        ops.map_uncached_frames(frames)
    } else {
        UncachedView::try_from_frames(frames).ok().flatten()
    }
}

/// Physically contiguous [`DmaBufBacking`] with optional hardware uncached alias
/// and optional custom release hook (used by both the default system heap and
/// boot-reserved contiguous MMZ/CMA pools).
pub struct ContiguousBacking {
    exporter_name: &'static str,
    uncached_view: Option<UncachedView>,
    segment: USegment,
    size: usize,
    on_drop: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Drop for ContiguousBacking {
    fn drop(&mut self) {
        if let Some(cb) = self.on_drop.get_mut().take() {
            cb();
        }
    }
}

impl fmt::Debug for ContiguousBacking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContiguousBacking")
            .field("exporter", &self.exporter_name)
            .field("paddr", &self.segment.paddr())
            .field("size", &self.size)
            .field("uncached", &self.uncached_view.is_some())
            .finish()
    }
}

impl ContiguousBacking {
    /// Wraps an already-allocated contiguous [`USegment`] as a [`DmaBufBacking`].
    ///
    /// Performs an initial cache clean via [`PlatformDmaOps`] and, when
    /// `uncached` is `true`, attempts to attach a hardware uncached alias.
    pub fn from_segment(
        exporter_name: &'static str,
        segment: USegment,
        uncached: bool,
        on_drop: Option<Box<dyn FnOnce() + Send>>,
    ) -> Arc<Self> {
        let size = segment.size();
        // `map_platform_uncached_segment` already cleans the range before
        // returning the uncached alias, so avoid flushing multi-megabyte
        // buffers (e.g. 12 MiB 4K NV12 VPU frames) twice on allocation.
        let uncached_view = if uncached {
            map_platform_uncached_segment(&segment, 0..size)
        } else {
            None
        };
        if uncached_view.is_none() {
            sync_platform_segment(&segment, 0..size, DmaDirection::ToDevice);
        }
        Arc::new(Self {
            exporter_name,
            uncached_view,
            segment,
            size,
            on_drop: Mutex::new(on_drop),
        })
    }

    fn sync_range_inner(&self, dir: DmaDirection, range: Option<Range<usize>>) {
        if self.uncached_view.is_some() {
            return;
        }
        let (start, end) = match range {
            None => (0, self.size),
            Some(r) => {
                if r.start >= self.size || r.start >= r.end {
                    return;
                }
                let end_off = r.end.min(self.size);
                let s = r.start & !63usize;
                let e = ((end_off + 63) & !63usize).min(self.size);
                (s, e)
            }
        };
        if start < end {
            sync_platform_segment(&self.segment, start..end, dir);
        }
    }
}

impl DmaBufBacking for ContiguousBacking {
    fn exporter_name(&self) -> &'static str {
        self.exporter_name
    }

    fn size(&self) -> usize {
        self.size
    }

    fn cache_policy(&self) -> CachePolicy {
        if self.uncached_view.is_some() {
            CachePolicy::Uncached
        } else {
            CachePolicy::Cached
        }
    }

    fn contiguous_segment(&self) -> Option<&USegment> {
        Some(&self.segment)
    }

    fn uncached_iomem(&self) -> Option<&IoMem> {
        self.uncached_view.as_ref().map(UncachedView::io_mem)
    }

    fn sync_for_device(&self, dir: DmaDirection, range: Option<Range<usize>>) {
        self.sync_range_inner(dir, range);
    }

    fn sync_for_cpu(&self, dir: DmaDirection, range: Option<Range<usize>>) {
        self.sync_range_inner(dir, range);
    }

    fn read_bytes(&self, offset: usize, dst: &mut [u8]) -> Result<(), DmaBufError> {
        if offset
            .checked_add(dst.len())
            .is_none_or(|end| end > self.size)
        {
            return Err(DmaBufError::OutOfBounds);
        }
        if let Some(io) = self.uncached_view.as_ref().map(UncachedView::io_mem) {
            let mut i = 0usize;
            if (offset & 7) == 0 {
                while i + 8 <= dst.len() {
                    let w = io
                        .read_once::<u64>(offset + i)
                        .map_err(|_| DmaBufError::IoFault)?;
                    dst[i..i + 8].copy_from_slice(&w.to_le_bytes());
                    i += 8;
                }
            }
            while i + 4 <= dst.len() {
                let w = io
                    .read_once::<u32>(offset + i)
                    .map_err(|_| DmaBufError::IoFault)?;
                dst[i..i + 4].copy_from_slice(&w.to_le_bytes());
                i += 4;
            }
            while i < dst.len() {
                dst[i] = io
                    .read_once::<u8>(offset + i)
                    .map_err(|_| DmaBufError::IoFault)?;
                i += 1;
            }
            return Ok(());
        }
        self.segment
            .read_bytes(offset, dst)
            .map_err(|_| DmaBufError::IoFault)
    }

    fn write_bytes(&self, offset: usize, src: &[u8]) -> Result<(), DmaBufError> {
        if offset
            .checked_add(src.len())
            .is_none_or(|end| end > self.size)
        {
            return Err(DmaBufError::OutOfBounds);
        }
        if let Some(io) = self.uncached_view.as_ref().map(UncachedView::io_mem) {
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
                        .map_err(|_| DmaBufError::IoFault)?;
                    i += 8;
                }
            }
            while i + 4 <= src.len() {
                let w = u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]]);
                io.write_once(offset + i, &w)
                    .map_err(|_| DmaBufError::IoFault)?;
                i += 4;
            }
            while i < src.len() {
                io.write_once(offset + i, &src[i])
                    .map_err(|_| DmaBufError::IoFault)?;
                i += 1;
            }
            return Ok(());
        }
        self.segment
            .write_bytes(offset, src)
            .map_err(|_| DmaBufError::IoFault)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A named allocator backing `/dev/dma_heap/<name>` and kernel contiguous allocations.
pub trait DmaHeap: Send + Sync + fmt::Debug + 'static {
    /// Logical heap name (e.g. `"system"`, `"mmz_nid_0_part_0"`).
    fn name(&self) -> &'static str;

    /// Allocates a buffer of at least `size` bytes.
    fn alloc(&self, size: usize, uncached: bool) -> Result<Arc<DmaBuf>, DmaBufError>;
}

/// Default hardware-agnostic contiguous allocator backed by OSTD's frame allocator.
#[derive(Debug, Default)]
pub struct SystemContiguousHeap;

impl DmaHeap for SystemContiguousHeap {
    fn name(&self) -> &'static str {
        "system"
    }

    fn alloc(&self, size: usize, uncached: bool) -> Result<Arc<DmaBuf>, DmaBufError> {
        if size == 0 || size > 512 * 1024 * 1024 {
            return Err(DmaBufError::InvalidArgument);
        }
        let nframes = size.div_ceil(PAGE_SIZE);
        let aligned_size = nframes * PAGE_SIZE;

        let seg: USegment = if aligned_size <= 4 * 1024 * 1024
            && let Some(pref) = platform_dma_ops().and_then(|ops| ops.preferred_dram_range())
        {
            FrameAllocOptions::new()
                .alloc_segment_in(nframes, pref)
                .or_else(|_| FrameAllocOptions::new().alloc_segment(nframes))
                .map_err(|_| DmaBufError::OutOfMemory)?
                .into()
        } else {
            FrameAllocOptions::new()
                .alloc_segment(nframes)
                .map_err(|_| DmaBufError::OutOfMemory)?
                .into()
        };

        let backing = ContiguousBacking::from_segment("system-dmabuf", seg, uncached, None);
        Ok(DmaBuf::new(backing))
    }
}

static HEAP_REGISTRY: Mutex<Vec<Arc<dyn DmaHeap>>> = Mutex::new(Vec::new());
static DEFAULT_CONTIGUOUS_HEAP: Mutex<Option<Arc<dyn DmaHeap>>> = Mutex::new(None);

/// Registers a named [`DmaHeap`] (replacing any existing entry with the same name).
pub fn register_heap(heap: Arc<dyn DmaHeap>) {
    let mut reg = HEAP_REGISTRY.lock();
    if let Some(existing) = reg.iter_mut().find(|h| h.name() == heap.name()) {
        *existing = heap;
    } else {
        reg.push(heap);
    }
}

/// Sets the preferred contiguous heap used by kernel drivers calling
/// [`alloc_contiguous`] / [`alloc_contiguous_with_cache`] (e.g. a boot-reserved
/// MMZ/CMA pool).
pub fn register_default_contiguous_heap(heap: Arc<dyn DmaHeap>) {
    *DEFAULT_CONTIGUOUS_HEAP.lock() = Some(heap);
}

/// Looks up a previously registered heap by name.
pub fn find_heap(name: &str) -> Option<Arc<dyn DmaHeap>> {
    HEAP_REGISTRY
        .lock()
        .iter()
        .find(|h| h.name() == name)
        .cloned()
}

/// Allocates a cached physically contiguous [`DmaBuf`] using the preferred
/// contiguous heap (falling back to [`SystemContiguousHeap`]).
pub fn alloc_contiguous(size: usize) -> Result<Arc<DmaBuf>, DmaBufError> {
    alloc_contiguous_with_cache(size, false)
}

/// Allocates a physically contiguous [`DmaBuf`] with optional uncached mapping.
pub fn alloc_contiguous_with_cache(
    size: usize,
    uncached: bool,
) -> Result<Arc<DmaBuf>, DmaBufError> {
    let heap = DEFAULT_CONTIGUOUS_HEAP.lock().clone();
    if let Some(h) = heap {
        return h.alloc(size, uncached);
    }
    SystemContiguousHeap.alloc(size, uncached)
}

#[cfg(ktest)]
mod tests {
    use core::sync::atomic::{AtomicBool, Ordering};

    use aster_sync::{DmaResvUsage, FenceTimeline};
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn contiguous_dmabuf_read_write_and_resv_work_generically() {
        let buf = alloc_contiguous(PAGE_SIZE).expect("alloc one page dmabuf");
        assert_eq!(buf.size(), PAGE_SIZE);
        assert!(buf.contiguous_paddr().is_some());
        assert_eq!(buf.cache_policy(), CachePolicy::Cached);

        let pattern = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        buf.write_bytes(64, &pattern).expect("write bytes");
        let mut out = [0u8; 8];
        buf.read_bytes(64, &mut out).expect("read bytes");
        assert_eq!(out, pattern);

        // Reservation fence attaches cleanly to the unified DmaBuf.
        let tl = FenceTimeline::new("test-producer", "q0");
        let (_, fence) = tl.alloc_fence();
        buf.resv()
            .add_fence(Arc::clone(&fence), DmaResvUsage::Write);
        assert!(buf.resv().has_unsignalled(false));
        tl.advance();
        assert!(!buf.resv().has_unsignalled(false));
    }

    #[ktest]
    fn custom_drop_hook_and_downcast_work_without_cross_coupling() {
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_flag = Arc::clone(&dropped);
        let seg: USegment = FrameAllocOptions::new()
            .alloc_segment(1)
            .expect("alloc 1 frame")
            .into();
        let backing = ContiguousBacking::from_segment(
            "custom-pool",
            seg,
            false,
            Some(Box::new(move || {
                dropped_flag.store(true, Ordering::SeqCst);
            })),
        );
        let dmabuf = DmaBuf::new(backing);
        assert!(dmabuf.downcast_backing::<ContiguousBacking>().is_some());
        assert_eq!(dmabuf.exporter_name(), "custom-pool");
        drop(dmabuf);
        assert!(dropped.load(Ordering::SeqCst));
    }
}

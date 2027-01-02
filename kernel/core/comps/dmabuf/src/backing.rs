// SPDX-License-Identifier: MPL-2.0

//! Unified [`DmaBuf`] object and [`DmaBufBacking`] contract.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::{
    any::Any,
    fmt,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use aster_sync::DmaResv;
use ostd::{
    io::IoMem,
    mm::{HasPaddr, PAGE_SIZE, Paddr, UFrame, USegment},
    sync::Mutex,
};

use crate::{CoherencyAction, CoherencyStats, CoherencyTracker, DmaAccess};

static NEXT_DMABUF_ID: AtomicU64 = AtomicU64::new(1);

/// Errors returned by hardware-agnostic DMA-BUF operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaBufError {
    InvalidArgument,
    OutOfMemory,
    OutOfBounds,
    IoFault,
    Unsupported,
    /// Rejected attempt to mix cacheable and uncached CPU views on the same buffer (F3).
    AliasConflict,
}

/// Direction of a DMA cache maintenance pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaDirection {
    /// CPU finished writing; make data visible to non-coherent devices.
    ToDevice,
    /// Device finished writing; invalidate CPU caches before CPU reads.
    FromDevice,
    /// Bidirectional flush/invalidate.
    Bidirectional,
}

/// Effective CPU mapping cacheability of a DMA-BUF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePolicy {
    Cached,
    Uncached,
    WriteCombine,
}

/// A single physically contiguous run inside a DMA-BUF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysSegment {
    pub paddr: Paddr,
    pub len: usize,
}

/// Userspace `mmap` plan emitted by a [`DmaBufBacking`].
///
/// Keeping this representation independent of `aster-core` VMA types lets
/// Layer 4 crates and Layer 2/3 drivers share one contract without circular
/// dependencies.
pub enum DmaBufMmapPlan {
    /// Map one or more `(byte_offset_in_vma, IoMem)` slices (e.g. hardware
    /// uncached DRAM alias runs).
    IoMemRuns(Vec<(usize, IoMem)>),
    /// Map `UFrame` pages sequentially into the VMA starting at byte offset 0.
    Frames(Vec<UFrame>),
    /// Backing uses a VFS-layer mapping object (e.g. shared DRM GEM pool VMO).
    Delegated,
}

/// Universal backing contract implemented by every DMA-BUF producer.
pub trait DmaBufBacking: Any + Send + Sync + fmt::Debug + 'static {
    /// Static human-readable exporter name (shown in `/proc/<pid>/fdinfo`).
    fn exporter_name(&self) -> &'static str;

    /// Total buffer size in bytes (page-aligned).
    fn size(&self) -> usize;

    /// Effective CPU cacheability of this backing.
    fn cache_policy(&self) -> CachePolicy {
        CachePolicy::Cached
    }

    /// Physical base address when the buffer is a single contiguous run.
    fn contiguous_paddr(&self) -> Option<Paddr> {
        self.contiguous_segment().map(HasPaddr::paddr)
    }

    /// Underlying contiguous [`USegment`] when backed by one contiguous region.
    fn contiguous_segment(&self) -> Option<&USegment> {
        None
    }

    /// Optional hardware uncached [`IoMem`] alias covering `[0..size]`.
    fn uncached_iomem(&self) -> Option<&IoMem> {
        None
    }

    /// Exports individual page frames and their physical addresses so any
    /// scatter-gather-capable device (e.g. GPU MMU or SMMUv3) can import this
    /// buffer zero-copy without knowing the exporter's concrete type.
    fn export_frames(&self) -> Result<(Vec<UFrame>, Vec<Paddr>), DmaBufError> {
        if let Some(seg) = self.contiguous_segment() {
            let npages = self.size() / PAGE_SIZE;
            let mut frames = Vec::with_capacity(npages);
            let mut paddrs = Vec::with_capacity(npages);
            for frame in seg.clone() {
                paddrs.push(frame.paddr());
                frames.push(frame);
            }
            return Ok((frames, paddrs));
        }
        Err(DmaBufError::Unsupported)
    }

    /// Builds a userspace `mmap` plan for `[offset .. offset + max_len]`.
    fn mmap_plan(&self, offset: usize, max_len: usize) -> Result<DmaBufMmapPlan, DmaBufError> {
        let total = self.size();
        if offset >= total || !offset.is_multiple_of(PAGE_SIZE) {
            return Err(DmaBufError::InvalidArgument);
        }
        let map_len = (total - offset).min(max_len);
        if let Some(io) = self.uncached_iomem() {
            return Ok(DmaBufMmapPlan::IoMemRuns(alloc::vec![(
                0,
                io.slice(offset..offset + map_len),
            )]));
        }
        let start_page = offset / PAGE_SIZE;
        let max_pages = map_len.div_ceil(PAGE_SIZE);
        if let Some(seg) = self.contiguous_segment() {
            let frames: Vec<UFrame> = seg
                .clone()
                .into_iter()
                .skip(start_page)
                .take(max_pages)
                .collect();
            self.sync_for_cpu(DmaDirection::Bidirectional, None);
            return Ok(DmaBufMmapPlan::Frames(frames));
        }
        let (frames, _) = self.export_frames()?;
        let sliced = frames
            .into_iter()
            .skip(start_page)
            .take(max_pages)
            .collect();
        self.sync_for_cpu(DmaDirection::Bidirectional, None);
        Ok(DmaBufMmapPlan::Frames(sliced))
    }

    /// Cache maintenance (and optional producer queue drain) before device access.
    fn sync_for_device(&self, _dir: DmaDirection, _range: Option<Range<usize>>) {}

    /// Cache maintenance (and optional producer queue drain) before CPU access.
    fn sync_for_cpu(&self, _dir: DmaDirection, _range: Option<Range<usize>>) {}

    /// Optional producer-drain hook invoked on `DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE`
    /// (default no-op so CPU-write-only paths avoid redundant cache cleans).
    fn prepare_cpu_write(&self) {}

    /// Direct kernel-side read from `[offset .. offset + dst.len()]`.
    fn read_bytes(&self, _offset: usize, _dst: &mut [u8]) -> Result<(), DmaBufError> {
        Err(DmaBufError::Unsupported)
    }

    /// Direct kernel-side write to `[offset .. offset + src.len()]`.
    fn write_bytes(&self, _offset: usize, _src: &[u8]) -> Result<(), DmaBufError> {
        Err(DmaBufError::Unsupported)
    }

    /// Downcast hook solely for an exporter recognizing its *own* backing type
    /// on re-import (never to inspect another driver's private type).
    fn as_any(&self) -> &dyn Any;
}

/// Unified kernel-side shared DMA buffer handle.
pub struct DmaBuf {
    id: u64,
    backing: Arc<dyn DmaBufBacking>,
    name: Mutex<Option<String>>,
    resv: DmaResv,
    coherency: CoherencyTracker,
}

impl fmt::Debug for DmaBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaBuf")
            .field("id", &self.id)
            .field("exporter", &self.backing.exporter_name())
            .field("size", &self.backing.size())
            .field("paddr", &self.backing.contiguous_paddr())
            .finish()
    }
}

impl DmaBuf {
    /// Wraps any [`DmaBufBacking`] in a unified [`DmaBuf`] with a fresh [`DmaResv`].
    pub fn new(backing: Arc<dyn DmaBufBacking>) -> Arc<Self> {
        let coherency = CoherencyTracker::new(backing.cache_policy());
        Arc::new(Self {
            id: NEXT_DMABUF_ID.fetch_add(1, Ordering::Relaxed),
            backing,
            name: Mutex::new(None),
            resv: DmaResv::new(),
            coherency,
        })
    }

    /// Globally unique buffer ID.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Accesses the underlying [`DmaBufBacking`].
    pub fn backing(&self) -> &Arc<dyn DmaBufBacking> {
        &self.backing
    }

    /// Attempts to downcast the backing to the caller's own concrete backing type.
    pub fn downcast_backing<T: DmaBufBacking>(&self) -> Option<&T> {
        self.backing.as_any().downcast_ref::<T>()
    }

    /// Exporter identifier string.
    pub fn exporter_name(&self) -> &'static str {
        self.backing.exporter_name()
    }

    /// Total buffer size in bytes.
    pub fn size(&self) -> usize {
        self.backing.size()
    }

    /// Effective CPU cacheability.
    pub fn cache_policy(&self) -> CachePolicy {
        self.backing.cache_policy()
    }

    /// Optional userspace-assigned debug name (`DMA_BUF_SET_NAME`).
    pub fn name(&self) -> Option<String> {
        self.name.lock().clone()
    }

    /// Sets the debug name (`DMA_BUF_SET_NAME`).
    pub fn set_name(&self, name: String) {
        *self.name.lock() = Some(name);
    }

    /// Reservation object tracking producer/consumer [`aster_sync::DmaFence`]s.
    pub fn resv(&self) -> &DmaResv {
        &self.resv
    }

    /// Contiguous physical base address if physically contiguous.
    pub fn contiguous_paddr(&self) -> Option<Paddr> {
        self.backing.contiguous_paddr()
    }

    /// Underlying contiguous [`USegment`] if available.
    pub fn contiguous_segment(&self) -> Option<&USegment> {
        self.backing.contiguous_segment()
    }

    /// Optional hardware uncached [`IoMem`] alias.
    pub fn uncached_iomem(&self) -> Option<&IoMem> {
        self.backing.uncached_iomem()
    }

    /// Exports backing page frames and physical addresses for zero-copy import.
    pub fn export_frames(&self) -> Result<(Vec<UFrame>, Vec<Paddr>), DmaBufError> {
        self.backing.export_frames()
    }

    /// Builds a userspace `mmap` plan for `[offset .. offset + max_len]`.
    ///
    /// Enforces strict cacheability alias exclusivity (F3): an `Uncached`
    /// backing cannot produce a cacheable `Frames` CPU mapping, and a `Cached`
    /// backing cannot produce an uncached `IoMemRuns` alias mapping.
    pub fn mmap_plan(&self, offset: usize, max_len: usize) -> Result<DmaBufMmapPlan, DmaBufError> {
        let plan = self.backing.mmap_plan(offset, max_len)?;
        match &plan {
            DmaBufMmapPlan::IoMemRuns(_) => self.coherency.check_cpu_mapping_policy(true)?,
            DmaBufMmapPlan::Frames(_) => {
                self.coherency.check_cpu_mapping_policy(false)?;
                self.coherency.mark_cpu_mapped_dirty();
            }
            DmaBufMmapPlan::Delegated => {}
        }
        Ok(plan)
    }

    /// Returns a snapshot of this buffer's cache-coherency state and flush telemetry.
    pub fn coherency_stats(&self) -> CoherencyStats {
        self.coherency.stats()
    }

    /// Enforces strict F3 alias exclusivity for an explicit CPU view request.
    pub fn check_cpu_mapping_policy(&self, mapping_is_uncached: bool) -> Result<(), DmaBufError> {
        self.coherency.check_cpu_mapping_policy(mapping_is_uncached)
    }

    /// Transitions ownership to the CPU and runs cache maintenance only if required.
    pub fn begin_cpu_access(&self, access: DmaAccess) -> CoherencyAction {
        let action = self.coherency.begin_cpu_access(access);
        self.apply_coherency_action(action);
        action
    }

    /// Finishes an explicit CPU access bracket (e.g. `DMA_BUF_SYNC_END`).
    pub fn end_cpu_access(&self, access: DmaAccess, eager_clean: bool) -> CoherencyAction {
        let action = self.coherency.end_cpu_access(access, eager_clean);
        self.apply_coherency_action(action);
        action
    }

    /// Transitions ownership to a device domain before submitting DMA work.
    ///
    /// Elides CPU cache flushes on coherent domains, `UncachedExclusive`
    /// buffers, and pure device-to-device zero-copy handoffs (`DeviceDirty -> DeviceDirty`).
    pub fn prepare_for_device(
        &self,
        domain_id: u32,
        access: DmaAccess,
        is_domain_coherent: bool,
    ) -> CoherencyAction {
        let action = self
            .coherency
            .prepare_for_device(domain_id, access, is_domain_coherent);
        self.apply_coherency_action(action);
        action
    }

    fn apply_coherency_action(&self, action: CoherencyAction) {
        match action {
            CoherencyAction::None => {}
            CoherencyAction::SyncToDevice => {
                self.backing.sync_for_device(DmaDirection::ToDevice, None);
            }
            CoherencyAction::SyncToCpu => {
                self.backing.sync_for_cpu(DmaDirection::FromDevice, None);
            }
            CoherencyAction::SyncBidirectional => {
                self.backing.sync_for_cpu(DmaDirection::Bidirectional, None);
            }
        }
    }

    /// Performs cache maintenance for device access.
    pub fn sync_for_device(&self, dir: DmaDirection, range: Option<Range<usize>>) {
        self.backing.sync_for_device(dir, range);
    }

    /// Performs cache maintenance for CPU access.
    pub fn sync_for_cpu(&self, dir: DmaDirection, range: Option<Range<usize>>) {
        self.backing.sync_for_cpu(dir, range);
    }

    /// Runs optional producer drain before the CPU begins overwriting the buffer.
    pub fn prepare_cpu_write(&self) {
        self.backing.prepare_cpu_write();
    }

    /// Convenience helper matching legacy full-buffer flush semantics.
    pub fn flush_cache(&self) {
        self.backing
            .sync_for_device(DmaDirection::Bidirectional, None);
    }

    /// Convenience helper flushing a byte subrange `[offset .. offset + len]`.
    pub fn flush_range(&self, offset: usize, len: usize) {
        if len == 0 || offset >= self.size() {
            return;
        }
        let end = offset.saturating_add(len).min(self.size());
        self.backing
            .sync_for_device(DmaDirection::Bidirectional, Some(offset..end));
    }

    /// Kernel-side byte read.
    pub fn read_bytes(&self, offset: usize, dst: &mut [u8]) -> Result<(), DmaBufError> {
        self.backing.read_bytes(offset, dst)
    }

    /// Kernel-side byte write.
    pub fn write_bytes(&self, offset: usize, src: &[u8]) -> Result<(), DmaBufError> {
        self.backing.write_bytes(offset, src)
    }
}

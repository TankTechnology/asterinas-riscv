// SPDX-License-Identifier: MPL-2.0

//! Heap slots for allocations.

use alloc::{boxed::Box, collections::btree_map::BTreeMap, sync::Arc, vec::Vec};
use core::{
    alloc::AllocError,
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};

use spin::Once;

use crate::{
    cpu::{AtomicCpuSet, CpuSet},
    impl_frame_meta_for,
    mm::{
        CachePolicy, FrameAllocOptions, PAGE_SIZE, Paddr, PageFlags, PageProperty,
        PrivilegedPageFlags, Segment, Vaddr,
        kspace::{LINEAR_MAPPING_BASE_VADDR, VMALLOC_VADDR_RANGE, kvirt_area::KVirtArea},
        paddr_to_vaddr,
        tlb::{TlbFlushOp, TlbFlusher},
    },
    sync::{LocalIrqDisabled, SpinLock, Waker},
    task::disable_preempt,
};

/// The maximum number of cached large-slot pages across all sizes (32 MiB).
const LARGE_SLOT_CACHE_MAX_PAGES: usize = 8192;
/// The maximum number of cached large slots for each page count.
const LARGE_SLOT_CACHE_MAX_SLOTS_PER_SIZE: usize = 8;
/// The maximum number of distinct slot sizes tracked by the cache.
const LARGE_SLOT_CACHE_MAX_BUCKETS: usize = 256;

struct RetiredKvaNode {
    kva: Option<KVirtArea>,
    next: Option<Box<RetiredKvaNode>>,
}

/// Caches freed `KVirtArea` large slots with their page mappings intact.
///
/// Keeping mappings unchanged on cache hits means every CPU's TLB entries for
/// those addresses remain valid without cross-CPU TLB shootdowns or IRQ-enable
/// assumptions on the hot path. Slots that are not cached are handed to a kernel
/// worker thread for unmapping instead of dropping `KVirtArea` (and its `RcuDrop`
/// callbacks) inline inside the global heap allocator.
struct LargeSlotCache {
    buckets: BTreeMap<usize, Vec<KVirtArea>>,
    cached_pages: usize,
    retired_head: Option<Box<RetiredKvaNode>>,
    worker_waker: Option<Arc<Waker>>,
}

impl LargeSlotCache {
    const fn new() -> Self {
        Self {
            buckets: BTreeMap::new(),
            cached_pages: 0,
            retired_head: None,
            worker_waker: None,
        }
    }
}

static LARGE_SLOT_CACHE: SpinLock<LargeSlotCache, LocalIrqDisabled> =
    SpinLock::new(LargeSlotCache::new());
static LARGE_SLOT_WORKER_STARTED: AtomicBool = AtomicBool::new(false);

/// Power-of-two page shifts of the permanently mapped slot pools (4 KiB to 1 MiB).
const PREMAPPED_SHIFTS: [usize; 9] = [0, 1, 2, 3, 4, 5, 6, 7, 8];
/// Number of pre-mapped slots per size class (~96 MiB physical total).
const PREMAPPED_COUNTS: [usize; 9] = [4096, 1024, 512, 256, 128, 64, 32, 32, 16];

/// Fixed-size virtual-continuous slots mapped once at boot and never unmapped.
///
/// Since page table entries in these ranges never change, slot allocation and
/// return are pure `usize` stack push/pop operations that are safe with IRQs off
/// or inside arbitrary locks and need no TLB shootdowns.
struct PremappedPool {
    ranges: [(usize, usize); 9],
    free_stacks: [SpinLock<Vec<usize>, LocalIrqDisabled>; 9],
}

static PREMAPPED_POOL: Once<PremappedPool> = Once::new();

fn pool_class_for_size(size: usize) -> Option<usize> {
    if size >= PAGE_SIZE && size <= (PAGE_SIZE << 8) && size.is_power_of_two() {
        let shift = size.trailing_zeros() as usize - PAGE_SIZE.trailing_zeros() as usize;
        Some(shift)
    } else {
        None
    }
}

fn init_premapped_pool() {
    if PREMAPPED_POOL.get().is_some() {
        return;
    }
    let prop = PageProperty {
        flags: PageFlags::RW,
        cache: CachePolicy::Writeback,
        priv_flags: PrivilegedPageFlags::empty(),
    };
    let mut opts = FrameAllocOptions::new();
    opts.zeroed(false);
    let mut ranges = [(0usize, 0usize); 9];
    let mut free_vecs = Vec::with_capacity(9);
    for (idx, &shift) in PREMAPPED_SHIFTS.iter().enumerate() {
        let slot_size = PAGE_SIZE << shift;
        let nslots = PREMAPPED_COUNTS[idx];
        let area_size = slot_size * nslots;
        let nframes = area_size / PAGE_SIZE;
        let frames = core::iter::repeat_with(|| {
            opts.alloc_frame_with(LargeAllocFrameMeta)
                .expect("failed to pre-map large slot pool frame")
        })
        .take(nframes);
        let kva = KVirtArea::map_frames(area_size, 0, frames, prop);
        let base = kva.start();

        let target_cpus = AtomicCpuSet::new(CpuSet::new_full());
        let mut flusher = TlbFlusher::new(&target_cpus, disable_preempt());
        flusher.issue_tlb_flush(TlbFlushOp::for_range(kva.range()));
        flusher.dispatch_tlb_flush();
        flusher.sync_tlb_flush();

        core::mem::forget(kva);
        ranges[idx] = (base, base + area_size);
        let mut stack = Vec::with_capacity(nslots);
        for i in 0..nslots {
            stack.push(base + i * slot_size);
        }
        free_vecs.push(stack);
    }
    let mut it = free_vecs.into_iter();
    let free_stacks = core::array::from_fn(|_| SpinLock::new(it.next().unwrap()));
    PREMAPPED_POOL.call_once(|| PremappedPool {
        ranges,
        free_stacks,
    });
}

pub(super) fn start_large_slot_reclaim_worker() {
    init_premapped_pool();
    if LARGE_SLOT_WORKER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    if crate::task::TaskOptions::new(large_slot_reclaim_worker)
        .data(())
        .spawn()
        .is_err()
    {
        LARGE_SLOT_WORKER_STARTED.store(false, Ordering::Release);
    }
}

fn large_slot_reclaim_worker() {
    let (waiter, waker) = crate::sync::Waiter::new_pair();
    {
        let mut cache = LARGE_SLOT_CACHE.lock();
        cache.worker_waker = Some(waker);
    }

    loop {
        let node = {
            let mut cache = LARGE_SLOT_CACHE.lock();
            match cache.retired_head.take() {
                Some(mut head) => {
                    cache.retired_head = head.next.take();
                    Some(head)
                }
                None => None,
            }
        };
        match node {
            // Unmap and release the `KVirtArea` outside all allocator/RCU locks.
            Some(node) => drop(node),
            None => waiter.wait(),
        }
    }
}

/// A slot that will become or has been turned from a heap allocation.
///
/// The slot size can be obtained from [`Self::size`].
/// The address of a slot from a [`Slab`] is guaranteed to be aligned to its size.
/// The address of a slot from a [`Segment`] is guaranteed to be aligned to [`PAGE_SIZE`].
///
/// Heap slots can come from [`Slab`] or directly from a typed [`Segment`].
///
/// Heap slots can be used to fulfill heap allocations requested by the allocator.
/// Upon deallocation, the deallocated memory also becomes a heap slot.
///
/// The size of the heap slot must match the slot size of the [`Slab`] or the
/// size of the [`Segment`].
///
/// [`Slab`]: super::Slab
pub struct HeapSlot {
    /// The address of the slot.
    addr: NonNull<u8>,
    /// The type and size of the slot.
    info: SlotInfo,
}

/// The type and size of the heap slot that should be used for the allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlotInfo {
    /// The slot is from a [`super::Slab`].
    ///
    /// The size of the slot and the corresponding slab are provided.
    /// Both values are identical.
    SlabSlot(usize),
    /// The slot is from a [`Segment`].
    ///
    /// The size of the slot and the corresponding segment are provided.
    /// Both values are identical.
    LargeSlot(usize),
}

impl SlotInfo {
    /// Gets the size of the slot.
    pub fn size(&self) -> usize {
        match self {
            Self::SlabSlot(size) => *size,
            Self::LargeSlot(size) => *size,
        }
    }
}

impl HeapSlot {
    /// Creates a new pointer to a heap slot.
    ///
    /// # Safety
    ///
    /// The pointer to the slot must either:
    ///  - be a free slot in a [`super::Slab`], or
    ///  - be a free slot in a [`Segment`].
    ///
    /// If the pointer is from a [`super::Slab`] or [`Segment`], the slot must
    /// have a size that matches the slot size of the slab or segment respectively.
    pub(super) unsafe fn new(addr: NonNull<u8>, info: SlotInfo) -> Self {
        Self { addr, info }
    }

    /// Allocates a large slot.
    ///
    /// This function allocates in units of [`PAGE_SIZE`] bytes.
    ///
    /// This function returns an error if the frame allocation fails.
    ///
    /// # Panics
    ///
    /// This function panics if the size is not a multiple of [`PAGE_SIZE`].
    pub fn alloc_large(size: usize) -> Result<Self, AllocError> {
        assert_eq!(size % PAGE_SIZE, 0);
        let nframes = size / PAGE_SIZE;

        if let (Some(pool), Some(idx)) = (PREMAPPED_POOL.get(), pool_class_for_size(size)) {
            let va = { pool.free_stacks[idx].lock().pop() };
            if let Some(va) = va {
                return Ok(Self {
                    addr: NonNull::new(va as *mut u8).unwrap(),
                    info: SlotInfo::LargeSlot(size),
                });
            }
        }

        {
            let mut cache = LARGE_SLOT_CACHE.lock();
            if let Some(list) = cache.buckets.get_mut(&size)
                && let Some(kva) = list.pop()
            {
                cache.cached_pages -= nframes;
                return Ok(Self::from_mapped_kva(kva));
            }
        }

        if crate::arch::irq::is_local_enabled() {
            Self::alloc_large_mapped(size, nframes)
        } else {
            // A fresh `KVirtArea` mapping needs a synchronous cross-CPU TLB flush
            // before its address is published, which cannot wait with IRQs off.
            // In that context use a contiguous linear-mapping segment instead.
            Self::alloc_large_contig(size, nframes)
        }
    }

    fn from_mapped_kva(kva: KVirtArea) -> Self {
        let size = kva.range().len();
        let addr = NonNull::new(kva.start() as *mut u8).unwrap();
        core::mem::forget(kva);
        Self {
            addr,
            info: SlotInfo::LargeSlot(size),
        }
    }

    fn alloc_large_mapped(size: usize, nframes: usize) -> Result<Self, AllocError> {
        debug_assert!(crate::arch::irq::is_local_enabled());
        let mut alloc_opts = FrameAllocOptions::new();
        alloc_opts.zeroed(false);
        let mut pages = Vec::with_capacity(nframes);
        for _ in 0..nframes {
            match alloc_opts.alloc_frame_with(LargeAllocFrameMeta) {
                Ok(frame) => pages.push(frame),
                Err(_) => return Err(AllocError),
            }
        }
        let kva = KVirtArea::map_frames(
            size,
            0,
            pages.into_iter(),
            PageProperty {
                flags: PageFlags::RW,
                cache: CachePolicy::Writeback,
                priv_flags: PrivilegedPageFlags::empty(),
            },
        );

        let target_cpus = AtomicCpuSet::new(CpuSet::new_full());
        let mut flusher = TlbFlusher::new(&target_cpus, disable_preempt());
        flusher.issue_tlb_flush(TlbFlushOp::for_range(kva.range()));
        flusher.dispatch_tlb_flush();
        flusher.sync_tlb_flush();

        Ok(Self::from_mapped_kva(kva))
    }

    fn alloc_large_contig(size: usize, nframes: usize) -> Result<Self, AllocError> {
        let segment = FrameAllocOptions::new()
            .zeroed(false)
            .alloc_segment_with(nframes, |_| LargeAllocFrameMeta)
            .map_err(|_| AllocError)?;
        let paddr_range = segment.into_raw();
        let vaddr = paddr_to_vaddr(paddr_range.start);
        Ok(Self {
            addr: NonNull::new(vaddr as *mut u8).unwrap(),
            info: SlotInfo::LargeSlot(size),
        })
    }

    /// Deallocates a large slot.
    ///
    /// # Panics
    ///
    /// This function aborts if the slot was not allocated with
    /// [`HeapSlot::alloc_large`], as it requires specific memory management
    /// operations that only apply to large slots.
    pub fn dealloc_large(self) {
        let SlotInfo::LargeSlot(size) = self.info else {
            crate::error!(
                "Deallocating a large slot that was not allocated with `HeapSlot::alloc_large`"
            );
            crate::panic::abort();
        };

        debug_assert_eq!(size % PAGE_SIZE, 0);
        let vaddr = self.addr.as_ptr() as Vaddr;
        if let Some(pool) = PREMAPPED_POOL.get() {
            for (i, &(start, end)) in pool.ranges.iter().enumerate() {
                if vaddr >= start && vaddr < end {
                    debug_assert!(vaddr + size <= end);
                    debug_assert_eq!((vaddr - start) % size, 0);
                    pool.free_stacks[i].lock().push(vaddr);
                    return;
                }
            }
        }
        if VMALLOC_VADDR_RANGE.contains(&vaddr) {
            // SAFETY: The range came from `alloc_large_mapped` via `from_mapped_kva`,
            // which forgot the `KVirtArea` and kept every page mapped.
            let kva = unsafe { KVirtArea::from_raw_mapped_range(vaddr..vaddr + size) };
            // Allocate the list node before taking the cache lock, and never
            // drop `KVirtArea` or register RCU callbacks inside the lock or inside
            // the caller's context (which may already hold the RCU monitor lock).
            let mut node_box = Some(Box::new(RetiredKvaNode {
                kva: Some(kva),
                next: None,
            }));
            let mut waker_to_wake = None;
            {
                let mut cache = LARGE_SLOT_CACHE.lock();
                let nframes = size / PAGE_SIZE;
                if (cache.buckets.len() < LARGE_SLOT_CACHE_MAX_BUCKETS
                    || cache.buckets.contains_key(&size))
                    && cache.cached_pages + nframes <= LARGE_SLOT_CACHE_MAX_PAGES
                {
                    let list = cache.buckets.entry(size).or_default();
                    if list.len() < LARGE_SLOT_CACHE_MAX_SLOTS_PER_SIZE {
                        list.push(node_box.as_mut().unwrap().kva.take().unwrap());
                        cache.cached_pages += nframes;
                    }
                }
                if node_box.as_ref().unwrap().kva.is_some() {
                    let mut node = node_box.take().unwrap();
                    node.next = cache.retired_head.take();
                    cache.retired_head = Some(node);
                    waker_to_wake = cache.worker_waker.clone();
                }
            }
            drop(node_box);
            if let Some(w) = waker_to_wake {
                w.wake_up();
            }
            return;
        }

        debug_assert_eq!(self.paddr() % PAGE_SIZE, 0);
        let range = self.paddr()..self.paddr() + size;

        // SAFETY: The segment was once forgotten when allocated.
        drop(unsafe { Segment::<LargeAllocFrameMeta>::from_raw(range) });
    }

    /// Gets the physical address of the slot.
    pub fn paddr(&self) -> Paddr {
        self.addr.as_ptr() as Vaddr - LINEAR_MAPPING_BASE_VADDR
    }

    /// Gets the size of the slot.
    pub fn size(&self) -> usize {
        match self.info {
            SlotInfo::SlabSlot(size) => size,
            SlotInfo::LargeSlot(size) => size,
        }
    }

    /// Gets the type and size of the slot.
    pub fn info(&self) -> SlotInfo {
        self.info
    }

    /// Gets the pointer to the slot.
    pub fn as_ptr(&self) -> *mut u8 {
        self.addr.as_ptr()
    }
}

/// The frames allocated for a large allocation.
#[derive(Debug)]
pub(crate) struct LargeAllocFrameMeta;

impl_frame_meta_for!(LargeAllocFrameMeta);

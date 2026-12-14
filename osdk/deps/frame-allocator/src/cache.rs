// SPDX-License-Identifier: MPL-2.0

//! A fixed-size local cache for frame allocation.

use core::{
    alloc::Layout,
    cell::RefCell,
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};

use ostd::{
    cpu::all_cpus,
    cpu_local,
    irq::DisabledLocalIrqGuard,
    mm::{PAGE_SIZE, Paddr},
};

cpu_local! {
    static CACHE: RefCell<CacheOfSizes> = RefCell::new(CacheOfSizes::new());
    // Readers on another CPU cannot borrow the local cache. Publish only
    // occupancy, after each operation, without exposing cached addresses.
    static SIZES: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];
}

/// Adds the free segments outside the buddy pools to the allocator histogram.
/// A three-page segment contributes one pair and one single page. Counts are
/// a sample of free capacity, not a guarantee of alignment or availability.
pub(super) fn add_free_chunks(counts: &mut [usize; super::pools::MAX_BUDDY_ORDER]) {
    for cpu in all_cpus() {
        let [one, two, three, four, sixteen] = SIZES.get_on_cpu(cpu);
        let triples = three.load(Ordering::Relaxed);
        counts[0] += one.load(Ordering::Relaxed) + triples;
        counts[1] += two.load(Ordering::Relaxed) + triples;
        counts[2] += four.load(Ordering::Relaxed);
        counts[4] += sixteen.load(Ordering::Relaxed);
    }
}

struct CacheOfSizes {
    cache1: CacheArray<1, 64, 8>,
    cache2: CacheArray<2, 32, 4>,
    cache3: CacheArray<3, 32, 4>,
    cache4: CacheArray<4, 32, 4>,
    /// 64 KiB segments, the size of a default pipe buffer.
    ///
    /// Without this class every pipe creation and destruction went straight to
    /// the buddy pools; on the Megrez board a `pipe()` + close cost ~0.8 ms
    /// while a Unix socket (no buffer) cost ~20 µs.
    cache16: CacheArray<16, 16, 4>,
}

/// A fixed-size local cache for frame allocation.
///
/// Each cache array contains at most `COUNT` segments. Each segment contains
/// `NR_CONT_FRAMES` contiguous frames.
///
/// Refilling a cache asks the buddy pools for a batch of segments at once,
/// like Linux's per-CPU pageset (`rmqueue_bulk`): one acquisition of the pool
/// lock serves many allocations. The batch starts at `BASE` and doubles on
/// consecutive refills, up to `COUNT`; any free halves the scale again. This
/// keeps the pool-lock frequency low for allocation-heavy workloads without
/// making a single refill unbounded, which is the same latency/contention
/// tradeoff Linux makes with `pcp->batch` and `alloc_factor`.
struct CacheArray<const NR_CONT_FRAMES: usize, const COUNT: usize, const BASE: usize> {
    inner: [Option<Paddr>; COUNT],
    size: usize,
    /// How many times `BASE` has been doubled for the next refill.
    scale: u8,
}

impl<const NR_CONT_FRAMES: usize, const COUNT: usize, const BASE: usize>
    CacheArray<NR_CONT_FRAMES, COUNT, BASE>
{
    const MAX_SCALE: u8 = (COUNT.trailing_zeros() - BASE.trailing_zeros()) as u8;

    const fn new() -> Self {
        Self {
            inner: [const { None }; COUNT],
            size: 0,
            scale: 0,
        }
    }

    /// The size of the segments that this cache manages.
    const fn segment_size() -> usize {
        NR_CONT_FRAMES * PAGE_SIZE
    }

    /// The number of segments to request from the buddy pools on a refill.
    fn refill_batch(&self) -> usize {
        (BASE << self.scale.min(Self::MAX_SCALE)).min(COUNT)
    }

    /// Allocates a segment of frames.
    ///
    /// It may allocate directly from this cache. If the cache is empty, it
    /// refills the cache with a batch that grows while the workload keeps
    /// allocating, and shrinks back towards a single batch when the request
    /// size cannot be satisfied.
    fn alloc(&mut self, guard: &DisabledLocalIrqGuard) -> Option<Paddr> {
        if let Some(frame) = self.pop_front() {
            return Some(frame);
        }

        let mut nr_to_alloc = self.refill_batch();
        loop {
            let batch = Layout::from_size_align(nr_to_alloc * Self::segment_size(), PAGE_SIZE);
            if let Some(allocated) = batch
                .ok()
                .and_then(|layout| super::pools::alloc(guard, layout))
            {
                for i in 1..nr_to_alloc {
                    self.push_front(allocated + i * Self::segment_size());
                }
                if self.scale < Self::MAX_SCALE {
                    self.scale += 1;
                }
                return Some(allocated);
            }

            if nr_to_alloc == BASE {
                break;
            }
            nr_to_alloc = (nr_to_alloc / 2).max(BASE);
        }

        // Refilling the cache must not turn into a new allocation failure:
        // fall back to a single segment, which is what the caller asked for.
        super::pools::alloc(
            guard,
            Layout::from_size_align(Self::segment_size(), PAGE_SIZE).unwrap(),
        )
    }

    /// Deallocates a segment of frames.
    ///
    /// It may deallocate directly to this cache. If the cache is full, it will
    /// drain a bounded batch to the buddy pools. A free also halves the
    /// refill scale, so a workload that is releasing memory does not keep
    /// asking for large batches.
    fn dealloc(&mut self, guard: &DisabledLocalIrqGuard, addr: Paddr) {
        self.scale >>= 1;

        if self.push_front(addr).is_none() {
            let nr_to_dealloc = BASE.min(COUNT);

            let segments = (0..nr_to_dealloc).map(|i| {
                if i == 0 {
                    (addr, Self::segment_size())
                } else {
                    (self.pop_front().unwrap(), Self::segment_size())
                }
            });

            super::pools::dealloc(guard, segments);
        };
    }

    fn push_front(&mut self, frame: Paddr) -> Option<()> {
        if self.size == COUNT {
            return None;
        }

        self.inner[self.size] = Some(frame);
        self.size += 1;
        Some(())
    }

    fn pop_front(&mut self) -> Option<Paddr> {
        if self.size == 0 {
            return None;
        }

        let frame = self.inner[self.size - 1].take().unwrap();
        self.size -= 1;
        Some(frame)
    }

    /// Returns every cached segment to the buddy pools.
    fn flush(&mut self, guard: &DisabledLocalIrqGuard) {
        while let Some(addr) = self.pop_front() {
            super::pools::dealloc(guard, [(addr, Self::segment_size())].into_iter());
        }
    }
}

impl CacheOfSizes {
    fn publish(&self, guard: &DisabledLocalIrqGuard, nr_frames: usize) {
        let (index, len) = match nr_frames {
            1 => (0, self.cache1.size),
            2 => (1, self.cache2.size),
            3 => (2, self.cache3.size),
            4 => (3, self.cache4.size),
            16 => (4, self.cache16.size),
            _ => return,
        };
        SIZES.get_with(guard)[index].store(len, Ordering::Relaxed);
    }

    const fn new() -> Self {
        Self {
            cache1: CacheArray::new(),
            cache2: CacheArray::new(),
            cache3: CacheArray::new(),
            cache4: CacheArray::new(),
            cache16: CacheArray::new(),
        }
    }
}

pub(super) fn alloc(guard: &DisabledLocalIrqGuard, layout: Layout) -> Option<Paddr> {
    let nr_frames = layout.size() / PAGE_SIZE;
    if layout.align() > layout.size() {
        return super::pools::alloc(guard, layout);
    }

    let cache_cell = CACHE.get_with(guard);
    let mut cache = cache_cell.borrow_mut();

    let result = match nr_frames {
        1 => cache.cache1.alloc(guard),
        2 => cache.cache2.alloc(guard),
        3 => cache.cache3.alloc(guard),
        4 => cache.cache4.alloc(guard),
        16 => cache.cache16.alloc(guard),
        _ => return super::pools::alloc(guard, layout),
    };
    cache.publish(guard, nr_frames);
    result
}

pub(super) fn alloc_in(
    guard: &DisabledLocalIrqGuard,
    layout: Layout,
    paddr_range: Range<Paddr>,
) -> Option<Paddr> {
    // A bounded allocation must consider frames previously returned to the
    // current CPU's small-object caches. Reclaim them into the buddy pools so
    // adjacent cached frames can coalesce before the range search.
    let cache_cell = CACHE.get_with(guard);
    let mut cache = cache_cell.borrow_mut();
    cache.cache1.flush(guard);
    cache.cache2.flush(guard);
    cache.cache3.flush(guard);
    cache.cache4.flush(guard);
    for size in 1..=4 {
        cache.publish(guard, size);
    }
    drop(cache);

    super::pools::alloc_in(guard, layout, paddr_range)
}

pub(super) fn dealloc(guard: &DisabledLocalIrqGuard, addr: Paddr, size: usize) {
    let nr_frames = size / PAGE_SIZE;
    if nr_frames > 4 && nr_frames != 16 {
        super::pools::dealloc(guard, [(addr, size)].into_iter());
        return;
    }

    let cache_cell = CACHE.get_with(guard);
    let mut cache = cache_cell.borrow_mut();

    match nr_frames {
        1 => cache.cache1.dealloc(guard, addr),
        2 => cache.cache2.dealloc(guard, addr),
        3 => cache.cache3.dealloc(guard, addr),
        4 => cache.cache4.dealloc(guard, addr),
        16 => cache.cache16.dealloc(guard, addr),
        _ => super::pools::dealloc(guard, [(addr, size)].into_iter()),
    }
    cache.publish(guard, nr_frames);
}

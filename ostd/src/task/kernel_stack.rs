// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::Ordering;

use crate::{
    arch::mm::tlb_flush_addr_range,
    cpu::{AtomicCpuSet, CpuSet, PinCurrentCpu},
    impl_frame_meta_for,
    irq::DisabledLocalIrqGuard,
    mm::{
        FrameAllocOptions, PAGE_SIZE,
        kspace::kvirt_area::KVirtArea,
        page_prop::{CachePolicy, PageFlags, PageProperty, PrivilegedPageFlags},
    },
    prelude::*,
    sync::SpinLock,
};

/// Maximum number of pre-mapped kernel stacks cached for fast task creation (`fork`/`clone`).
const KERNEL_STACK_POOL_CAP: usize = 32;

static KERNEL_STACK_POOL: SpinLock<Vec<KernelStackInner>> = SpinLock::new(Vec::new());

/// The kernel stack size of a task, specified in pages.
///
/// By default, we choose a rather large stack size.
/// OSTD users can choose a smaller size by specifying
/// the `OSTD_TASK_STACK_SIZE_IN_PAGES` environment variable
/// at build time.
const STACK_SIZE_IN_PAGES: u32 =
    if let Some(size_str) = option_env!("OSTD_TASK_STACK_SIZE_IN_PAGES") {
        match u32::from_str_radix(size_str, 10) {
            Ok(size) => size,
            Err(_) => panic!(
                "The environment variable `OSTD_TASK_STACK_SIZE_IN_PAGES` \
                    specifies an invalid value"
            ),
        }
    } else {
        DEFAULT_STACK_SIZE_IN_PAGES
    };

/// The default kernel stack size of a task, specified in pages.
const DEFAULT_STACK_SIZE_IN_PAGES: u32 = 128;

const KERNEL_STACK_SIZE: usize = STACK_SIZE_IN_PAGES as usize * PAGE_SIZE;

#[derive(Debug)]
struct KernelStackInner {
    kvirt_area: KVirtArea,
    tlb_coherent: AtomicCpuSet,
    end_vaddr: Vaddr,
}

#[derive(Debug)]
pub(super) struct KernelStack(Option<KernelStackInner>);

#[derive(Debug, Default)]
struct KernelStackMeta;

impl_frame_meta_for!(KernelStackMeta);

impl Drop for KernelStack {
    fn drop(&mut self) {
        if let Some(inner) = self.0.take() {
            let mut pool = KERNEL_STACK_POOL.lock();
            if pool.len() < KERNEL_STACK_POOL_CAP {
                pool.push(inner);
            }
            // Otherwise `inner` drops outside the lock? Drop after unlock to avoid
            // holding the pool lock while unmapping frames.
            else {
                drop(pool);
                drop(inner);
            }
        }
    }
}

impl KernelStack {
    /// Generates a kernel stack with guard pages, reusing a cached stack from
    /// the pool when available to avoid 128-page frame allocation, kernel PTE
    /// mapping, and TLB invalidation on every `fork`/`clone`.
    pub(super) fn new_with_guard_page() -> Result<Self> {
        if let Some(inner) = KERNEL_STACK_POOL.lock().pop() {
            return Ok(Self(Some(inner)));
        }

        // Stack pages are mapped individually into the kernel virtual area, so
        // requiring a single physically contiguous segment of 128 pages causes
        // spurious NoMemory failures under fragmentation. Allocate order-0
        // frames individually; dropping `frames` rolls back partial failures.
        let mut alloc_opts = FrameAllocOptions::new();
        alloc_opts.zeroed(false);
        let mut pages: Vec<_> = Vec::with_capacity(KERNEL_STACK_SIZE / PAGE_SIZE);
        for _ in 0..(KERNEL_STACK_SIZE / PAGE_SIZE) {
            pages.push(alloc_opts.alloc_frame_with(KernelStackMeta)?);
        }
        let prop = PageProperty {
            flags: PageFlags::RW,
            cache: CachePolicy::Writeback,
            priv_flags: PrivilegedPageFlags::empty(),
        };
        let new_kvirt_area = KVirtArea::map_frames(
            KERNEL_STACK_SIZE + 4 * PAGE_SIZE,
            2 * PAGE_SIZE,
            pages.into_iter(),
            prop,
        );
        let mapped_start = new_kvirt_area.range().start + 2 * PAGE_SIZE;
        let mapped_end = mapped_start + KERNEL_STACK_SIZE;
        Ok(Self(Some(KernelStackInner {
            kvirt_area: new_kvirt_area,
            tlb_coherent: AtomicCpuSet::new(CpuSet::new_empty()),
            end_vaddr: mapped_end,
        })))
    }

    /// Flushes the TLB for the current CPU if necessary.
    pub(super) fn flush_tlb(&self, irq_guard: &DisabledLocalIrqGuard) {
        let inner = self.0.as_ref().unwrap();
        let cur_cpu = irq_guard.current_cpu();
        if !inner.tlb_coherent.contains(cur_cpu, Ordering::Relaxed) {
            tlb_flush_addr_range(&inner.kvirt_area.range());
            inner.tlb_coherent.add(cur_cpu, Ordering::Relaxed);
        }
    }

    pub(super) fn end_vaddr(&self) -> Vaddr {
        self.0.as_ref().unwrap().end_vaddr
    }
}

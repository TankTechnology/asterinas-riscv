// SPDX-License-Identifier: MPL-2.0

//! Contention when acquiring the context of a task migrating between CPUs.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::{arch, cpu::CpuId, cpu_local, irq::DisabledLocalIrqGuard};

struct Counters {
    waiting: AtomicBool,
    waits: AtomicU64,
    total_ticks: AtomicU64,
    max_ticks: AtomicU64,
}

cpu_local! {
    static HANDOFF: Counters = Counters {
        waiting: AtomicBool::new(false),
        waits: AtomicU64::new(0),
        total_ticks: AtomicU64::new(0),
        max_ticks: AtomicU64::new(0),
    };
}

/// Waits for the previous CPU to save the context and claims it before returning.
/// Local IRQs are disabled. Avoid console writes, allocations and locks here.
#[cold]
pub(super) fn wait_for_context(in_use: &AtomicBool, guard: &DisabledLocalIrqGuard) {
    let start = arch::read_tsc();
    let counters = HANDOFF.get_with(guard);
    counters.waiting.store(true, Ordering::Relaxed);
    loop {
        // Poll with shared loads instead of repeatedly taking ownership of
        // the cache line that the previous CPU needs to release.
        while in_use.load(Ordering::Relaxed) {
            core::hint::spin_loop();
        }
        if in_use
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            break;
        }
    }
    // Both samples are on the receiving CPU. Account for counter wraparound.
    let ticks = arch::read_tsc().wrapping_sub(start);
    counters.waiting.store(false, Ordering::Relaxed);
    counters.waits.fetch_add(1, Ordering::Relaxed);
    counters.total_ticks.fetch_add(ticks, Ordering::Relaxed);
    counters.max_ticks.fetch_max(ticks, Ordering::Relaxed);
}

/// Task handoff contention on one receiving CPU since boot.
#[derive(Clone, Copy, Debug)]
pub struct HandoffStats {
    /// Whether this CPU is currently waiting for a task context.
    pub waiting: bool,
    /// Number of completed waits, independent of the number of spin iterations.
    pub waits: u64,
    /// Cumulative wait time in timestamp counter ticks.
    pub total_ticks: u64,
    /// Longest completed wait in timestamp counter ticks.
    pub max_ticks: u64,
}

/// Samples each counter independently without interrupting the target CPU.
/// A handoff may finish between reads. The counters do not synchronize tasks.
pub fn handoff_stats(cpu: CpuId) -> HandoffStats {
    let counters = HANDOFF.get_on_cpu(cpu);
    HandoffStats {
        waiting: counters.waiting.load(Ordering::Relaxed),
        waits: counters.waits.load(Ordering::Relaxed),
        total_ticks: counters.total_ticks.load(Ordering::Relaxed),
        max_ticks: counters.max_ticks.load(Ordering::Relaxed),
    }
}

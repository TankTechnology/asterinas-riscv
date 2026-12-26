// SPDX-License-Identifier: MPL-2.0

use core::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Duration,
};

use ostd::irq::DisabledLocalIrqGuard;

use super::PosixThread;

/// Scheduled time not yet charged to the process and thread clocks.
///
/// Only the running thread and its timer interrupt access this state. Local
/// IRQ exclusion serializes them, and the scheduler orders migrations. Use
/// relaxed atomics because interrupts cannot access task-local data. Avoid
/// a shared process counter update on each user/kernel transition.
#[derive(Default)]
pub(crate) struct CpuTime {
    start: AtomicU64,
    user_start: AtomicU64,
    user_ticks: AtomicU64,
}

impl CpuTime {
    pub(crate) fn resume(&self, _guard: &DisabledLocalIrqGuard) {
        self.start.store(ostd::arch::read_cycle(), Relaxed);
    }

    pub(crate) fn enter_user(&self, _guard: &DisabledLocalIrqGuard) {
        self.user_start.store(ostd::arch::read_cycle(), Relaxed);
    }

    pub(crate) fn leave_user(&self, _guard: &DisabledLocalIrqGuard) {
        let elapsed = ostd::arch::read_cycle().saturating_sub(self.user_start.load(Relaxed));
        self.user_ticks.store(
            self.user_ticks.load(Relaxed).saturating_add(elapsed),
            Relaxed,
        );
    }

    fn split(&self, now: u64) -> (u64, u64) {
        let start = self.start.load(Relaxed);
        self.start.store(now, Relaxed);
        if start == 0 {
            return (0, 0);
        }
        let total = now.saturating_sub(start);
        let user = self.user_ticks.load(Relaxed).min(total);
        self.user_ticks.store(0, Relaxed);
        (user, total - user)
    }

    pub(crate) fn flush(&self, _guard: &DisabledLocalIrqGuard, thread: &PosixThread) {
        let (user, kernel) = self.split(ostd::arch::read_cycle());
        let freq = ostd::arch::cycle_freq();
        let duration = |ticks: u64| {
            let ns = u128::from(ticks) * 1_000_000_000 / u128::from(freq);
            Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
        };
        let (user, kernel) = (duration(user), duration(kernel));
        thread.prof_clock().charge(user, kernel);
        if let Some(process) = thread.weak_process().upgrade() {
            process.prof_clock().charge(user, kernel);
        }
    }
}

#[cfg(ktest)]
mod cpu_time_tests {
    use ostd::prelude::ktest;

    use super::{CpuTime, Relaxed};

    #[ktest]
    fn split_cpu_intervals_at_ticks_and_switches() {
        let time = CpuTime::default();
        assert_eq!(time.split(100), (0, 0));
        time.user_ticks.store(17, Relaxed);
        assert_eq!(time.split(120), (17, 3));
        assert_eq!(time.split(125), (0, 5));
        time.start.store(500, Relaxed);
        time.user_ticks.store(10, Relaxed);
        assert_eq!(time.split(510), (10, 0));
    }
}

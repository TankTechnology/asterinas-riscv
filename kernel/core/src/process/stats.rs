// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicU64, Ordering};

use aster_util::per_cpu_counter::PerCpuCounter;
use ostd::task::scheduler::SwitchCause;
use spin::Once;

pub(super) static PROCESS_CREATION_COUNTER: Once<PerCpuCounter> = Once::new();

/// Counts the number of processes ever created across all CPUs.
pub(crate) fn collect_process_creation_count() -> usize {
    PROCESS_CREATION_COUNTER.get().unwrap().sum_all_cpus()
}

/// Resource events charged to a task or accumulated over a process family.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UsageCounts {
    pub(crate) minor_faults: u64,
    pub(crate) major_faults: u64,
    pub(crate) voluntary: u64,
    pub(crate) involuntary: u64,
}

impl core::ops::AddAssign for UsageCounts {
    fn add_assign(&mut self, rhs: Self) {
        self.minor_faults += rhs.minor_faults;
        self.major_faults += rhs.major_faults;
        self.voluntary += rhs.voluntary;
        self.involuntary += rhs.involuntary;
    }
}

#[derive(Debug, Default)]
pub(crate) struct TaskUsageCounts {
    minor_faults: AtomicU64,
    major_faults: AtomicU64,
    voluntary: AtomicU64,
    involuntary: AtomicU64,
}

impl TaskUsageCounts {
    pub(crate) fn snapshot(&self) -> UsageCounts {
        UsageCounts {
            minor_faults: self.minor_faults.load(Ordering::Relaxed),
            major_faults: self.major_faults.load(Ordering::Relaxed),
            voluntary: self.voluntary.load(Ordering::Relaxed),
            involuntary: self.involuntary.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn record_fault(&self, major: bool) {
        let counter = if major {
            &self.major_faults
        } else {
            &self.minor_faults
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn record(&self, cause: SwitchCause) {
        let counter = match cause {
            SwitchCause::Blocked => &self.voluntary,
            SwitchCause::Runnable => &self.involuntary,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) fn init() {
    use super::posix_thread::AsPosixThread;
    use crate::thread::AsThread;

    ostd::task::scheduler::inject_switch_accounting(|task, cause| {
        if let Some(thread) = task.as_thread()
            && !thread.is_exited()
            && let Some(posix) = thread.as_posix_thread()
        {
            posix.usage.record(cause);
        }
    });
    PROCESS_CREATION_COUNTER.call_once(PerCpuCounter::new);
}

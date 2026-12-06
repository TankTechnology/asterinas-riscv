// SPDX-License-Identifier: MPL-2.0

//! Per-device I/O counters behind `/proc/diskstats` and `/sys/block/*/stat`.

use core::{fmt, time::Duration};

use aster_time::read_monotonic_time;
use ostd::sync::{LocalIrqDisabled, SpinLock};

use crate::bio::BioType;

#[derive(Debug)]
pub struct IoStats {
    // Submission and completion can occur on different CPUs. Update queue
    // depth, elapsed time, and completion totals within the same lock.
    state: SpinLock<IoStatsState, LocalIrqDisabled>,
}

impl Default for IoStats {
    fn default() -> Self {
        Self {
            state: SpinLock::new(IoStatsState::default()),
        }
    }
}

#[derive(Debug, Default)]
struct IoStatsState {
    totals: IoStatsSnapshot,
    last_update: Duration,
}

/// One device's counters. Timings use nanoseconds internally so that
/// multiple requests shorter than a millisecond still accumulate.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IoStatsSnapshot {
    pub reads: u64,
    pub read_sectors: u64,
    pub read_nanos: u64,
    pub writes: u64,
    pub write_sectors: u64,
    pub write_nanos: u64,
    pub in_flight: u64,
    pub busy_nanos: u64,
    pub weighted_nanos: u64,
    pub flushes: u64,
    pub flush_nanos: u64,
}

impl fmt::Display for IoStatsSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NANOS_PER_MILLI: u64 = 1_000_000;

        // Merges and discards are unavailable. Reserve their standard columns.
        write!(
            f,
            "{} 0 {} {} {} 0 {} {} {} {} {} 0 0 0 0 {} {}",
            self.reads,
            self.read_sectors,
            self.read_nanos / NANOS_PER_MILLI,
            self.writes,
            self.write_sectors,
            self.write_nanos / NANOS_PER_MILLI,
            self.in_flight,
            self.busy_nanos / NANOS_PER_MILLI,
            self.weighted_nanos / NANOS_PER_MILLI,
            self.flushes,
            self.flush_nanos / NANOS_PER_MILLI,
        )
    }
}

impl IoStats {
    /// A request begins submitting to this device.
    pub(crate) fn begin(&self) -> Duration {
        let mut state = self.state.lock();
        let now = read_monotonic_time();
        state.begin_at(now);
        now
    }

    /// A request has completed or failed to enqueue.
    pub(crate) fn finish(&self, started: Duration, type_: BioType, sectors: u64, completed: bool) {
        let mut state = self.state.lock();
        state.finish_at(read_monotonic_time(), started, type_, sectors, completed);
    }

    pub fn snapshot(&self) -> IoStatsSnapshot {
        let mut state = self.state.lock();
        state.advance_to(read_monotonic_time());
        state.totals
    }
}

impl IoStatsState {
    fn advance_to(&mut self, now: Duration) {
        let elapsed = nanos(now.saturating_sub(self.last_update));
        self.last_update = self.last_update.max(now);

        let totals = &mut self.totals;
        if totals.in_flight != 0 {
            totals.busy_nanos = totals.busy_nanos.saturating_add(elapsed);
            totals.weighted_nanos = totals
                .weighted_nanos
                .saturating_add(elapsed.saturating_mul(totals.in_flight));
        }
    }

    fn begin_at(&mut self, now: Duration) {
        self.advance_to(now);
        self.totals.in_flight += 1;
    }

    fn finish_at(
        &mut self,
        now: Duration,
        started: Duration,
        type_: BioType,
        sectors: u64,
        completed: bool,
    ) {
        self.advance_to(now);
        let totals = &mut self.totals;
        totals.in_flight -= 1;
        if !completed {
            return;
        }

        let elapsed = nanos(now.saturating_sub(started));
        match type_ {
            BioType::Read => {
                totals.reads += 1;
                totals.read_sectors += sectors;
                totals.read_nanos = totals.read_nanos.saturating_add(elapsed);
            }
            BioType::Write => {
                totals.writes += 1;
                totals.write_sectors += sectors;
                totals.write_nanos = totals.write_nanos.saturating_add(elapsed);
            }
            BioType::Flush => {
                totals.flushes += 1;
                totals.flush_nanos = totals.flush_nanos.saturating_add(elapsed);
            }
        }
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn overlapping_requests_weight_queue_time_without_double_counting_busy_time() {
        let ms = Duration::from_millis;
        let mut state = IoStatsState::default();
        state.begin_at(ms(1));
        state.begin_at(ms(2));
        state.finish_at(ms(3), ms(1), BioType::Read, 8, true);
        state.advance_to(ms(4));
        assert_eq!(state.totals.in_flight, 1);
        assert_eq!(state.totals.busy_nanos, nanos(ms(3)));
        assert_eq!(state.totals.weighted_nanos, nanos(ms(4)));

        state.finish_at(ms(5), ms(2), BioType::Write, 16, true);
        state.advance_to(ms(20));
        assert_eq!(state.totals.in_flight, 0);
        assert_eq!(state.totals.busy_nanos, nanos(ms(4)));
        assert_eq!(state.totals.weighted_nanos, nanos(ms(5)));
        assert_eq!(state.totals.read_nanos, nanos(ms(2)));
        assert_eq!(state.totals.write_nanos, nanos(ms(3)));
        assert_eq!(
            alloc::format!("{}", state.totals),
            "1 0 8 2 1 0 16 3 0 4 5 0 0 0 0 0 0"
        );
    }

    #[ktest]
    fn rejected_requests_balance_queue_depth_without_counting_completions() {
        let ms = Duration::from_millis;
        let mut state = IoStatsState::default();
        state.begin_at(ms(1));
        state.finish_at(ms(2), ms(1), BioType::Read, 8, false);
        assert_eq!(state.totals.in_flight, 0);
        assert_eq!(state.totals.reads, 0);
        assert_eq!(state.totals.read_nanos, 0);

        state.begin_at(ms(3));
        state.finish_at(ms(4), ms(3), BioType::Flush, 0, true);
        assert_eq!(state.totals.flushes, 1);
        assert_eq!(state.totals.flush_nanos, nanos(ms(1)));
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Per-device BIO accounting for diskstats and the sysfs stat attribute.
//!
//! The unit is a BIO, before driver-specific merging. There is no discard
//! operation or merge accounting at this layer. Durations use timer ticks.

use core::fmt;

use ostd::{
    sync::{LocalIrqDisabled, SpinLock},
    timer::Jiffies,
};

use crate::{BlockDevice, bio::BioType, prelude::*};

/// Counters belong to a device instance, never to a reusable device number.
#[derive(Clone, Debug)]
pub struct IoStats(Arc<SpinLock<Counters, LocalIrqDisabled>>);

impl Default for IoStats {
    fn default() -> Self {
        Self(Arc::new(SpinLock::new(Counters::default())))
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Counters {
    reads: Operations,
    writes: Operations,
    flushes: Operations,
    active: u64,
    last_update: u64,
    busy_ms: u64,
    weighted_ms: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct Operations {
    count: u64,
    sectors: u64,
    millis: u64,
}

fn now_ms() -> u64 {
    Jiffies::elapsed().as_duration().as_millis() as u64
}

impl Counters {
    fn advance(&mut self, now: u64) {
        let elapsed = now.saturating_sub(self.last_update);
        if self.active != 0 {
            self.busy_ms += elapsed;
            self.weighted_ms += elapsed * self.active;
        }
        self.last_update = now;
    }

    fn complete(&mut self, ty: BioType, sectors: u64, millis: u64) {
        let ops = match ty {
            BioType::Read => &mut self.reads,
            BioType::Write => &mut self.writes,
            BioType::Flush => &mut self.flushes,
        };
        ops.count += 1;
        ops.sectors += sectors;
        ops.millis += millis;
    }
}

impl IoStats {
    fn snapshot(&self) -> Counters {
        let guard = self.0.lock();
        let mut snapshot = *guard;
        snapshot.advance(now_ms());
        snapshot
    }
}

impl fmt::Display for IoStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Do not hold the IRQ lock while printing to a user buffer.
        let s = self.snapshot();
        write!(
            f,
            "{} 0 {} {} {} 0 {} {} {} {} {} 0 0 0 0 {} {}",
            s.reads.count,
            s.reads.sectors,
            s.reads.millis,
            s.writes.count,
            s.writes.sectors,
            s.writes.millis,
            s.active,
            s.busy_ms,
            s.weighted_ms,
            s.flushes.count,
            s.flushes.millis,
        )
    }
}

/// Follows the submitted BIO through forwarding, rejection and completion.
/// A partition forwards the same BIO, so attach both counters just once.
pub(super) struct InFlight {
    targets: [Option<IoStats>; 2],
    start: u64,
}

impl InFlight {
    pub(super) fn begin(device: &dyn BlockDevice) -> Self {
        let targets = [
            device.io_stats().cloned(),
            device.whole_disk().and_then(BlockDevice::io_stats).cloned(),
        ];
        let start = now_ms();
        for stats in targets.iter().flatten() {
            let mut counters = stats.0.lock();
            counters.advance(now_ms());
            counters.active += 1;
        }
        Self { targets, start }
    }

    pub(super) fn finish(&mut self, ty: BioType, sectors: u64) {
        for slot in &mut self.targets {
            if let Some(stats) = slot.take() {
                let mut counters = stats.0.lock();
                let now = now_ms();
                counters.advance(now);
                counters.active -= 1;
                counters.complete(ty, sectors, now.saturating_sub(self.start));
            }
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        // Includes a failed enqueue where the driver drops the request.
        for stats in self.targets.iter().flatten() {
            let mut counters = stats.0.lock();
            counters.advance(now_ms());
            counters.active -= 1;
        }
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Accounts wall time spent with at least one outstanding resource stall.

use core::time::Duration;

use ostd::{
    sync::{LocalIrqDisabled, SpinLock, WaitQueue},
    timer::Jiffies,
};

use crate::time::wait::WaitTimeout;

const SECOND_US: u64 = 1_000_000;
const WINDOWS: [usize; 3] = [10, 60, 300];
const HISTORY_SECONDS: usize = 301;

pub(crate) static CPU: Pressure = Pressure::new();
pub(crate) static MEMORY: Pressure = Pressure::new();
pub(crate) static IO: Pressure = Pressure::new();

pub(crate) struct Pressure(SpinLock<History, LocalIrqDisabled>);

struct History {
    last_us: u64,
    total_us: u64,
    waiters: u32,
    cpu_waiting: u64,
    buckets: [u32; HISTORY_SECONDS],
}

impl Pressure {
    const fn new() -> Self {
        Self(SpinLock::new(History {
            last_us: 0,
            total_us: 0,
            waiters: 0,
            cpu_waiting: 0,
            buckets: [0; HISTORY_SECONDS],
        }))
    }

    fn wait(&self, start: bool) {
        let mut history = self.0.lock();
        history.advance();
        if start {
            history.waiters += 1;
        } else {
            history.waiters -= 1;
        }
    }

    pub(crate) fn read(&self) -> ([u64; 3], u64) {
        let mut history = self.0.lock();
        history.advance();
        let last_second = (history.last_us / SECOND_US) as usize;
        let averages = WINDOWS.map(|window| {
            let mut sum = 0;
            for delta in 0..window {
                if let Some(second) = last_second.checked_sub(delta) {
                    sum += u64::from(history.buckets[second % HISTORY_SECONDS]);
                }
            }
            if let Some(second) = last_second.checked_sub(window) {
                let oldest = u64::from(history.buckets[second % HISTORY_SECONDS]);
                sum += oldest * (SECOND_US - history.last_us % SECOND_US) / SECOND_US;
            }
            (sum * 10000 / (window as u64 * SECOND_US)).min(10000)
        });
        (averages, history.total_us)
    }
}

impl History {
    fn advance(&mut self) {
        let now = Jiffies::elapsed().as_duration().as_micros() as u64;
        let now = now.max(self.last_us);
        let stalled = self.waiters != 0 || self.cpu_waiting != 0;
        let elapsed = now - self.last_us;
        if stalled {
            self.total_us += elapsed;
        }

        let max_range = (HISTORY_SECONDS - 1) as u64 * SECOND_US;
        if elapsed >= max_range {
            self.buckets.fill(0);
            self.last_us = (now - max_range) / SECOND_US * SECOND_US;
        }
        let mut cursor = self.last_us;
        while cursor < now {
            let second = cursor / SECOND_US;
            let finish = now.min((second + 1) * SECOND_US);
            let bucket = &mut self.buckets[second as usize % HISTORY_SECONDS];
            if cursor % SECOND_US == 0 {
                *bucket = 0;
            }
            if stalled {
                *bucket += (finish - cursor) as u32;
            }
            cursor = finish;
        }
        // A snapshot exactly at a rollover sees an empty new bucket.
        if now != self.last_us && now.is_multiple_of(SECOND_US) {
            self.buckets[(now / SECOND_US) as usize % HISTORY_SECONDS] = 0;
        }
        self.last_us = now;
    }
}

pub(crate) fn cpu_queue_changed(cpu: usize, waiting: bool) {
    let Some(bit) = 1u64.checked_shl(cpu as u32) else {
        return;
    };
    let mut history = CPU.0.lock();
    if (history.cpu_waiting & bit != 0) == waiting {
        return;
    }
    history.advance();
    if waiting {
        history.cpu_waiting |= bit;
    } else {
        history.cpu_waiting &= !bit;
    }
}

pub(crate) fn throttle_memory_high() {
    MEMORY.wait(true);

    // A short, bounded delay is applied on the user-return path. The page
    // fault path may still hold VM locks and cannot sleep.
    let queue = WaitQueue::new();
    let delay = Duration::from_millis(2);
    let _: crate::prelude::Result<()> = queue.wait_until_or_timeout(|| None, &delay);

    MEMORY.wait(false);
}

pub(crate) fn init() {
    use crate::process::posix_thread::AsPosixThread;

    aster_block::bio::inject_bio_wait_hook(|start| {
        if let Some(task) = ostd::task::Task::current()
            && task.as_posix_thread().is_some()
        {
            IO.wait(start);
        }
    });
}

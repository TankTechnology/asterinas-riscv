// SPDX-License-Identifier: MPL-2.0

//! Logical I/O is charged once per successful user syscall. Block I/O is
//! charged to the submitting thread after enqueue succeeds. This includes
//! metadata requests, but does not attribute writeback by kernel workers to
//! the original writer. The page cache does not track cancelled writes.

use core::sync::atomic::{AtomicU64, Ordering};

use aster_block::bio::BioType;
use aster_util::per_cpu_counter::PerCpuCounter;
use ostd::{cpu::CpuId, task::Task};
use spin::Once;

use super::posix_thread::AsPosixThread;

/// Plain counters for accumulating live, retired and reaped task usage.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct IoCounts {
    pub(crate) rchar: u64,
    pub(crate) wchar: u64,
    pub(crate) syscr: u64,
    pub(crate) syscw: u64,
    pub(crate) read_bytes: u64,
    pub(crate) write_bytes: u64,
}

impl core::ops::AddAssign for IoCounts {
    fn add_assign(&mut self, rhs: Self) {
        self.rchar = self.rchar.wrapping_add(rhs.rchar);
        self.wchar = self.wchar.wrapping_add(rhs.wchar);
        self.syscr = self.syscr.wrapping_add(rhs.syscr);
        self.syscw = self.syscw.wrapping_add(rhs.syscw);
        self.read_bytes = self.read_bytes.wrapping_add(rhs.read_bytes);
        self.write_bytes = self.write_bytes.wrapping_add(rhs.write_bytes);
    }
}

#[derive(Debug, Default)]
pub(crate) struct TaskIo {
    rchar: AtomicU64,
    wchar: AtomicU64,
    syscr: AtomicU64,
    syscw: AtomicU64,
    read_bytes: AtomicU64,
    write_bytes: AtomicU64,
}

impl TaskIo {
    #[inline(always)]
    pub(crate) fn read(&self, bytes: usize) {
        // Single-writer per-task counters: plain load+store avoids two atomic RMWs per syscall.
        self.rchar.store(
            self.rchar
                .load(Ordering::Relaxed)
                .wrapping_add(bytes as u64),
            Ordering::Relaxed,
        );
        self.syscr.store(
            self.syscr.load(Ordering::Relaxed).wrapping_add(1),
            Ordering::Relaxed,
        );
    }

    #[inline(always)]
    pub(crate) fn write(&self, bytes: usize) {
        self.wchar.store(
            self.wchar
                .load(Ordering::Relaxed)
                .wrapping_add(bytes as u64),
            Ordering::Relaxed,
        );
        self.syscw.store(
            self.syscw.load(Ordering::Relaxed).wrapping_add(1),
            Ordering::Relaxed,
        );
    }

    // Each counter is independent. A running thread can progress during a read.
    pub(crate) fn snapshot(&self) -> IoCounts {
        IoCounts {
            rchar: self.rchar.load(Ordering::Relaxed),
            wchar: self.wchar.load(Ordering::Relaxed),
            syscr: self.syscr.load(Ordering::Relaxed),
            syscw: self.syscw.load(Ordering::Relaxed),
            read_bytes: self.read_bytes.load(Ordering::Relaxed),
            write_bytes: self.write_bytes.load(Ordering::Relaxed),
        }
    }
}

#[derive(Default)]
struct BlockCounters {
    reads: PerCpuCounter,
    writes: PerCpuCounter,
}

static BLOCK: Once<BlockCounters> = Once::new();

pub(super) fn init() {
    BLOCK.call_once(BlockCounters::default);
    aster_block::bio::inject_accounting_hook(record_block_io);
}

fn record_block_io(op: BioType, bytes: usize) {
    let counts = BLOCK.get().unwrap();
    let global = match op {
        BioType::Read => &counts.reads,
        BioType::Write => &counts.writes,
        BioType::Flush => return,
    };
    global.add_on_cpu(CpuId::current_racy(), bytes as isize);
    if let Some(task) = Task::current()
        && let Some(thread) = task.as_posix_thread()
    {
        let io = &thread.usage.io;
        let counter = match op {
            BioType::Read => &io.read_bytes,
            BioType::Write => &io.write_bytes,
            BioType::Flush => unreachable!(),
        };
        counter.fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

/// Returns total read and write traffic in KiB, including kernel threads.
pub(crate) fn block_io_kib() -> (usize, usize) {
    let counts = BLOCK.get().unwrap();
    (
        counts.reads.sum_all_cpus() / 1024,
        counts.writes.sum_all_cpus() / 1024,
    )
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn counters_accumulate_independently() {
        let task = TaskIo::default();
        task.read(4096);
        task.read(0);
        task.write(16);
        task.read_bytes.store(512, Ordering::Relaxed);
        let other = TaskIo::default();
        other.write(32);
        other.write_bytes.store(1024, Ordering::Relaxed);
        let mut counts = task.snapshot();
        counts += other.snapshot();
        assert_eq!((counts.rchar, counts.wchar), (4096, 48));
        assert_eq!((counts.syscr, counts.syscw), (2, 2));
        assert_eq!((counts.read_bytes, counts.write_bytes), (512, 1024));
        assert_eq!(task.snapshot().wchar, 16);
    }
}

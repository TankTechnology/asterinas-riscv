// SPDX-License-Identifier: MPL-2.0

//! Periodic dirty-filesystem writeback sysctls and background kernel thread.
//!
//! Exposes `/proc/sys/vm/dirty_writeback_centisecs` and
//! `/proc/sys/vm/dirty_expire_centisecs`, and runs a periodic kernel thread
//! that flushes dirty filesystem state at the configured interval so power
//! resets do not lose long windows of cached metadata on unjournaled `ext2`.

use core::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

use aster_util::printer::VmPrinter;
use ostd::sync::WaitQueue;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps, read_u64_from},
        vfs::{file_system::sync_all_live_file_systems, inode::Inode},
    },
    prelude::*,
    thread::kernel_thread::ThreadOptions,
    time::wait::WaitTimeout,
};

/// Linux default writeback wakeup interval: 500 centiseconds (5 seconds).
///
/// Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/mm/page-writeback.c#L112>.
const DEFAULT_DIRTY_WRITEBACK_CENTISECS: u64 = 500;

/// Linux default dirty-expiration threshold: 3000 centiseconds (30 seconds).
///
/// Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/mm/page-writeback.c#L117>.
const DEFAULT_DIRTY_EXPIRE_CENTISECS: u64 = 3_000;

/// Upper bound (24 hours in centiseconds) to prevent arithmetic overflow.
const MAX_WRITEBACK_CENTISECS: u64 = 24 * 60 * 60 * 100;

const MILLIS_PER_CENTISEC: u64 = 10;

static DIRTY_WRITEBACK_CENTISECS: AtomicU64 = AtomicU64::new(DEFAULT_DIRTY_WRITEBACK_CENTISECS);
static DIRTY_EXPIRE_CENTISECS: AtomicU64 = AtomicU64::new(DEFAULT_DIRTY_EXPIRE_CENTISECS);
static WRITEBACK_CONFIG_WQ: WaitQueue = WaitQueue::new();
static WRITEBACK_KTHREAD_STARTED: AtomicBool = AtomicBool::new(false);

/// Spawns the periodic filesystem writeback kernel thread once during boot.
pub(crate) fn init_in_first_kthread() {
    if WRITEBACK_KTHREAD_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }

    ThreadOptions::new(periodic_writeback_loop).spawn();
    ThreadOptions::new(crate::fs::vfs::file_system::run_pagecache_reclaimer_loop).spawn();
}

fn periodic_writeback_loop() {
    loop {
        let interval_cs = DIRTY_WRITEBACK_CENTISECS.load(Ordering::Relaxed);
        if interval_cs == 0 {
            let _: u64 = WRITEBACK_CONFIG_WQ.wait_until(|| {
                let current = DIRTY_WRITEBACK_CENTISECS.load(Ordering::Relaxed);
                (current != 0).then_some(current)
            });
            continue;
        }

        let sleep_duration = Duration::from_millis(interval_cs.saturating_mul(MILLIS_PER_CENTISEC));
        let reconfigured = WRITEBACK_CONFIG_WQ
            .wait_until_or_timeout(
                || {
                    let current = DIRTY_WRITEBACK_CENTISECS.load(Ordering::Relaxed);
                    (current != interval_cs).then_some(())
                },
                &sleep_duration,
            )
            .is_ok();
        if reconfigured {
            continue;
        }

        let _ = sync_all_live_file_systems();
    }
}

/// Represents the inode at `/proc/sys/vm/dirty_writeback_centisecs`.
pub struct DirtyWritebackCentisecsFileOps;

impl DirtyWritebackCentisecsFileOps {
    pub fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOps for DirtyWritebackCentisecsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(
            printer,
            "{}",
            DIRTY_WRITEBACK_CENTISECS.load(Ordering::Relaxed)
        )?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let (val, read_bytes) = read_u64_from(reader)?;
        if val > MAX_WRITEBACK_CENTISECS {
            return_errno_with_message!(Errno::EINVAL, "dirty_writeback_centisecs is too large");
        }
        DIRTY_WRITEBACK_CENTISECS.store(val, Ordering::Relaxed);
        WRITEBACK_CONFIG_WQ.wake_all();
        Ok(read_bytes)
    }
}

/// Represents the inode at `/proc/sys/vm/dirty_expire_centisecs`.
pub struct DirtyExpireCentisecsFileOps;

impl DirtyExpireCentisecsFileOps {
    pub fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOps for DirtyExpireCentisecsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(
            printer,
            "{}",
            DIRTY_EXPIRE_CENTISECS.load(Ordering::Relaxed)
        )?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let (val, read_bytes) = read_u64_from(reader)?;
        if val > MAX_WRITEBACK_CENTISECS {
            return_errno_with_message!(Errno::EINVAL, "dirty_expire_centisecs is too large");
        }
        DIRTY_EXPIRE_CENTISECS.store(val, Ordering::Relaxed);
        Ok(read_bytes)
    }
}

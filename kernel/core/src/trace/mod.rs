// SPDX-License-Identifier: MPL-2.0

//! Kernel tracing support.
//!
//! The pieces:
//!
//! * [`kallsyms`] -- address to function name, filled in after linking.
//! * [`ring`] -- the per-CPU record ring.
//! * [`event`] -- the event registry and the enabled switches.
//! * the files under `/proc/trace` (in `fs::fs_impls::procfs::trace`) -- the
//!   reader and the controls.
//!
//! Event arguments are collected only when tracing or an attached program needs them.

pub mod event;
pub mod events;

use core::sync::atomic::{AtomicU32, Ordering};

/// Records are only emitted for this process id; `0` records every process.
///
/// The switch lives here instead of in each event so that every emitter gets
/// the filter for free, and emitters can check it before formatting.
static PID_FILTER: AtomicU32 = AtomicU32::new(0);

/// Restricts tracing to one process (`0` restores "every process").
pub(crate) fn set_pid_filter(pid: u32) {
    PID_FILTER.store(pid, Ordering::Relaxed);
}

/// Returns the process id the filter is set to (`0` means no filter).
pub(crate) fn pid_filter() -> u32 {
    PID_FILTER.load(Ordering::Relaxed)
}

/// Returns whether a record for `pid` should be emitted.
#[inline]
pub(crate) fn records_pid(pid: u32) -> bool {
    let filter = PID_FILTER.load(Ordering::Relaxed);
    filter == 0 || filter == pid
}
pub mod kallsyms;
pub mod profile;
pub mod ring;

/// Record an explicit function entry without instrumenting the tracing machinery itself.
#[inline]
#[inline(always)]
pub(crate) fn function_entry(name: &'static str) {
    let event = &events::ftrace::FUNCTION;
    if event.enabled() {
        let (pid, tid) = current_ids();
        if records_pid(pid) {
            event.trace(pid, tid, [0; 3], format_args!("func={name}"));
        }
    }
}

pub(crate) fn current_ids() -> (u32, u32) {
    ostd::task::Task::current()
        .map(|task| crate::thread::task_ids(&task))
        .unwrap_or((0, 0))
}

pub(crate) fn init() {
    profile::init();
    ostd::irq::inject_irq_hook(trace_irq_hook);
    aster_block::bio::inject_bio_hook(events::block::trace_hook);
}

fn trace_irq_hook(irq: u8, entering: bool) {
    use events::irq::{IRQ_HANDLER_ENTRY, IRQ_HANDLER_EXIT};

    let event = if entering {
        &IRQ_HANDLER_ENTRY
    } else {
        &IRQ_HANDLER_EXIT
    };
    if !event.enabled() {
        return;
    }
    let (pid, tid) = current_ids();
    if records_pid(pid) {
        // Interrupts may preempt a clock update. Use the same clock as the timer profiler.
        event.trace_at(
            pid,
            tid,
            [irq as u64, entering as u64, 0],
            format_args!("irq={irq}"),
            ostd::timer::Jiffies::elapsed().as_duration(),
        );
    }
}

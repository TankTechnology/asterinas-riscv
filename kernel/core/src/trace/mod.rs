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
//! Emitters use the [`trace_event!`] macro:
//!
//! ```rust,ignore
//! trace_event!(events::syscall::SYS_ENTER, pid, tid, [number, 0, 0], "nr={}", number);
//! ```
//!
//! The macro checks the event's switch first, so a disabled event costs one
//! relaxed load and a branch -- nothing is formatted and no lock is taken.

pub mod event;
pub mod events;

use core::sync::atomic::{AtomicU32, Ordering};

/// Records are only emitted for this process id; `0` records every process.
///
/// The switch lives here instead of in each event so that every emitter gets
/// the filter for free, and the `trace_event!` check stays one relaxed load.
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

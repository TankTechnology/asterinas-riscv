// SPDX-License-Identifier: MPL-2.0

//! `sched` events: context switches and wakeups.

use core::time::Duration;

use ostd::task::Task;

use crate::{thread::task_ids, trace::event::TraceEvent};

/// The subsystem name as it appears under `events/`.
pub const NAME: &str = "sched";

/// Emitted just before a task is switched to.
///
/// The record's own pid/tid are the task being switched *away from* (it is
/// still the current task at that point); the payload names the one that runs
/// next.
pub static SCHED_SWITCH: TraceEvent = TraceEvent::new(
    4,
    NAME,
    "sched_switch",
    "field:next_pid int; field:next_tid int",
);

/// Emitted when a sleeping task is made runnable (not when it is spawned).
pub static SCHED_WAKEUP: TraceEvent =
    TraceEvent::new(5, NAME, "sched_wakeup", "field:pid int; field:tid int");

pub(crate) fn trace_switch(next: &Task) {
    if !SCHED_SWITCH.enabled() {
        return;
    }
    let (pid, tid) = Task::current().map_or((0, 0), |task| task_ids(&task));
    let (next_pid, next_tid) = task_ids(next);
    if crate::trace::records_pid(pid) || crate::trace::records_pid(next_pid) {
        SCHED_SWITCH.trace(
            pid,
            tid,
            [next_pid.into(), next_tid.into(), 0],
            format_args!("next_pid={} next_tid={}", next_pid, next_tid),
        );
    }
}

pub(crate) fn trace_wakeup(target: (u32, u32), timestamp: Duration) {
    let (pid, tid) = Task::current().map_or((0, 0), |task| task_ids(&task));
    let (target_pid, target_tid) = target;
    if crate::trace::records_pid(pid) || crate::trace::records_pid(target_pid) {
        SCHED_WAKEUP.trace_at(
            pid,
            tid,
            [target_pid.into(), target_tid.into(), 0],
            format_args!("pid={} tid={}", target_pid, target_tid),
            timestamp,
        );
    }
}

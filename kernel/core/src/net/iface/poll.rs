// SPDX-License-Identifier: MPL-2.0

use alloc::sync::Arc;
use core::time::Duration;

use ostd::{debug, timer::Jiffies};

use super::{Iface, iter_all_ifaces};
use crate::{
    sched::{Nice, SchedPolicy},
    thread::kernel_thread::ThreadOptions,
    time::wait::WaitTimeout,
};

pub(in crate::net) fn init_in_first_kthread() {
    for iface in iter_all_ifaces() {
        spawn_background_poll_thread(iface.clone());
    }
}

pub(super) fn poll_ifaces() {
    for iface in iter_all_ifaces() {
        poll_iface(iface.as_ref());
    }
}

fn spawn_background_poll_thread(iface: Arc<Iface>) {
    let task_fn = move || {
        debug!("spawn background poll thread for {:?}", iface.name());

        let sched_poll = iface.sched_poll();
        let wait_queue = sched_poll.polling_wait_queue();

        loop {
            let next_poll_at_ms = wait_queue.wait_until(|| {
                if sched_poll.is_stopped() {
                    Some(None)
                } else {
                    sched_poll.next_poll_at_ms().map(Some)
                }
            });
            let Some(next_poll_at_ms) = next_poll_at_ms else {
                // The last namespace reference is gone and its sockets have closed.
                // No further poll will expire the remaining TCP timers.
                iface.retire_tcp_connections();
                break;
            };

            let now_as_ms = Jiffies::elapsed().as_duration().as_millis() as u64;

            // FIXME: Ideally, we should perform the `poll` just before `next_poll_at_ms`.
            // However, this approach may result in a spinning busy loop
            // if the `poll` operation yields no results.
            // To mitigate this issue,
            // we have opted to assign a high priority to the polling thread,
            // ensuring that the `poll` runs as soon as possible.
            // For a more in-depth discussion, please refer to the following link:
            // <https://github.com/asterinas/asterinas/pull/630#discussion_r1496817030>.
            if now_as_ms >= next_poll_at_ms {
                poll_iface(iface.as_ref());
                continue;
            }

            let duration = Duration::from_millis(next_poll_at_ms - now_as_ms);
            let _ = wait_queue.wait_until_or_timeout(
                // If `sched_poll.next_poll_at_ms()` changes to an earlier time, we will end the
                // waiting.
                || {
                    if sched_poll.is_stopped() {
                        Some(())
                    } else {
                        (sched_poll.next_poll_at_ms()? < next_poll_at_ms).then_some(())
                    }
                },
                &duration,
            );
        }
    };

    ThreadOptions::new(task_fn)
        .sched_policy(SchedPolicy::Fair(Nice::MIN))
        .spawn();
}

/// Spawns the background polling thread for a newly created interface.
pub(in crate::net) fn spawn_poll_thread(iface: Arc<Iface>) {
    spawn_background_poll_thread(iface);
}

pub(super) fn poll_iface(iface: &Iface) {
    crate::trace::function_entry("poll_iface");
    let event = &crate::trace::events::net::NET_POLL;
    if event.enabled() {
        let (pid, tid) = crate::trace::current_ids();
        if crate::trace::records_pid(pid) {
            event.trace(pid, tid, [0; 3], format_args!("iface={:?}", iface.name()));
        }
    }
    iface.poll();
}

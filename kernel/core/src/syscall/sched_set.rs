// SPDX-License-Identifier: MPL-2.0

use super::sched_getattr::LinuxSchedAttr;
use crate::{
    prelude::*,
    process::{
        ResourceType, UserNamespace, credentials::capabilities::CapSet, pid_table,
        posix_thread::AsPosixThread,
    },
    sched::SchedPolicy,
    security::lsm::hooks as lsm_hooks,
    thread::Tid,
};

/// Checks scheduling permissions and changes the policy under the same lock.
pub(super) fn update_sched_policy(
    tid: Tid,
    ctx: &Context,
    reset_on_fork: Option<bool>,
    update_fn: impl FnOnce(SchedPolicy, i32) -> Result<SchedPolicy>,
) -> Result<()> {
    if tid.cast_signed() < 0 {
        return Err(errno!(EINVAL, "negative thread ID"));
    }
    let other_thread = if tid == 0 {
        None
    } else {
        Some(
            pid_table::pid_table_mut()
                .get_thread(tid)
                .ok_or_else(|| errno!(ESRCH, "the target thread does not exist"))?,
        )
    };
    let thread = other_thread.as_deref().unwrap_or(ctx.thread);
    let target = thread.as_posix_thread().unwrap();
    let process = target
        .weak_process()
        .upgrade()
        .ok_or_else(|| errno!(ESRCH, "the target has exited"))?;
    let caller_uid = ctx.posix_thread.credentials().euid();
    let credentials = target.credentials();
    let same_owner = caller_uid == credentials.ruid() || caller_uid == credentials.euid();
    // Credential and namespace locks must precede the scheduler's spin lock.
    let capable = lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        UserNamespace::get_init_singleton().as_ref(),
        ctx.posix_thread,
        CapSet::SYS_NICE,
    ))
    .is_ok();
    let rt_limit = process
        .resource_limits()
        .get_rlimit(ResourceType::RLIMIT_RTPRIO)
        .get_cur();
    let nice_limit = process
        .resource_limits()
        .get_rlimit(ResourceType::RLIMIT_NICE)
        .get_cur();
    thread.sched_attr().update_policy(|old, reset| {
        let saved_nice = i32::from(thread.sched_attr().nice().value().get());
        let new = update_fn(*old, saved_nice)?;
        let previous = LinuxSchedAttr::try_from(*old)?;
        let requested = LinuxSchedAttr::try_from(new)?;
        // Linux permits unprivileged RT priority reductions, but not entry into
        // a different RT policy with a zero RLIMIT_RTPRIO.
        // Reference: Linux v6.12 kernel/sched/syscalls.c, user_check_sched_setscheduler.
        let rt_allowed = !matches!(new, SchedPolicy::RealTime { .. })
            || ((requested.sched_policy == previous.sched_policy || rt_limit != 0)
                && (requested.sched_priority <= previous.sched_priority
                    || u64::from(requested.sched_priority) <= rt_limit));
        let nice_allowed = match new {
            SchedPolicy::Fair(nice) | SchedPolicy::Batch(nice) => {
                let nice = i32::from(nice.value().get());
                nice >= saved_nice || (20 - nice) as u64 <= nice_limit
            }
            _ => true,
        };
        let clearing_reset = *reset && reset_on_fork == Some(false);
        if !capable && (!same_owner || !rt_allowed || !nice_allowed || clearing_reset) {
            return Err(errno!(
                EPERM,
                "changing scheduling parameters is not permitted"
            ));
        }
        if let Some(flag) = reset_on_fork {
            *reset = flag;
        }
        *old = new;
        Ok(())
    })
}

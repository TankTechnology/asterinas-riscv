// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::{
        ResourceType::RLIMIT_NICE, UserNamespace, credentials::capabilities::CapSet,
        posix_thread::AsPosixThread,
    },
    sched::Nice,
    security::lsm::hooks as lsm_hooks,
    syscall::get_priority::{PriorityTarget, get_threads},
    thread::Thread,
};

pub(super) fn sys_set_priority(
    which: i32,
    who: u32,
    prio: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let prio_target = PriorityTarget::new(which, who, ctx)?;
    let new_nice: Nice = {
        let nice_raw = prio.clamp(
            Nice::MIN.value().get() as i32,
            Nice::MAX.value().get() as i32,
        ) as i8;
        nice_raw.try_into().unwrap()
    };
    debug!(
        "set_priority: prio_target = {:?}, new_nice = {:?}",
        prio_target, new_nice
    );

    let threads = get_threads(prio_target, ctx)?;
    let mut error = None;
    for thread in &threads {
        if let Err(err) = set_priority_one(new_nice, thread, ctx) {
            error = Some(err);
        }
    }

    if let Some(err) = error {
        return Err(err);
    }

    Ok(SyscallReturn::Return(0))
}

fn set_priority_one(new_nice: Nice, thread: &Thread, ctx: &Context) -> Result<()> {
    let target = thread.as_posix_thread().unwrap();
    let process = target
        .weak_process()
        .upgrade()
        .ok_or(Error::new(Errno::ESRCH))?;
    let caller_uid = ctx.posix_thread.credentials().euid();
    let target_credentials = target.credentials();
    if caller_uid != target_credentials.ruid() && caller_uid != target_credentials.euid() {
        let target_user_ns = process.user_ns().lock().clone();
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            target_user_ns.as_ref(),
            ctx.posix_thread,
            CapSet::SYS_NICE,
        ))?;
    }
    let limit = process.resource_limits().get_rlimit(RLIMIT_NICE).get_cur();
    let may_raise =
        (20 - new_nice.value().get()) as u64 <= limit || check_nice_capability(ctx).is_ok();
    thread.sched_attr().set_nice(new_nice, |old| {
        if new_nice < old && !may_raise {
            return Err(errno!(EACCES, "the nice value reaches the resource limit"));
        }
        Ok(())
    })
}

/// Checks whether the caller has the `SYS_NICE` capability in the initial user namespace.
fn check_nice_capability(ctx: &Context) -> Result<()> {
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        UserNamespace::get_init_singleton().as_ref(),
        ctx.posix_thread,
        CapSet::SYS_NICE,
    ))
}

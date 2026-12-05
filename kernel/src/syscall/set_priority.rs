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

pub fn sys_set_priority(which: i32, who: u32, prio: i32, ctx: &Context) -> Result<SyscallReturn> {
    let target = PriorityTarget::new(which, who, ctx)?;
    let new_nice = prio.clamp(
        i32::from(Nice::MIN.value().get()),
        i32::from(Nice::MAX.value().get()),
    ) as i8;
    let new_nice = Nice::try_from(new_nice).unwrap();

    let mut result = Ok(SyscallReturn::Return(0));
    for thread in get_threads(target)? {
        if let Err(error) = set_priority_one(new_nice, &thread, ctx) {
            result = Err(error);
        }
    }
    result
}

fn set_priority_one(new_nice: Nice, thread: &Thread, ctx: &Context) -> Result<()> {
    let target = thread.as_posix_thread().ok_or(Error::new(Errno::ESRCH))?;
    let process = target
        .weak_process()
        .upgrade()
        .ok_or(Error::new(Errno::ESRCH))?;
    let caller_uid = ctx.posix_thread.credentials().euid();
    let same_owner = {
        let credentials = target.credentials();
        caller_uid == credentials.ruid() || caller_uid == credentials.euid()
    };
    if !same_owner {
        let user_ns = process.user_ns().lock().clone();
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            user_ns.as_ref(),
            ctx.posix_thread,
            CapSet::SYS_NICE,
        ))?;
    }
    let limit = process.resource_limits().get_rlimit(RLIMIT_NICE).get_cur();
    let may_raise = u64::from((20 - new_nice.value().get()) as u8) <= limit
        || lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            ctx.posix_thread,
            CapSet::SYS_NICE,
        ))
        .is_ok();
    thread.sched_attr().set_nice(new_nice, |old_nice| {
        if new_nice < old_nice && !may_raise {
            return_errno_with_message!(Errno::EACCES, "the nice value reaches the resource limit");
        }
        Ok(())
    })
}

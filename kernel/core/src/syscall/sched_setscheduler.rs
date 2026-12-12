// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::{
    SyscallReturn,
    sched_getattr::{LinuxSchedAttr, SCHED_RESET_ON_FORK},
    sched_set::update_sched_policy,
};
use crate::{prelude::*, thread::Tid};

pub(super) fn sys_sched_setscheduler(
    tid: Tid,
    policy: i32,
    addr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if addr == 0 {
        return Err(errno!(EINVAL, "invalid user space address"));
    }

    let prio = ctx.user_space().read_val(addr)?;

    let attr = LinuxSchedAttr {
        sched_policy: policy as u32 & !SCHED_RESET_ON_FORK,
        sched_priority: prio,
        ..Default::default()
    };

    let reset = policy as u32 & SCHED_RESET_ON_FORK != 0;
    update_sched_policy(tid, ctx, Some(reset), |old, saved_nice| {
        let sched_nice = match old {
            crate::sched::SchedPolicy::Fair(nice) | crate::sched::SchedPolicy::Batch(nice) => {
                i32::from(nice.value().get())
            }
            _ => saved_nice,
        };
        LinuxSchedAttr { sched_nice, ..attr }.try_into()
    })?;

    Ok(SyscallReturn::Return(0))
}

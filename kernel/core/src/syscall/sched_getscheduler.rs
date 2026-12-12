// SPDX-License-Identifier: MPL-2.0

use super::{
    SyscallReturn,
    sched_getattr::{LinuxSchedAttr, SCHED_RESET_ON_FORK, access_sched_attr_with},
};
use crate::{prelude::*, thread::Tid};

pub(super) fn sys_sched_getscheduler(tid: Tid, ctx: &Context) -> Result<SyscallReturn> {
    let (policy, reset) = access_sched_attr_with(tid, ctx, |attr| Ok(attr.policy_and_reset()))?;
    let mut policy = LinuxSchedAttr::try_from(policy)?.sched_policy;
    if reset {
        policy |= SCHED_RESET_ON_FORK;
    }
    Ok(SyscallReturn::Return(policy as isize))
}

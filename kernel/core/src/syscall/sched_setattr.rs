// SPDX-License-Identifier: MPL-2.0

use super::{
    SyscallReturn,
    sched_getattr::{SCHED_FLAG_RESET_ON_FORK, read_linux_sched_attr_from_user},
    sched_set::update_sched_policy,
};
use crate::{prelude::*, sched::SchedPolicy, thread::Tid};

pub(super) fn sys_sched_setattr(
    tid: Tid,
    addr: Vaddr,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if addr == 0 {
        return Err(errno!(EINVAL, "invalid user space address"));
    }
    if flags != 0 {
        // Linux also has no support for any flags yet.
        return Err(errno!(EINVAL, "invalid flags"));
    }

    let attr = read_linux_sched_attr_from_user(addr, ctx)?;
    if attr.sched_flags & !SCHED_FLAG_RESET_ON_FORK != 0 {
        return Err(errno!(EINVAL, "unsupported scheduling flags"));
    }
    let policy = SchedPolicy::try_from(attr)?;
    update_sched_policy(tid, ctx, Some(attr.sched_flags != 0), |_, _| Ok(policy))?;

    Ok(SyscallReturn::Return(0))
}

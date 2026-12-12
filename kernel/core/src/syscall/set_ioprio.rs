// SPDX-License-Identifier: MPL-2.0

use super::{SyscallReturn, get_ioprio::IoPrioWho};
use crate::{
    prelude::*,
    process::{UserNamespace, credentials::capabilities::CapSet, posix_thread::AsPosixThread},
    security::lsm::hooks as lsm_hooks,
};

fn capable(ctx: &Context, cap: CapSet) -> Result<()> {
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        UserNamespace::get_init_singleton().as_ref(),
        ctx.posix_thread,
        cap,
    ))
}

pub(super) fn sys_ioprio_set(
    which: u32,
    who: u32,
    ioprio: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!("which = {}, who = {}, ioprio = {}", which, who, ioprio);

    // Linux stores the class, hint, and level in the low 16 bits.
    let priority = ioprio as u16;
    match priority >> 13 {
        0 if priority & 7 == 0 => (),
        1 => {
            if capable(ctx, CapSet::SYS_ADMIN).is_err() {
                capable(ctx, CapSet::SYS_NICE)?;
            }
        }
        2 | 3 => (),
        _ => return Err(errno!(EINVAL, "invalid I/O priority class or level")),
    }
    let ioprio_who = IoPrioWho::from_which_and_who(which, who, ctx)?;

    match ioprio_who {
        IoPrioWho::Thread(thread) => {
            let target = thread.as_posix_thread().unwrap();
            let target_uid = target.credentials().ruid();
            let caller = ctx.posix_thread.credentials();
            if target_uid != caller.ruid() && target_uid != caller.euid() {
                capable(ctx, CapSet::SYS_NICE)?;
            }
            target.io_context().set_priority(priority);
            Ok(SyscallReturn::Return(0))
        }
        IoPrioWho::ProcessGroup(_) => {
            // TODO: Implement process group support
            return Err(errno!(EINVAL));
        }
        IoPrioWho::User(_) => {
            // TODO: Implement user support
            return Err(errno!(EINVAL));
        }
    }
}

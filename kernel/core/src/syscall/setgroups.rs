// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::{Gid, credentials::capabilities::CapSet, posix_thread::ContextPthreadAdminApi},
    security::lsm::hooks as lsm_hooks,
};

pub(super) fn sys_setgroups(
    size: usize,
    group_list_addr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!("size = {}, group_list_addr = 0x{:x}", size, group_list_addr);

    let user_ns = ctx.thread_local.borrow_user_ns().clone();
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        user_ns.as_ref(),
        ctx.posix_thread,
        CapSet::SETGID,
    ))?;

    if !user_ns.may_setgroups() {
        return Err(errno!(EPERM));
    }

    if size > NGROUPS_MAX {
        return Err(errno!(EINVAL, "size cannot be greater than NGROUPS_MAX"));
    }

    let mut new_groups = BTreeSet::new();
    for idx in 0..size {
        let addr = group_list_addr
            .checked_add(idx * size_of::<Gid>())
            .ok_or(Errno::EFAULT)?;
        let gid = ctx.user_space().read_val::<u32>(addr)?;
        new_groups.insert(user_ns.make_kgid(gid)?);
    }

    let credentials = ctx.credentials_mut();
    *credentials.groups_mut() = new_groups;

    Ok(SyscallReturn::Return(0))
}

const NGROUPS_MAX: usize = 65536;

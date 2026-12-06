// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::prelude::*;

pub fn sys_getgroups(size: i32, group_list_addr: Vaddr, ctx: &Context) -> Result<SyscallReturn> {
    debug!("size = {}, group_list_addr = 0x{:x}", size, group_list_addr);

    if size < 0 {
        return_errno_with_message!(Errno::EINVAL, "size cannot be negative");
    }

    let groups = {
        let credentials = ctx.posix_thread.credentials();
        let groups = credentials.groups();

        if size == 0 {
            return Ok(SyscallReturn::Return(groups.len() as _));
        }
        if groups.len() > size as usize {
            return_errno_with_message!(
                Errno::EINVAL,
                "size is less than the number of supplementary group IDs"
            );
        }
        let mut snapshot = Vec::new();
        snapshot
            .try_reserve_exact(groups.len())
            .map_err(|_| Errno::ENOMEM)?;
        snapshot.extend(groups.iter().copied());
        snapshot
    };

    let user_ns = ctx.thread_local.borrow_user_ns().clone();
    let user_space = ctx.user_space();
    for (idx, gid) in groups.iter().enumerate() {
        let addr = group_list_addr
            .checked_add(idx * size_of_val(gid))
            .ok_or(Errno::EFAULT)?;
        user_space.write_val(addr, &user_ns.map_kgid(*gid))?;
    }

    Ok(SyscallReturn::Return(groups.len() as _))
}

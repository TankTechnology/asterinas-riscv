// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    ipc::shared_memory::shm_set::{ShmLockOp, ShmStatAccess, ShmidDs},
    prelude::*,
};

pub(super) fn sys_shmctl(
    id: i32,
    command: i32,
    buf: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if id < 0 {
        return Err(errno!(EINVAL, "negative shared memory ID"));
    }
    let registry = ctx
        .thread_local
        .borrow_ns_proxy()
        .ipc_ns()
        .shared_memory()
        .clone();
    let thread = ctx.posix_thread;
    let user_space = ctx.user_space();
    let user_ns = ctx.thread_local.borrow_user_ns().clone();
    let result = match command {
        0 => {
            registry.remove(id, thread)?;
            0
        }
        1 => {
            let descriptor = user_space.read_val::<ShmidDs>(buf)?;
            registry.set(id, descriptor, thread)?;
            0
        }
        2 => {
            user_space.write_val(
                buf,
                &registry.stat(id, thread)?.for_user_namespace(&user_ns),
            )?;
            0
        }
        3 => {
            let (highest, limits) = registry.limits();
            user_space.write_val(buf, &limits)?;
            highest
        }
        13 | 15 => {
            let (id, descriptor) = registry.stat_index(
                id,
                if command == 13 {
                    ShmStatAccess::RequireRead
                } else {
                    ShmStatAccess::Inventory
                },
                thread,
            )?;
            user_space.write_val(buf, &descriptor.for_user_namespace(&user_ns))?;
            id
        }
        14 => {
            let (highest, info) = registry.info();
            user_space.write_val(buf, &info)?;
            highest
        }
        11 | 12 => {
            registry.change_lock(
                id,
                if command == 11 {
                    ShmLockOp::Lock
                } else {
                    ShmLockOp::Unlock
                },
                ctx,
            )?;
            0
        }
        _ => return Err(errno!(EINVAL, "invalid shared memory control command")),
    };
    Ok(SyscallReturn::Return(result as isize))
}

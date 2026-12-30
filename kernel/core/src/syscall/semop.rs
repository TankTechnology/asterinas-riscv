// SPDX-License-Identifier: MPL-2.0

use core::time::Duration;

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    ipc::semaphore::system_v::{
        sem::{SemBuf, sem_op},
        sem_set::SEMOPM,
    },
    prelude::*,
    time::timespec_t,
};

pub(super) fn sys_semop(
    semid: i32,
    sops: Vaddr,
    nsops: usize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    do_sys_semtimedop(semid, sops, nsops, None, ctx)
}

pub(super) fn sys_semtimedop(
    semid: i32,
    sops: Vaddr,
    nsops: usize,
    timeout: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let timeout = if timeout == 0 {
        None
    } else {
        Some(Duration::try_from(
            ctx.user_space().read_val::<timespec_t>(timeout)?,
        )?)
    };

    do_sys_semtimedop(semid, sops, nsops, timeout, ctx)
}

fn do_sys_semtimedop(
    semid: i32,
    sops: Vaddr,
    nsops: usize,
    timeout: Option<Duration>,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!(
        "semop: semid = {:?}, sops = {:#x}, nsops = {:?}, timeout = {:?}",
        semid, sops, nsops, timeout
    );

    if nsops == 0 {
        return Err(errno!(EINVAL, "the number of operations is zero"));
    }
    if nsops > SEMOPM {
        return Err(errno!(E2BIG, "the number of operations exceeds SEMOPM"));
    }

    let user_space = ctx.user_space();
    let ns_proxy = ctx.thread_local.borrow_ns_proxy();
    let ipc_ns = ns_proxy.ipc_ns();

    if nsops <= 8 {
        let mut stack_ops = [SemBuf::new_zeroed(); 8];
        for (i, slot) in stack_ops.iter_mut().take(nsops).enumerate() {
            *slot = user_space.read_val::<SemBuf>(sops + size_of::<SemBuf>() * i)?;
        }
        sem_op(semid, &stack_ops[..nsops], timeout, ipc_ns, ctx)?;
    } else {
        let mut semops = Vec::with_capacity(nsops);
        for i in 0..nsops {
            semops.push(user_space.read_val::<SemBuf>(sops + size_of::<SemBuf>() * i)?);
        }
        sem_op(semid, &semops, timeout, ipc_ns, ctx)?;
    }

    Ok(SyscallReturn::Return(0))
}

// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    ipc::shared_memory::shm::{ShmFlags, shm_attach},
    prelude::*,
};

pub(super) fn sys_shmat(
    shmid: i32,
    addr: Vaddr,
    flags: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let namespace = ctx.thread_local.borrow_ns_proxy().ipc_ns().clone();
    let addr = shm_attach(
        shmid,
        addr,
        ShmFlags::from_bits_truncate(flags as u32),
        &namespace,
        ctx,
    )?;
    Ok(SyscallReturn::Return(addr as isize))
}

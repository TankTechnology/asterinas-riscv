// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::prelude::*;

pub(super) fn sys_shmget(
    key: i32,
    size: usize,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let registry = ctx
        .thread_local
        .borrow_ns_proxy()
        .ipc_ns()
        .shared_memory()
        .clone();
    let id = registry.get_or_create(key, size, flags, ctx.process.saved_pid(), ctx.posix_thread)?;
    Ok(SyscallReturn::Return(id as isize))
}

// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::prelude::*;

pub(super) fn sys_getresuid(
    ruid_ptr: Vaddr,
    euid_ptr: Vaddr,
    suid_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!("ruid_ptr = 0x{ruid_ptr:x}, euid_ptr = 0x{euid_ptr:x}, suid_ptr = 0x{suid_ptr:x}");

    let credentials = ctx.posix_thread.credentials();
    let user_space = ctx.user_space();

    let (real, effective, saved) = {
        let user_ns = ctx.thread_local.borrow_user_ns();
        (
            user_ns.map_kuid(credentials.ruid()),
            user_ns.map_kuid(credentials.euid()),
            user_ns.map_kuid(credentials.suid()),
        )
    };
    user_space.write_val(ruid_ptr, &real)?;
    user_space.write_val(euid_ptr, &effective)?;
    user_space.write_val(suid_ptr, &saved)?;

    Ok(SyscallReturn::Return(0))
}

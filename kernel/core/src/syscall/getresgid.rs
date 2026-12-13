// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::prelude::*;

pub(super) fn sys_getresgid(
    rgid_ptr: Vaddr,
    egid_ptr: Vaddr,
    sgid_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!("rgid_ptr = 0x{rgid_ptr:x}, egid_ptr = 0x{egid_ptr:x}, sgid_ptr = 0x{sgid_ptr:x}");

    let credentials = ctx.posix_thread.credentials();
    let user_space = ctx.user_space();

    let (real, effective, saved) = {
        let user_ns = ctx.thread_local.borrow_user_ns();
        (
            user_ns.map_kgid(credentials.rgid()),
            user_ns.map_kgid(credentials.egid()),
            user_ns.map_kgid(credentials.sgid()),
        )
    };
    user_space.write_val(rgid_ptr, &real)?;
    user_space.write_val(egid_ptr, &effective)?;
    user_space.write_val(sgid_ptr, &saved)?;

    Ok(SyscallReturn::Return(0))
}

// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use crate::{
    prelude::*,
    process::{
        pid_table,
        posix_thread::{AsPosixThread, RobustListHead, alien_access::AlienAccessMode},
    },
    syscall::SyscallReturn,
    thread::Tid,
};

pub(super) fn sys_get_robust_list(
    tid: Tid,
    head_ptr: Vaddr,
    len_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let head = if tid == 0 {
        ctx.posix_thread.robust_list_head()
    } else {
        let thread = pid_table::pid_table_mut()
            .get_thread(tid)
            .ok_or_else(|| errno!(ESRCH, "the thread does not exist"))?;
        let target = thread.as_posix_thread().unwrap();
        target.check_alien_access_from(ctx.posix_thread, AlienAccessMode::READ_WITH_REAL_CREDS)?;
        target.robust_list_head()
    };

    // Linux writes the length first, including when writing the address faults.
    let user_space = ctx.user_space();
    user_space.write_val(len_ptr, &size_of::<RobustListHead>())?;
    user_space.write_val(head_ptr, &head)?;
    Ok(SyscallReturn::Return(0))
}

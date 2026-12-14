// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{prelude::*, process::posix_thread::ContextPthreadAdminApi};

pub(super) fn sys_setgid(gid: i32, ctx: &Context) -> Result<SyscallReturn> {
    if gid < 0 {
        return Err(errno!(EINVAL, "GIDs cannot be negative"));
    }

    let gid = ctx
        .thread_local
        .borrow_user_ns()
        .make_kgid(gid.cast_unsigned())?;

    let credentials = ctx.credentials_mut();
    let before = (credentials.egid(), credentials.fsgid());
    credentials.set_gid(gid)?;

    if before != (credentials.egid(), credentials.fsgid()) {
        ctx.process.set_dumpable(false);
    }
    Ok(SyscallReturn::Return(0))
}

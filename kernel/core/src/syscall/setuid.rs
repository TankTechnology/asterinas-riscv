// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{prelude::*, process::posix_thread::ContextPthreadAdminApi};

pub(super) fn sys_setuid(uid: i32, ctx: &Context) -> Result<SyscallReturn> {
    if uid < 0 {
        return Err(errno!(EINVAL, "UIDs cannot be negative"));
    }

    let uid = ctx
        .thread_local
        .borrow_user_ns()
        .make_kuid(uid.cast_unsigned())?;

    let credentials = ctx.credentials_mut();
    let before = (credentials.euid(), credentials.fsuid());
    credentials.set_uid(uid)?;

    if before != (credentials.euid(), credentials.fsuid()) {
        ctx.process.set_dumpable(false);
    }
    Ok(SyscallReturn::Return(0))
}

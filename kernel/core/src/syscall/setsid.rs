// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::prelude::*;

pub(super) fn sys_setsid(ctx: &Context) -> Result<SyscallReturn> {
    ctx.process.to_new_session()?;

    Ok(SyscallReturn::Return(ctx.process.local_pid() as _))
}

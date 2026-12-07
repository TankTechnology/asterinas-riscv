// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::prelude::*;

pub fn sys_getpid(ctx: &Context) -> Result<SyscallReturn> {
    let process = &ctx.process;
    // `ns_vpids` stores virtual PIDs innermost-first, so entry 0 is always
    // the caller's virtual PID in its own PID namespace.
    let pid = process.ns_vpids()[0].1;
    debug_assert_eq!(Some(pid), process.pid_in_ns(process.pid_ns()));

    Ok(SyscallReturn::Return(pid as _))
}

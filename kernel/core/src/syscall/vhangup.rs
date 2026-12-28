// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    prelude::*, process::credentials::capabilities::CapSet, security::lsm::hooks as lsm_hooks,
};

/// Linux `vhangup(2)`: CAP_SYS_TTY_CONFIG-gated hangup of the controlling terminal.
///
/// When the caller's session has a controlling terminal, hang it up (which
/// detaches it from the session and delivers SIGHUP/SIGCONT to the session
/// leader). A caller without a controlling terminal still succeeds with 0.
pub(super) fn sys_vhangup(ctx: &Context) -> Result<SyscallReturn> {
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        ctx.thread_local.borrow_user_ns().as_ref(),
        ctx.posix_thread,
        CapSet::SYS_TTY_CONFIG,
    ))?;

    if let Some(terminal) = ctx.process.terminal() {
        terminal.hang_up();
    }

    Ok(SyscallReturn::Return(0))
}

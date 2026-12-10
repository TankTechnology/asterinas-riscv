// SPDX-License-Identifier: MPL-2.0

use core::time::Duration;

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::credentials::capabilities::CapSet,
    time::{clocks::RealTimeClock, timeval_t, timezone_t},
};

pub(super) fn sys_settimeofday(
    tv_addr: Vaddr,
    tz_addr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let creds = ctx.posix_thread.credentials();
    if !creds.effective_capset().contains(CapSet::SYS_TIME) {
        return Err(errno!(EPERM, "settimeofday requires CAP_SYS_TIME"));
    }

    let user_space = ctx.user_space();
    if tz_addr != 0 {
        let _tz = user_space.read_val::<timezone_t>(tz_addr)?;
    }
    if tv_addr != 0 {
        let tv = user_space.read_val::<timeval_t>(tv_addr)?;
        let target = Duration::try_from(tv)?;
        RealTimeClock::set_time(target);
    }

    Ok(SyscallReturn::Return(0))
}

// SPDX-License-Identifier: MPL-2.0

use core::time::Duration;

use ostd::mm::VmIo;

use super::{SyscallReturn, clock_gettime::ClockId};
use crate::{
    prelude::*,
    process::credentials::capabilities::CapSet,
    time::{clockid_t, clocks::RealTimeClock, timespec_t},
};

pub(super) fn sys_clock_settime(
    clockid: clockid_t,
    timespec_addr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let clock_id = ClockId::try_from(clockid)?;
    if clock_id != ClockId::CLOCK_REALTIME {
        return Err(errno!(EINVAL, "only CLOCK_REALTIME can be set"));
    }

    crate::security::lsm::hooks::check_global_capability(ctx.posix_thread, CapSet::SYS_TIME)?;

    let timespec = ctx.user_space().read_val::<timespec_t>(timespec_addr)?;
    let target = Duration::try_from(timespec)?;
    RealTimeClock::set_time(target)?;

    Ok(SyscallReturn::Return(0))
}

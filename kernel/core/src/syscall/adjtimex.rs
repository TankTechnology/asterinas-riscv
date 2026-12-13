// SPDX-License-Identifier: MPL-2.0

use core::time::Duration;

use ostd::mm::VmIo;

use super::{SyscallReturn, clock_gettime::ClockId};
use crate::{
    prelude::*,
    process::credentials::capabilities::CapSet,
    time::{
        clockid_t,
        clocks::{RealTimeClock, set_tai_offset_seconds, tai_offset_seconds},
        timeval_t,
    },
};

const ADJ_TAI: u32 = 0x0080;
const MAX_TAI_OFFSET: i64 = 100_000;
const ADJ_OFFSET: u32 = 0x0001;
const ADJ_SETOFFSET: u32 = 0x0100;
const ADJ_NANO: u32 = 0x2000;
const ADJ_OFFSET_SINGLESHOT: u32 = 0x8001;
const STA_PLL: i32 = 0x0001;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct timex_t {
    pub modes: u32,
    pub _pad0: i32,
    pub offset: i64,
    pub freq: i64,
    pub maxerror: i64,
    pub esterror: i64,
    pub status: i32,
    pub _pad1: i32,
    pub constant: i64,
    pub precision: i64,
    pub tolerance: i64,
    pub time: timeval_t,
    pub tick: i64,
    pub ppsfreq: i64,
    pub jitter: i64,
    pub shift: i32,
    pub _pad2: i32,
    pub stabil: i64,
    pub jitcnt: i64,
    pub calcnt: i64,
    pub errcnt: i64,
    pub stbcnt: i64,
    pub tai: i32,
    pub _padding: [i32; 11],
}

pub(super) fn sys_adjtimex(user_timex_ptr: Vaddr, ctx: &Context) -> Result<SyscallReturn> {
    adjust_timex(user_timex_ptr, ctx)
}

pub(super) fn sys_clock_adjtime(
    clockid: clockid_t,
    user_timex_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let clock_id = ClockId::try_from(clockid)?;
    if clock_id != ClockId::CLOCK_REALTIME {
        return Err(errno!(EINVAL, "only CLOCK_REALTIME can be adjusted"));
    }
    adjust_timex(user_timex_ptr, ctx)
}

fn adjust_timex(user_timex_ptr: Vaddr, ctx: &Context) -> Result<SyscallReturn> {
    let user_space = ctx.user_space();
    let mut timex = user_space.read_val::<timex_t>(user_timex_ptr)?;

    if timex.modes == 0 {
        fill_current_time(&mut timex);
        user_space.write_val(user_timex_ptr, &timex)?;
        return Ok(SyscallReturn::Return(0));
    }

    let creds = ctx.posix_thread.credentials();
    if !creds.effective_capset().contains(CapSet::SYS_TIME) {
        return Err(errno!(EPERM, "adjtimex requires CAP_SYS_TIME"));
    }

    if timex.modes & ADJ_TAI != 0 && (0..=MAX_TAI_OFFSET).contains(&timex.constant) {
        set_tai_offset_seconds(timex.constant as u32);
    }

    let offset_nanos = if timex.modes & ADJ_SETOFFSET != 0 {
        let sec = timex.time.sec as i128;
        let fraction = timex.time.usec as i128;
        let nanos = if timex.modes & ADJ_NANO != 0 {
            fraction
        } else {
            fraction * 1_000
        };
        Some((sec * 1_000_000_000 + nanos).clamp(i64::MIN as i128, i64::MAX as i128) as i64)
    } else if timex.modes == ADJ_OFFSET_SINGLESHOT || timex.modes & ADJ_OFFSET != 0 {
        let offset = if timex.modes & ADJ_NANO != 0 {
            timex.offset
        } else {
            timex.offset.saturating_mul(1_000)
        };
        Some(-offset)
    } else {
        None
    };

    if let Some(nanos) = offset_nanos {
        let now = RealTimeClock::get().read_time();
        let target = if nanos >= 0 {
            now.saturating_add(Duration::from_nanos(nanos as u64))
        } else {
            now.saturating_sub(Duration::from_nanos(nanos.unsigned_abs()))
        };
        RealTimeClock::set_time(target);
    }

    fill_current_time(&mut timex);
    user_space.write_val(user_timex_ptr, &timex)?;
    Ok(SyscallReturn::Return(0))
}

fn fill_current_time(timex: &mut timex_t) {
    let elapsed = RealTimeClock::get().read_time();
    timex.time = timeval_t {
        sec: elapsed.as_secs() as _,
        usec: elapsed.subsec_micros() as _,
    };
    timex.tai = tai_offset_seconds() as i32;
    timex.status = STA_PLL;
    timex.tick = 10_000;
    timex.precision = 1;
}

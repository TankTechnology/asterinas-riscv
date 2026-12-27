// SPDX-License-Identifier: MPL-2.0

use core::time::Duration;

use int_to_c_enum::TryFromInt;
use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::{Process, posix_thread::AsPosixThread},
    thread::{AsThread, Thread},
    time::{
        clockid_t,
        clocks::{
            BootTimeClock, MonotonicClock, MonotonicCoarseClock, MonotonicRawClock, RealTimeClock,
            RealTimeCoarseClock, TaiClock,
        },
        timespec_t,
    },
};

pub(super) fn sys_clock_gettime(
    clockid: clockid_t,
    timespec_addr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!("clockid = {:?}", clockid);

    let time_duration = read_clock(clockid, ctx)?;

    let timespec = timespec_t::from(time_duration);
    ctx.user_space().write_val(timespec_addr, &timespec)?;

    Ok(SyscallReturn::Return(0))
}

pub(super) fn sys_clock_getres(
    clockid: clockid_t,
    timespec_addr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    // Linux reports the high-resolution timer granularity for alarm clocks
    // without requiring an active timer.
    const CLOCK_REALTIME_ALARM_ID: i32 = 8;
    const CLOCK_BOOTTIME_ALARM_ID: i32 = 9;
    if clockid != CLOCK_REALTIME_ALARM_ID && clockid != CLOCK_BOOTTIME_ALARM_ID {
        let _ = read_clock(clockid, ctx)?;
    }
    if timespec_addr != 0 {
        let res = match ClockId::try_from(clockid) {
            Err(_) if clockid < 0 && clockid & 3 != 2 => {
                timespec_t::from(ostd::timer::Jiffies::new(1).as_duration())
            }
            Ok(ClockId::CLOCK_REALTIME_COARSE | ClockId::CLOCK_MONOTONIC_COARSE) => {
                timespec_t::from(ostd::timer::Jiffies::new(1).as_duration())
            }
            _ => timespec_t { sec: 0, nsec: 1 },
        };
        ctx.user_space().write_val(timespec_addr, &res)?;
    }
    Ok(SyscallReturn::Return(0))
}

// The hard-coded clock IDs.
#[expect(non_camel_case_types)]
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, TryFromInt)]
pub(crate) enum ClockId {
    CLOCK_REALTIME = 0,
    CLOCK_MONOTONIC = 1,
    CLOCK_PROCESS_CPUTIME_ID = 2,
    CLOCK_THREAD_CPUTIME_ID = 3,
    CLOCK_MONOTONIC_RAW = 4,
    CLOCK_REALTIME_COARSE = 5,
    CLOCK_MONOTONIC_COARSE = 6,
    CLOCK_BOOTTIME = 7,
    CLOCK_TAI = 11,
}

/// Linux encodes a complemented PID or TID above three type bits.
/// Bit 2 selects a thread. The low two bits distinguish PROF, VIRT,
/// SCHED and device clocks. The all-ones type is reserved.
#[derive(Clone, Copy, Debug, PartialEq, TryFromInt)]
#[repr(i32)]
pub(super) enum DynamicClockType {
    Profiling = 0,
    Virtual = 1,
    Scheduling = 2,
}

pub(super) enum CpuClockTarget {
    Process(Arc<Process>),
    Thread(Arc<Thread>),
}

impl CpuClockTarget {
    /// Resolve reads and timer creation in the caller's PID namespace.
    /// An encoded ID of zero selects the caller. Thread clocks are
    /// visible only within the caller's thread group.
    pub(super) fn resolve(clockid: clockid_t, ctx: &Context) -> Result<(Self, DynamicClockType)> {
        debug_assert!(clockid < 0);
        let id = (!(clockid >> 3)) as u32;
        let kind = DynamicClockType::try_from(clockid & 3)?;
        let ns = ctx.process.pid_ns();
        let target = if clockid & 4 == 0 {
            let process = if id == 0 {
                ctx.process.clone()
            } else {
                ns.process_of_vpid(id)
                    .ok_or_else(|| errno!(EINVAL, "invalid process clock"))?
            };
            Self::Process(process)
        } else {
            let thread = if id == 0 {
                ctx.task.as_thread().unwrap().clone()
            } else {
                ns.thread_of_vtid(id)
                    .ok_or_else(|| errno!(EINVAL, "invalid thread clock"))?
            };
            if !thread
                .as_posix_thread()
                .is_some_and(|t| t.weak_process().as_ptr() == ctx.process.as_ref())
            {
                return Err(errno!(EINVAL, "thread clock belongs to another process"));
            }
            Self::Thread(thread)
        };
        Ok((target, kind))
    }
}

pub(super) fn flush_cpu_time(ctx: &Context) {
    ctx.posix_thread
        .cpu_time
        .flush(&ostd::irq::disable_local(), ctx.posix_thread);
}

/// Reads the time of a clock specified by the input clock ID.
///
/// If the clock ID does not support, this function will return `Err`.
fn read_clock(clockid: clockid_t, ctx: &Context) -> Result<Duration> {
    if clockid >= 0 {
        let clock_id = ClockId::try_from(clockid)?;
        if matches!(
            clock_id,
            ClockId::CLOCK_PROCESS_CPUTIME_ID | ClockId::CLOCK_THREAD_CPUTIME_ID
        ) {
            flush_cpu_time(ctx);
        }
        let time = match clock_id {
            ClockId::CLOCK_TAI => TaiClock::get().read_time(),
            ClockId::CLOCK_REALTIME => RealTimeClock::get().read_time(),
            ClockId::CLOCK_MONOTONIC => MonotonicClock::get().read_time(),
            ClockId::CLOCK_MONOTONIC_RAW => MonotonicRawClock::get().read_time(),
            ClockId::CLOCK_REALTIME_COARSE => RealTimeCoarseClock::get().read_time(),
            ClockId::CLOCK_MONOTONIC_COARSE => MonotonicCoarseClock::get().read_time(),
            ClockId::CLOCK_BOOTTIME => BootTimeClock::get().read_time(),
            ClockId::CLOCK_PROCESS_CPUTIME_ID => ctx.process.prof_clock().read_time(),
            ClockId::CLOCK_THREAD_CPUTIME_ID => ctx.posix_thread.prof_clock().read_time(),
        };
        Ok(ctx
            .thread_local
            .borrow_ns_proxy()
            .time_ns()
            .offsets()
            .visible_time(clock_id, time))
    } else {
        let (target, kind) = CpuClockTarget::resolve(clockid, ctx)?;
        flush_cpu_time(ctx);
        let clock = match &target {
            CpuClockTarget::Process(process) => process.prof_clock(),
            CpuClockTarget::Thread(thread) => thread.as_posix_thread().unwrap().prof_clock(),
        };
        match kind {
            DynamicClockType::Virtual => Ok(clock.user_clock().read_time()),
            DynamicClockType::Profiling | DynamicClockType::Scheduling => Ok(clock.read_time()),
        }
    }
}

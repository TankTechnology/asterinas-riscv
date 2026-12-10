// SPDX-License-Identifier: MPL-2.0

use core::time::Duration;

use ostd::mm::VmIo;

use crate::{
    prelude::*,
    process::posix_thread::futex::{
        FutexFlags, FutexOp, FutexVisibility, FutexWaitvTarget, futex_op_and_flags_from_u32,
        futex_requeue, futex_wait, futex_wait_bitset, futex_wait_multiple, futex_wake,
        futex_wake_bitset, futex_wake_op,
    },
    syscall::SyscallReturn,
    time::{
        clocks::{MonotonicClock, RealTimeClock},
        timer::Timeout,
        timespec_t,
        wait::ManagedTimeout,
    },
};

pub(super) fn sys_futex(
    futex_addr: Vaddr,
    futex_op: i32,
    futex_val: u32,
    utime_addr: Vaddr,
    futex_new_addr: Vaddr,
    bitset: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let (futex_op, futex_flags) = futex_op_and_flags_from_u32(futex_op as _)?;
    debug!(
        "futex_op = {:?}, futex_flags = {:?}, futex_addr = 0x{:x}, futex_val = 0x{:x}",
        futex_op, futex_flags, futex_addr, futex_val
    );

    let get_futex_timeout = |timeout_addr: Vaddr| -> Result<Option<ManagedTimeout<'static>>> {
        if timeout_addr == 0 {
            return Ok(None);
        }

        let timeout = {
            let time_spec: timespec_t = ctx.user_space().read_val(timeout_addr)?;
            Duration::try_from(time_spec)?
        };

        let is_real_time = futex_flags.contains(FutexFlags::FUTEX_CLOCK_REALTIME);

        let timeout = {
            // For `FUTEX_WAIT`, `timeout` is interpreted as a relative value. This differs from
            // other futex operations, where `timeout` is interpreted as an absolute value.
            // Reference: <https://www.man7.org/linux/man-pages/man2/FUTEX_WAIT.2const.html>
            if futex_op == FutexOp::FUTEX_WAIT {
                Timeout::After(timeout)
            } else {
                Timeout::When(timeout)
            }
        };

        let timer_manager = if is_real_time {
            debug!("futex timeout = {:?}, clock = CLOCK_REALTIME", timeout);
            RealTimeClock::timer_manager()
        } else {
            debug!("futex timeout = {:?}, clock = CLOCK_MONOTONIC", timeout);
            MonotonicClock::timer_manager()
        };

        Ok(Some(ManagedTimeout::new_with_manager(
            timeout,
            timer_manager,
        )))
    };

    let visibility = FutexVisibility::from(futex_flags);
    let res = match futex_op {
        FutexOp::FUTEX_WAIT => {
            let timeout = get_futex_timeout(utime_addr)?;
            futex_wait(futex_addr as _, futex_val as _, timeout, ctx, visibility).map(|_| 0)
        }
        FutexOp::FUTEX_WAIT_BITSET => {
            let timeout = get_futex_timeout(utime_addr)?;
            futex_wait_bitset(
                futex_addr as _,
                futex_val as _,
                timeout,
                bitset as _,
                ctx,
                visibility,
            )
            .map(|_| 0)
        }
        FutexOp::FUTEX_WAKE => {
            let max_count = futex_val_to_max_count(futex_val);
            futex_wake(futex_addr as _, max_count, visibility)
        }
        FutexOp::FUTEX_WAKE_BITSET => {
            let max_count = futex_val_to_max_count(futex_val);
            futex_wake_bitset(futex_addr as _, max_count, bitset as _, visibility)
        }
        FutexOp::FUTEX_REQUEUE => {
            let (Ok(max_nwakes), Ok(max_nrequeues)) = (
                usize::try_from(futex_val as i32),
                usize::try_from(utime_addr as i32),
            ) else {
                return Err(errno!(EINVAL, "the count of waiters is negative"));
            };
            // Unlike `FUTEX_WAKE`, `FUTEX_REQUEUE` wakes no waiters if `max_nwakes` is 0.
            futex_requeue(
                futex_addr as _,
                max_nwakes,
                max_nrequeues,
                futex_new_addr as _,
                ctx,
                visibility,
            )
        }
        FutexOp::FUTEX_WAKE_OP => {
            let futex_val_2 = utime_addr as u32;
            futex_wake_op(
                futex_addr,
                futex_new_addr,
                futex_val_to_max_count(futex_val),
                futex_val_to_max_count(futex_val_2),
                bitset,
                ctx,
                visibility,
            )
        }
        _ => {
            warn!("futex op = {:?}", futex_op);
            return Err(errno!(ENOSYS, "unsupported futex op"));
        }
    }
    .map_err(|err| match err.error() {
        Errno::ETIME => errno!(ETIMEDOUT),
        _ => err,
    })?;

    debug!("futex returns, tid = {}", ctx.posix_thread.tid());
    Ok(SyscallReturn::Return(res as _))
}

fn futex_val_to_max_count(futex_val: u32) -> usize {
    // Linux wakes one waiter even if `futex_val` is 0 or negative. To be
    // consistent with Linux, we set `max_count` to 1 if it is 0 or negative.
    // Reference: <https://elixir.bootlin.com/linux/v7.2/source/kernel/futex/waitwake.c#L219>
    (futex_val as i32).max(1) as usize
}

const FUTEX_WAITV_MAX: u32 = 128;
const FUTEX2_SIZE_U32: u32 = 0x02;
const FUTEX2_SIZE_MASK: u32 = 0x03;
const FUTEX2_PRIVATE: u32 = 128;
const CLOCK_REALTIME_ID: i32 = 0;
const CLOCK_MONOTONIC_ID: i32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct FutexWaitvEntry {
    val: u64,
    uaddr: u64,
    flags: u32,
    __reserved: u32,
}

pub(super) fn sys_futex_waitv(
    waiters_addr: Vaddr,
    nr_futexes: u32,
    flags: u32,
    timeout_addr: Vaddr,
    clockid: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags != 0 {
        return Err(errno!(EINVAL, "futex_waitv flags must be zero"));
    }
    if nr_futexes == 0 || nr_futexes > FUTEX_WAITV_MAX {
        return Err(errno!(EINVAL, "invalid nr_futexes in futex_waitv"));
    }
    if waiters_addr == 0 {
        return Err(errno!(EINVAL, "null waiters pointer in futex_waitv"));
    }

    let user_space = ctx.user_space();
    let managed_timeout = if timeout_addr != 0 {
        let timer_manager = match clockid {
            CLOCK_REALTIME_ID => RealTimeClock::timer_manager(),
            CLOCK_MONOTONIC_ID => MonotonicClock::timer_manager(),
            _ => return Err(errno!(EINVAL, "unsupported clockid in futex_waitv")),
        };
        let ts: timespec_t = user_space.read_val(timeout_addr)?;
        let abs = Duration::try_from(ts)?;
        Some(ManagedTimeout::new_with_manager(
            Timeout::When(abs),
            timer_manager,
        ))
    } else {
        None
    };

    let mut targets = Vec::with_capacity(nr_futexes as usize);
    for i in 0..(nr_futexes as usize) {
        let entry_addr = i
            .checked_mul(size_of::<FutexWaitvEntry>())
            .and_then(|off| waiters_addr.checked_add(off))
            .ok_or_else(|| errno!(EFAULT, "futex_waitv address overflow"))?;
        let entry: FutexWaitvEntry = user_space.read_val(entry_addr)?;
        if entry.__reserved != 0 {
            return Err(errno!(EINVAL, "futex_waitv reserved field must be zero"));
        }
        if entry.flags & !(FUTEX2_SIZE_MASK | FUTEX2_PRIVATE) != 0 {
            return Err(errno!(EINVAL, "unsupported futex_waitv entry flags"));
        }
        if (entry.flags & FUTEX2_SIZE_MASK) != FUTEX2_SIZE_U32 {
            return Err(errno!(EINVAL, "futex_waitv requires FUTEX_32"));
        }
        let addr = usize::try_from(entry.uaddr)
            .map_err(|_| errno!(EINVAL, "invalid futex_waitv uaddr"))?;
        if addr == 0 {
            return Err(errno!(EINVAL, "null futex_waitv uaddr"));
        }
        let visibility = if entry.flags & FUTEX2_PRIVATE != 0 {
            FutexVisibility::Private
        } else {
            FutexVisibility::Shared
        };
        targets.push(FutexWaitvTarget {
            addr,
            val: entry.val as u32,
            visibility,
        });
    }

    let woken_idx =
        futex_wait_multiple(&targets, managed_timeout, ctx).map_err(|err| match err.error() {
            Errno::ETIME => errno!(ETIMEDOUT),
            _ => err,
        })?;

    Ok(SyscallReturn::Return(woken_idx as _))
}

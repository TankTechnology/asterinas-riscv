// SPDX-License-Identifier: MPL-2.0

use ostd::{mm::VmIo, timer::Jiffies};

use super::SyscallReturn;
use crate::prelude::*;

const USER_HZ: u128 = 100;

fn duration_to_clock_ticks(duration: core::time::Duration) -> u64 {
    (duration.as_nanos() * USER_HZ / 1_000_000_000).min(u64::MAX as u128) as u64
}

fn jiffies_to_clock_ticks(jiffies: Jiffies) -> u64 {
    (u128::from(jiffies.as_u64()) * USER_HZ / u128::from(ostd::timer::TIMER_FREQ)) as u64
}

/// Reads process and reaped-child CPU times in Linux user-visible clock ticks.
pub(super) fn sys_times(tms_addr: Vaddr, ctx: &Context) -> Result<SyscallReturn> {
    if tms_addr != 0 {
        let clock = ctx.process.prof_clock();
        let (child_user, child_system) = ctx.process.reaped_children_stats().lock().get();
        let times = Tms {
            user: duration_to_clock_ticks(clock.user_clock().read_time()) as i64,
            system: duration_to_clock_ticks(clock.kernel_clock().read_time()) as i64,
            children_user: duration_to_clock_ticks(child_user) as i64,
            children_system: duration_to_clock_ticks(child_system) as i64,
        };
        ctx.user_space().write_val(tms_addr, &times)?;
    }

    // Unlike the CPU totals above, the return value advances while the process sleeps.
    // See <https://github.com/torvalds/linux/blob/v6.12/kernel/sys.c>.
    Ok(SyscallReturn::Return(
        jiffies_to_clock_ticks(Jiffies::elapsed()) as _,
    ))
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct Tms {
    user: i64,
    system: i64,
    children_user: i64,
    children_system: i64,
}

// SPDX-License-Identifier: MPL-2.0

use ostd::task::Task;

use super::SyscallReturn;
use crate::{prelude::*, sched::has_other_runnable_on_current_cpu, thread::Thread};

pub(super) fn sys_sched_yield(_ctx: &Context) -> Result<SyscallReturn> {
    if has_other_runnable_on_current_cpu() || Task::need_yield() {
        Thread::yield_now();
    }
    Ok(SyscallReturn::Return(0))
}

// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::{SyscallReturn, getrusage::rusage_t};
use crate::{
    prelude::*,
    process::{ProcessFilter, WaitOptions, WaitStatus, do_wait, posix_thread::AsPosixThread},
};

pub(super) fn sys_wait4(
    wait_pid: u64,
    status_ptr: u64,
    wait_options: u32,
    rusage_addr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let wait_options = WaitOptions::from_bits(wait_options)
        .ok_or_else(|| errno!(EINVAL, "unknown wait option"))?;
    debug!(
        "pid = {}, status_ptr = {}, wait_options: {:?}",
        wait_pid as i32, status_ptr, wait_options
    );
    debug!("wait4 current pid = {}", ctx.process.pid());
    let process_filter = ProcessFilter::from_id(wait_pid as _)
        .map_err(|_| errno!(ECHILD, "the target process or group does not exist"))?;

    if wait_options.intersects(WaitOptions::WSTOPPED | WaitOptions::WCONTINUED)
        && wait_options.contains(WaitOptions::WNOWAIT)
    {
        return Err(errno!(
            EINVAL,
            "WNOWAIT cannot be used toghther with WSTOPPED or WCONTINUED"
        ));
    }

    let wait_status = do_wait(process_filter, wait_options | WaitOptions::WEXITED, ctx)?;
    let Some(wait_status) = wait_status else {
        return Ok(SyscallReturn::Return(0 as _));
    };

    let (return_pid, status_code) = (
        wait_status.pid_in(ctx.process.pid_ns()),
        calculate_status_code(&wait_status),
    );
    if status_ptr != 0 {
        ctx.user_space().write_val(status_ptr as _, &status_code)?;
    }

    if rusage_addr != 0 {
        let rusage = rusage_t::from_wait_status(&wait_status);

        ctx.user_space().write_val(rusage_addr, &rusage)?;
    }

    Ok(SyscallReturn::Return(return_pid as _))
}

fn calculate_status_code(wait_status: &WaitStatus) -> u32 {
    match wait_status {
        WaitStatus::Zombie(process) => process.status().exit_code(),
        WaitStatus::Stop(_, sig_num) => ((sig_num.as_u8() as u32) << 8) | 0x7f,
        WaitStatus::Continue(_) | WaitStatus::TraceeContinue(_, _) => 0xffff,
        WaitStatus::TraceeExit(thread, _) => thread.as_posix_thread().unwrap().exit_code(),
        WaitStatus::TraceeStop(_, _, status) => status.to_wait4_status(),
    }
}

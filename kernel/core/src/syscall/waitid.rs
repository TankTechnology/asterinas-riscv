// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::{
        ProcessFilter, WaitOptions, WaitStatus, do_wait,
        posix_thread::AsPosixThread,
        signal::{
            c_types::siginfo_t,
            constants::{
                CLD_CONTINUED, CLD_DUMPED, CLD_EXITED, CLD_KILLED, CLD_STOPPED, CLD_TRAPPED, SIGCHLD,
                SIGCONT,
            },
        },
    },
};

pub(super) fn sys_waitid(
    which: u64,
    upid: u64,
    infoq_addr: u64,
    options: u64,
    rusage_addr: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let process_filter = ProcessFilter::from_which_and_id(which, upid as _, ctx)?;
    let wait_options =
        WaitOptions::from_bits(options as u32).ok_or_else(|| errno!(EINVAL, "invalid options"))?;

    // Check for waitid options
    if !wait_options
        .intersects(WaitOptions::WSTOPPED | WaitOptions::WCONTINUED | WaitOptions::WEXITED)
    {
        return Err(errno!(
            EINVAL,
            "at least one of WSTOPPED, WCONTINUED, or WEXITED should be specified"
        ));
    }

    let wait_status = do_wait(process_filter, wait_options, ctx)?;

    let Some(wait_status) = wait_status else {
        // WNOHANG found a matching child without a reportable event.
        // Clear siginfo but leave the optional resource usage buffer alone.
        if infoq_addr != 0 {
            ctx.user_space()
                .write_val(infoq_addr as Vaddr, &siginfo_t::default())?;
        }
        return Ok(SyscallReturn::Return(0));
    };

    if rusage_addr != 0 {
        let usage = super::getrusage::rusage_t::from_wait_status(&wait_status);
        ctx.user_space().write_val(rusage_addr as usize, &usage)?;
    }

    if infoq_addr != 0 {
        let siginfo = {
            let (si_code, si_status) = calculate_si_code_and_si_status(&wait_status);
            let pid = wait_status.pid_in(ctx.process.pid_ns());
            let uid = wait_status.uid();

            let mut siginfo = siginfo_t::new(SIGCHLD, si_code);
            siginfo.set_pid_uid(pid, uid);
            siginfo.set_status(si_status);

            siginfo
        };

        ctx.user_space().write_val(infoq_addr as usize, &siginfo)?;
    }

    Ok(SyscallReturn::Return(0))
}

fn calculate_si_code_and_si_status(wait_status: &WaitStatus) -> (i32, i32) {
    let parse_exit_code = |exit_code: u32| {
        // Linux wait status stores the terminating signal in bits 0..=6 and
        // the core-dump flag in bit 7 (0x80); normal exit codes sit in bits
        // 8..=15. `siginfo.si_status` is the signal number for signal deaths.
        let signum = exit_code & 0x7f;
        if signum != 0 {
            let code = if exit_code & 0x80 != 0 {
                CLD_DUMPED
            } else {
                CLD_KILLED
            };
            (code, signum as i32)
        } else {
            (CLD_EXITED, (exit_code >> 8) as i32)
        }
    };
    match wait_status {
        WaitStatus::Zombie(process) => {
            let exit_code = process.status().exit_code();
            parse_exit_code(exit_code)
        }
        WaitStatus::Stop(_process, signum) => (CLD_STOPPED, signum.as_u8() as i32),
        WaitStatus::Continue(_) | WaitStatus::TraceeContinue(_, _) => {
            (CLD_CONTINUED, SIGCONT.as_u8() as i32)
        }
        WaitStatus::TraceeExit(thread, _) => {
            let exit_code = thread.as_posix_thread().unwrap().exit_code();
            parse_exit_code(exit_code)
        }
        WaitStatus::TraceeStop(_, _, status) => (CLD_TRAPPED, status.to_waitid_si_status()),
    }
}

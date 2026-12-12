// SPDX-License-Identifier: MPL-2.0

//! `rt_sigqueueinfo(2)` and `rt_tgsigqueueinfo(2)`.
//!
//! Both queue a signal carrying a caller-supplied `siginfo_t`. Linux lets the
//! caller choose the `si_code`, but reserves kernel and `kill()` / `tgkill()`
//! codes unless the caller targets its own TID.

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::{
        Pid, kill,
        signal::{
            c_types::siginfo_t,
            constants::SI_TKILL,
            sig_num::SigNum,
            signals::{Signal, raw::RawSignal},
        },
        tgkill,
    },
    thread::Tid,
};

/// Queues a signal with a caller-supplied `siginfo` to the process `pid`.
pub fn sys_rt_sigqueueinfo(
    pid: Pid,
    sig_num: i32,
    info_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let info = ctx.user_space().read_val::<siginfo_t>(info_ptr)?;
    let signal = queued_signal(sig_num, info, pid, ctx)?;
    kill(pid, signal, ctx)?;
    Ok(SyscallReturn::Return(0))
}

/// Queues a signal with a caller-supplied `siginfo` to the thread `tid`.
pub fn sys_rt_tgsigqueueinfo(
    tgid: Pid,
    tid: Tid,
    sig_num: i32,
    info_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let info = ctx.user_space().read_val::<siginfo_t>(info_ptr)?;
    if tgid.cast_signed() <= 0 || tid.cast_signed() <= 0 {
        return_errno_with_message!(Errno::EINVAL, "non-positive TGIDs or TIDs are not valid");
    }
    let signal = queued_signal(sig_num, info, tid, ctx)?;
    tgkill(tid, Some(tgid), signal, ctx)?;
    Ok(SyscallReturn::Return(0))
}

fn queued_signal(
    sig_num: i32,
    mut siginfo: siginfo_t,
    target_tid: Tid,
    ctx: &Context,
) -> Result<Option<Box<dyn Signal>>> {
    // Linux reserves these codes except when the caller targets its own TID.
    // The exception is per thread, not per process (including for a root caller).
    // Reference: <https://github.com/torvalds/linux/blob/v6.12/kernel/signal.c>.
    if (siginfo.si_code >= 0 || siginfo.si_code == SI_TKILL) && target_tid != ctx.posix_thread.tid()
    {
        return_errno_with_message!(
            Errno::EPERM,
            "the caller may only use a kernel or kill() si_code for its own thread"
        );
    }

    // A signal-zero probe still imports and validates siginfo, but never queues it.
    if sig_num == 0 {
        return Ok(None);
    }
    let num = u8::try_from(sig_num)
        .map_err(|_| Error::with_message(Errno::EINVAL, "invalid signal number"))?;
    let num = SigNum::try_from(num)?;

    // Linux takes si_signo from the syscall argument, not the supplied structure.
    siginfo.si_signo = sig_num;
    Ok(Some(Box::new(RawSignal::new(siginfo))))
}

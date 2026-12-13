// SPDX-License-Identifier: MPL-2.0

use super::{
    Pgid, Pid, Process, pid_table,
    posix_thread::AsPosixThread,
    signal::{constants::SIGCONT, sig_num::SigNum, signals::Signal},
};
use crate::{
    prelude::*,
    process::{credentials::capabilities::CapSet, posix_thread::PosixThread},
    security::lsm::hooks as lsm_hooks,
    thread::Tid,
};

/// Sends a signal to a process, using the current process as the sender.
///
/// The credentials of the current process will be checked to determine
/// if it is authorized to send the signal to this particular target process.
///
/// If `signal` is `None`, this method will only check permission without sending
/// any signal.
pub(crate) fn kill(pid: Pid, signal: Option<Box<dyn Signal>>, ctx: &Context) -> Result<()> {
    // Fast path: If the signal is sent to self, we can skip most checks.
    if pid == ctx.process.local_pid() {
        let Some(mut signal) = signal else {
            return Ok(());
        };

        if !ctx.posix_thread.has_signal_blocked(signal.num()) {
            if !prepare_user_signal(&ctx.process, signal.as_mut(), ctx) {
                return Ok(());
            }
            // Killing the current thread does not raise any permission issues.
            return ctx
                .process
                .enqueue_user_signal(signal, Some(ctx.posix_thread));
        }

        return kill_process(ctx.process.as_ref(), Some(signal), ctx);
    }

    // Slow path
    // Linux resolves a positive PID as a task ID, then sends to its thread group.
    // In particular, a nonleader TID is also valid for kill/rt_sigqueueinfo.
    let thread = ctx
        .process
        .pid_ns()
        .thread_of_vtid(pid)
        .ok_or_else(|| errno!(ESRCH, "the target thread does not exist"))?;
    let target = thread.as_posix_thread().unwrap();
    let signum = signal.as_ref().map(|signal| signal.num());
    check_signal_perm(target, ctx, signum)?;

    let receiver = target.process();
    if let Some(mut signal) = signal
        && prepare_user_signal(&receiver, signal.as_mut(), ctx)
    {
        receiver.enqueue_user_signal(signal, None)?;
    }
    Ok(())
}

/// Sends a signal to all processes in a group, using the current process
/// as the sender.
///
/// The credentials of the current process will be checked to determine
/// if it is authorized to send the signal to the target group.
///
/// If `signal` is `None`, this method will only check permission without sending
/// any signal.
pub(crate) fn kill_group<S: Signal + Clone>(
    pgid: Pgid,
    signal: Option<S>,
    ctx: &Context,
) -> Result<()> {
    let process_group = pid_table::pid_table_mut()
        .get_process_group(&pgid)
        .ok_or_else(|| errno!(ESRCH, "the target group does not exist"))?;

    kill_group_members(&process_group, signal, ctx)
}

pub(crate) fn kill_group_members<S: Signal + Clone>(
    process_group: &super::ProcessGroup,
    signal: Option<S>,
    ctx: &Context,
) -> Result<()> {
    let mut result = Ok(());

    let members: Vec<_> = process_group.lock().iter().collect();
    for process in members {
        if process.pid_in(ctx.process.pid_ns()).is_none() {
            continue;
        }
        let res = kill_process(
            &process,
            signal.clone().map(|s| Box::new(s) as Box<dyn Signal>),
            ctx,
        );
        if res.is_err_and(|err| err.error() != Errno::EPERM) {
            result = res;
        }
    }

    result
}

/// Sends a signal to a target thread, using the current process
/// as the sender.
///
/// Checks the target thread belongs to the target process if `tgid` is provided.
///
/// If `signal` is `None`, this method will only check permission without sending
/// any signal.
pub(crate) fn tgkill(
    tid: Tid,
    tgid: Option<Pid>,
    signal: Option<Box<dyn Signal>>,
    ctx: &Context,
) -> Result<()> {
    let thread = ctx
        .process
        .pid_ns()
        .thread_of_vtid(tid)
        .ok_or_else(|| errno!(ESRCH, "the target thread does not exist"))?;
    let target_posix_thread = thread.as_posix_thread().unwrap();
    if let Some(tgid) = tgid
        && target_posix_thread.process().pid_in(ctx.process.pid_ns()) != Some(tgid)
    {
        return Err(errno!(
            ESRCH,
            "the combination of the TGID and the TID is not valid"
        ));
    }

    // Check permission
    let signum = signal.as_ref().map(|signal| signal.num());
    check_signal_perm(target_posix_thread, ctx, signum)?;

    if thread.is_exited() {
        return Ok(());
    }

    if let Some(mut signal) = signal
        && prepare_user_signal(&target_posix_thread.process(), signal.as_mut(), ctx)
    {
        // We've checked the permission issues above.
        // FIXME: We should take some lock while checking the permission to avoid race conditions.
        target_posix_thread
            .process()
            .enqueue_user_signal(signal, Some(target_posix_thread))?;
    }

    Ok(())
}

/// Sends a signal to all processes except current process and init process, using
/// the current process as the sender.
///
/// The credentials of the current process will be checked to determine
/// if it is authorized to send the signal to the target group.
pub(crate) fn kill_all<S: Signal + Clone>(signal: Option<S>, ctx: &Context) -> Result<()> {
    let mut result = Ok(());

    let members: Vec<_> = pid_table::pid_table_mut().iter_processes().collect();
    for process in members {
        if Arc::ptr_eq(&ctx.process, &process)
            || !process
                .pid_in(ctx.process.pid_ns())
                .is_some_and(|pid| pid > 1)
        {
            continue;
        }

        let res = kill_process(
            &process,
            signal.clone().map(|s| Box::new(s) as Box<dyn Signal>),
            ctx,
        );
        if res.is_err_and(|err| err.error() != Errno::EPERM) {
            result = res;
        }
    }

    result
}

pub(crate) fn kill_process(
    process: &Process,
    signal: Option<Box<dyn Signal>>,
    ctx: &Context,
) -> Result<()> {
    let signum = signal.as_ref().map(|signal| signal.num());
    let target_main_thread = process.main_thread();
    check_signal_perm(target_main_thread.as_posix_thread().unwrap(), ctx, signum)?;

    if let Some(mut signal) = signal
        && prepare_user_signal(process, signal.as_mut(), ctx)
    {
        process.enqueue_user_signal(signal, None)?;
    }

    Ok(())
}

/// Within a nested namespace its init only receives signals it handles.
/// Ancestor namespaces may additionally deliver SIGKILL and SIGSTOP.
fn prepare_user_signal(receiver: &Process, signal: &mut dyn Signal, ctx: &Context) -> bool {
    use crate::process::signal::{
        constants::{SIGKILL, SIGSTOP},
        sig_action::SigAction,
    };
    signal.set_sender_for(&ctx.process, receiver);
    if receiver.local_pid() != 1 || receiver.pid_ns().is_init() {
        return true;
    }
    if matches!(signal.num(), SIGKILL | SIGSTOP)
        && !Arc::ptr_eq(ctx.process.pid_ns(), receiver.pid_ns())
    {
        return true;
    }
    matches!(
        receiver.sig_dispositions().lock().lock().get(signal.num()),
        SigAction::User { .. }
    )
}

// Reference: <https://elixir.bootlin.com/linux/v6.17/source/kernel/signal.c#L799>.
fn check_signal_perm(target: &PosixThread, ctx: &Context, signum: Option<SigNum>) -> Result<()> {
    let target_process = target.process();

    if Arc::ptr_eq(&target_process, &ctx.process) {
        return Ok(());
    }

    let current_cred = ctx.posix_thread.credentials();
    let target_cred = target.credentials();
    if current_cred.euid() == target_cred.suid()
        || current_cred.euid() == target_cred.ruid()
        || current_cred.ruid() == target_cred.suid()
        || current_cred.ruid() == target_cred.ruid()
    {
        return Ok(());
    }

    let target_user_ns = target_process.user_ns().lock().clone();
    if lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        target_user_ns.as_ref(),
        ctx.posix_thread,
        CapSet::KILL,
    ))
    .is_ok()
    {
        return Ok(());
    }

    if let Some(signum) = signum
        && signum == SIGCONT
    {
        let target_sid = target_process.sid();
        let current_sid = ctx.process.sid();
        if target_sid == current_sid {
            return Ok(());
        }
    }

    Err(errno!(
        EPERM,
        "sending signal to the target process or thread is not allowed"
    ))
}

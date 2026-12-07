// SPDX-License-Identifier: MPL-2.0

pub mod c_types;
pub mod constants;
pub(in crate::process) mod job_control;
mod pause;
mod pending;
mod poll;
pub(crate) mod provenance;
pub mod sig_action;
pub mod sig_disposition;
pub mod sig_mask;
pub mod sig_num;
pub mod sig_queues;
mod sig_stack;
pub mod signals;

use align_ext::AlignExt;
use c_types::{siginfo_t, ucontext_t};
use constants::SIGSEGV;
use ostd::{
    arch::cpu::context::{FpuContext, UserContext},
    mm::VmIo,
    user::UserContextApi,
};
pub use pause::{Pause, PauseReason, with_sigmask_changed};
pub use pending::{DequeuedSignal, HandlePendingSignal};
pub use poll::{PollAdaptor, PollHandle, Pollable, Pollee, Poller};
use sig_action::{SigAction, SigActionFlags, SigDefaultAction, SigHandler};
use sig_mask::SigMask;
use sig_num::SigNum;
pub use sig_stack::{SigStack, SigStackFlags, SigStackStatus};

use super::posix_thread::ThreadLocal;
use crate::{
    cpu::LinuxAbi,
    prelude::*,
    process::{
        ResourceType, TermStatus,
        posix_thread::{ContextPthreadAdminApi, do_exit_group, ptrace::PtraceStopResult},
        signal::{c_types::stack_t, constants::SIGKILL},
    },
};

/// Whether the current process allows core dumps (`RLIMIT_CORE` above zero).
fn core_dumps_enabled(ctx: &Context) -> bool {
    let limit = ctx
        .process
        .resource_limits()
        .get_rlimit(ResourceType::RLIMIT_CORE)
        .get_raw_rlimit();
    limit.cur > 0
}

pub trait SignalContext {
    /// Sets signal handler arguments.
    fn set_arguments(&mut self, sig_num: SigNum, siginfo_addr: usize, ucontext_addr: usize);
}

/// Handles a pending signal for the current process.
pub fn handle_pending_signal(user_ctx: &mut UserContext, ctx: &Context) {
    ctx.process.notify_group_stop();
    // This runs once per system call, and the overwhelming majority of them
    // happen with nothing queued. Both queues keep an atomic count, so the
    // common path can skip the disposition and job-control locks that
    // `dequeue_pending_signal` takes. A signal enqueued right after this check
    // is picked up on the next syscall, exactly as it would be if the enqueue
    // had happened one system call later.
    if ctx.posix_thread.sig_queues().is_empty() && ctx.process.sig_queues().is_empty() {
        return;
    }
    // A temporary mask belongs to the whole delivery decision, not one stop
    // checkpoint or one internal restart code. Keep its saved original in
    // ThreadLocal until a user handler consumes it or the final return restores
    // it. This also covers nonrestartable ppoll and tracer-cancelled restarts.
    // Ignored/suppressed signals and default CONT do not complete the delivery
    // decision. Keep scanning with the temporary mask until a user handler is
    // prepared, a stop checkpoint is needed, or no eligible signal remains.
    while let Some((dequeued, sig_action)) = dequeue_pending_signal(ctx) {
        let (signal, sig_action) = if dequeued.num() != SIGKILL {
            match ctx.posix_thread.ptrace_stop(dequeued, ctx, user_ctx) {
                PtraceStopResult::Continued(Some(dequeued)) => {
                    // Note that this `dequeued` object outputted by `ptrace_stop`
                    // might be different from the input `dequeued` object
                    // because of tracer manipulation.
                    // But we name both `dequeued` anyway.

                    let sig_num = dequeued.num();
                    if ctx.posix_thread.sig_mask().contains(sig_num) {
                        // Requeue the injected signal to the same signal queue as the
                        // dequeued stop signal (thread queue or process queue).
                        //
                        // Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/kernel/signal.c#L2770>
                        requeue_signal(ctx, dequeued);
                        continue;
                    }

                    (dequeued.unwrap(), get_sig_action(ctx, sig_num))
                }
                PtraceStopResult::Continued(None) => continue,
                PtraceStopResult::Interrupted => {
                    match dequeue_pending_signal(ctx) {
                        Some((dequeued, action)) if dequeued.num() == SIGKILL => {
                            (dequeued.unwrap(), action)
                        }
                        // SIGKILL was consumed by a sibling thread; this thread will be
                        // terminated as part of the process-wide exit.
                        _ => return,
                    }
                }
                PtraceStopResult::NotTraced(dequeued) => (dequeued.unwrap().unwrap(), sig_action),
            }
        } else {
            (dequeued.unwrap(), sig_action)
        };

        let sig_num = signal.num();
        provenance::trace_delivery(sig_num, ctx);
        match sig_action.handler() {
            SigHandler::Ign => {
                debug!("Ignore signal {:?}", sig_num);
            }
            SigHandler::User(handler_addr) => {
                let flags = sig_action.flags();
                if flags.contains(SigActionFlags::SA_RESETHAND) {
                    // In Linux, SA_RESETHAND corresponds to SA_ONESHOT,
                    // which means the user handler will be executed only once and then reset to the default.
                    // Reference: <https://elixir.bootlin.com/linux/v6.0.9/source/kernel/signal.c#L2761>.
                    let sig_dispositions = ctx.process.sig_dispositions().lock();
                    let mut sig_dispositions = sig_dispositions.lock();
                    sig_dispositions.set_default(sig_num);
                }

                let restore_sig_mask = ctx.thread_local.sig_mask_saved().take();
                let restart_code = user_ctx.syscall_ret();
                if is_restart_code(restart_code) && ctx.thread_local.orig_syscall_ret().is_some() {
                    if restart_code == -(Errno::ERESTARTSYS as i32) as usize
                        && flags.contains(SigActionFlags::SA_RESTART)
                    {
                        restart_syscall_if_needed(user_ctx, ctx);
                    } else {
                        user_ctx.set_syscall_ret(-(Errno::EINTR as i32) as usize);
                    }
                }

                if let Err(e) = handle_user_signal(
                    ctx,
                    sig_num,
                    handler_addr,
                    flags,
                    sig_action.restorer_addr(),
                    sig_action.mask(),
                    restore_sig_mask,
                    user_ctx,
                    signal.to_info(),
                ) {
                    debug!("Failed to handle user signal: {:?}", e);
                    // If signal handling fails, the process should be terminated with SIGSEGV.
                    // Reference: <https://elixir.bootlin.com/linux/v6.13/source/kernel/signal.c#L3082>
                    //
                    // FIXME: Linux converts a signal-frame setup failure into a SIGSEGV delivery,
                    // instead of killing the process directly.
                    // This can be observed in LTP test `signal06`.
                    do_exit_group(TermStatus::Killed(SIGSEGV), ctx, user_ctx);
                }
                return;
            }
            SigHandler::Dfl
                if ctx.process.is_init_process()
                    || (ctx.process.is_ns_init() && !signal.forces_namespace_init()) =>
            {
                // From Linux man pages "kill(2)":
                // "The only signals that can be sent to process ID 1, the init process, are those for
                // which init has explicitly installed signal handlers."
            }
            SigHandler::Dfl => {
                let sig_default_action = SigDefaultAction::from_signum(sig_num);
                debug!("sig_default_action = {:?}", sig_default_action);

                match sig_default_action {
                    SigDefaultAction::Core | SigDefaultAction::Term => {
                        debug!(
                            "PID {}: terminating on signal {}",
                            ctx.process.pid(),
                            sig_num.sig_name()
                        );
                        // The signal terminates the current process. Therefore, we should exit here.
                        // A core-dumping signal reports `WCOREDUMP` in the wait
                        // status when core dumps are enabled, even though this
                        // kernel does not write a core file.
                        let term_status = match sig_default_action {
                            SigDefaultAction::Core if core_dumps_enabled(ctx) => {
                                TermStatus::KilledWithCore(sig_num)
                            }
                            _ => TermStatus::Killed(sig_num),
                        };
                        do_exit_group(term_status, ctx, user_ctx);
                        return;
                    }
                    SigDefaultAction::Ign => {}
                    SigDefaultAction::Stop => {
                        ctx.process.stop_if_selected(ctx.posix_thread, sig_num);
                        if ctx.process.is_stopped() {
                            return;
                        }
                    }
                    // Continuing is exclusively a generation-time effect. Delivering
                    // an older CONT must not undo a newer STOP.
                    SigDefaultAction::Cont => {}
                }
            }
        }
    }
}

/// Restarts an interrupted syscall when no non-restarting handler was delivered.
///
/// Stop checkpoints and ignored/suppressed signals must retain ERESTARTSYS until
/// the final return-to-user decision. Otherwise a stopped sibling's blocked read
/// spuriously returns EINTR even though it received no caught signal.
pub(crate) fn restart_syscall_if_needed(user_ctx: &mut UserContext, ctx: &Context) {
    // No handler consumed this temporary mask. Restore it at the final return
    // boundary even if a tracer cancelled restart or replaced the return value.
    if let Some(mask) = ctx.thread_local.sig_mask_saved().take() {
        ctx.set_sig_mask(mask);
    }

    let restart_code = user_ctx.syscall_ret();
    if !is_restart_code(restart_code) {
        return;
    }
    let Some(original) = ctx.thread_local.orig_syscall_ret() else {
        return;
    };

    #[cfg(target_arch = "x86_64")]
    const SYSCALL_INSTR_LEN: usize = 2;
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    const SYSCALL_INSTR_LEN: usize = 4;

    let Some(restart_pc) = user_ctx
        .instruction_pointer()
        .checked_sub(SYSCALL_INSTR_LEN)
    else {
        // A tracer may have replaced the instruction pointer. Do not let an
        // invalid userspace PC underflow a kernel arithmetic operation.
        user_ctx.set_syscall_ret(-(Errno::EINTR as i32) as usize);
        return;
    };
    user_ctx.set_syscall_ret(original);
    if restart_code == -(Errno::ERESTART_RESTARTBLOCK as i32) as usize {
        user_ctx.set_syscall_num(crate::syscall::SYS_RESTART_SYSCALL as usize);
    }
    user_ctx.set_instruction_pointer(restart_pc);
}

fn is_restart_code(value: usize) -> bool {
    [
        Errno::ERESTARTSYS,
        Errno::ERESTARTNOHAND,
        Errno::ERESTART_RESTARTBLOCK,
    ]
    .iter()
    .any(|errno| value == -(*errno as i32) as usize)
}

fn dequeue_pending_signal(ctx: &Context) -> Option<(DequeuedSignal, SigAction)> {
    let posix_thread = ctx.posix_thread;

    let sig_dispositions = ctx.process.sig_dispositions().lock();
    let sig_dispositions = sig_dispositions.lock();

    // Never acquire ptrace state while holding the signal coordinator. A tracer
    // may replace any selected signal with STOP, so prepare eligibility before
    // entering its wait and never recreate it after a concurrent CONT.
    let is_traced = posix_thread.is_traced();
    let mut control = ctx.process.signal_job_control().lock();
    control.select(&mut posix_thread.selected_stop().lock(), false);
    // A stopped task may only consume SIGKILL. In particular, preparing a user
    // handler here would remove the signal from pending before SIGCONT. Check
    // the stop state under the same coordinator as signal generation.
    let sig_mask = if posix_thread.group_stop_participant().lock().must_stop() {
        !SigMask::from(SIGKILL)
    } else {
        posix_thread.sig_mask()
    };
    let (signal, sig_num, sig_action) = loop {
        let signal = pending::dequeue_signal(posix_thread, &ctx.process, &sig_mask)?;
        let sig_num = signal.num();
        let sig_action = sig_dispositions.get(sig_num);
        if sig_action.will_ignore(sig_num) && !is_traced {
            continue;
        }

        break (signal, sig_num, sig_action);
    };
    // Prepare all selections: PTRACE_SEIZE can attach after the snapshot above,
    // and the tracer may then replace this signal with STOP.
    control.select(&mut posix_thread.selected_stop().lock(), true);
    drop(control);

    debug!(
        "sig_num = {:?}, sig_name = {}, sig_action = {:#x?}",
        sig_num,
        sig_num.sig_name(),
        sig_action
    );

    Some((signal, sig_action))
}

/// Re-queue the ptrace-captured signal.
///
/// This appends to the tail of the origin queue,
/// which (a) loses same-number RT-signal send-order FIFO and
/// (b) allows newer lower-numbered standard signals queued
/// during the ptrace stop to preempt this signal.
/// This is intentionally consistent with Linux's behaviors.
fn requeue_signal(ctx: &Context, signal: DequeuedSignal) {
    match signal {
        DequeuedSignal::FromProcess(signal) => ctx.process.enqueue_signal(signal),
        DequeuedSignal::FromThread(signal) => ctx.posix_thread.enqueue_signal(signal),
    }
}

fn get_sig_action(ctx: &Context, sig_num: SigNum) -> SigAction {
    let sig_dispositions = ctx.process.sig_dispositions().lock();
    let sig_dispositions = sig_dispositions.lock();
    sig_dispositions.get(sig_num)
}

pub(crate) fn deliver_seccomp_trap(ctx: &Context, user_ctx: &mut UserContext, info: siginfo_t) {
    let sig_num = constants::SIGSYS;
    if ctx.posix_thread.sig_mask().contains(sig_num) {
        do_exit_group(TermStatus::Killed(sig_num), ctx, user_ctx);
        return;
    }
    let sig_action = get_sig_action(ctx, sig_num);
    let SigHandler::User(handler_addr) = sig_action.handler() else {
        do_exit_group(TermStatus::Killed(sig_num), ctx, user_ctx);
        return;
    };
    let flags = sig_action.flags();
    if flags.contains(SigActionFlags::SA_RESETHAND) {
        ctx.process
            .sig_dispositions()
            .lock()
            .lock()
            .set_default(sig_num);
    }
    if handle_user_signal(
        ctx,
        sig_num,
        handler_addr,
        flags,
        sig_action.restorer_addr(),
        sig_action.mask(),
        None,
        user_ctx,
        info,
    )
    .is_err()
    {
        do_exit_group(TermStatus::Killed(SIGSEGV), ctx, user_ctx);
    }
}

#[expect(clippy::too_many_arguments)]
pub fn handle_user_signal(
    ctx: &Context,
    sig_num: SigNum,
    handler_addr: Vaddr,
    flags: SigActionFlags,
    restorer_addr: Vaddr,
    mut mask: SigMask,
    mask_to_restore: Option<SigMask>,
    user_ctx: &mut UserContext,
    sig_info: siginfo_t,
) -> Result<()> {
    debug!("sig_num = {:?}, signame = {}", sig_num, sig_num.sig_name());
    debug!("handler_addr = 0x{:x}", handler_addr);
    debug!("flags = {:?}", flags);
    debug!("restorer_addr = 0x{:x}", restorer_addr);
    debug!("mask = {:?}, mask_to_restore = {:?}", mask, mask_to_restore);

    if flags.contains_unsupported_flag() {
        warn!("Unsupported signal flags: {:?}", flags);
    }

    if !flags.contains(SigActionFlags::SA_NODEFER) {
        // Add the current signal to `mask`.
        mask += sig_num;
    }

    // Block signals in `mask` while running the signal handler.
    let old_mask = ctx.posix_thread.sig_mask();
    let mask_to_restore = mask_to_restore.unwrap_or(old_mask);
    ctx.set_sig_mask(old_mask + mask);

    // Set up the signal stack.
    let mut stack_pointer = if let Some(sp) =
        use_alternate_signal_stack(flags, ctx.thread_local, user_ctx.stack_pointer())
    {
        sp as u64
    } else {
        // Just use the user stack.
        let sp = user_ctx.stack_pointer() as u64;

        // Prevent corruption of the current stack. Architectures like as x86-64 have red zones
        // that can be accessed below the SP. Signal handlers must not write to these zones.
        // FIXME: This may not be necessary for all architectures.
        sp.wrapping_sub(128)
    };

    let user_space = ctx.user_space();

    // 1. Write `siginfo_t`.
    stack_pointer = alloc_aligned_in_user_stack(
        stack_pointer,
        size_of::<siginfo_t>(),
        align_of::<siginfo_t>(),
    );
    user_space.write_val(stack_pointer as _, &sig_info)?;
    let siginfo_addr = stack_pointer;

    // 2. Write `ucontext_t`.

    // Save the current signal stack information.
    let uc_stack = {
        let mut sig_stack = ctx.thread_local.sig_stack().borrow_mut();
        let stack = stack_t::from(&*sig_stack);

        if sig_stack.flags().contains(SigStackFlags::SS_AUTODISARM) {
            sig_stack.reset();
        }

        stack
    };

    let mut ucontext = ucontext_t {
        uc_stack,
        uc_sigmask: mask_to_restore.into(),
        ..Default::default()
    };

    // Save general-purpose registers.
    ucontext.uc_mcontext.copy_user_regs_from(user_ctx);

    // Clone and reset the FPU context.
    let supp = ctx.thread_local.supp_user_context();
    let fpu_context = supp.fpu().get();
    let fpu_context_bytes = fpu_context.as_bytes();
    supp.fpu().set(FpuContext::new());

    cfg_if::cfg_if! {
        if #[cfg(target_arch = "x86_64")] {
            // Align the FPU context address to the 64-byte boundary so that the
            // user program can use the XSAVE/XRSTOR instructions at that address,
            // if necessary.
            let fpu_context_addr =
                alloc_aligned_in_user_stack(stack_pointer, fpu_context_bytes.len(), 64);
            let ucontext_addr = alloc_aligned_in_user_stack(
                fpu_context_addr,
                size_of::<ucontext_t>(),
                align_of::<ucontext_t>(),
            );
            ucontext
                .uc_mcontext
                .set_fpu_context_addr(fpu_context_addr as _);

            const UC_FP_XSTATE: u64 = 1 << 0;
            ucontext.uc_flags = UC_FP_XSTATE;
        } else if #[cfg(target_arch = "riscv64")] {
            // Reference:
            // <https://elixir.bootlin.com/linux/v6.17.5/source/arch/riscv/include/uapi/asm/ptrace.h#L94-L98>,
            // <https://elixir.bootlin.com/linux/v6.17.5/source/arch/riscv/include/uapi/asm/ptrace.h#L69-L77>.
            const FP_STATE_SIZE: usize =
                size_of::<ostd::arch::cpu::context::QFpuContext>() + 3 * size_of::<u32>();

            let ucontext_addr = alloc_aligned_in_user_stack(
                stack_pointer,
                size_of::<ucontext_t>() + FP_STATE_SIZE,
                align_of::<ucontext_t>(),
            );
            let fpu_context_addr = (ucontext_addr as usize) + size_of::<ucontext_t>();
        } else if #[cfg(target_arch = "loongarch64")] {
            // FIXME: It seems that we need to allocate an `sctx_info` structure.
            // Reference: <https://elixir.bootlin.com/linux/v6.15.7/source/arch/loongarch/kernel/signal.c#L848>
            let ucontext_addr = alloc_aligned_in_user_stack(
                stack_pointer,
                size_of::<ucontext_t>() + fpu_context_bytes.len(),
                align_of::<ucontext_t>(),
            );
            // TODO: Set the flags in the context structure.
            // Reference: <https://elixir.bootlin.com/linux/v6.15.7/source/arch/loongarch/kernel/signal.c#L805>
            let fpu_context_addr = (ucontext_addr as usize) + size_of::<ucontext_t>();
        } else {
            compile_error!("unsupported target");
        }
    }

    user_space.write_bytes(fpu_context_addr as _, fpu_context_bytes)?;
    user_space.write_val(ucontext_addr as _, &ucontext)?;

    // Align the SP to the 16-byte boundary. This is required by the x86-64 ABI before calling any
    // function.
    stack_pointer = ucontext_addr.align_down(16);

    // 3. Write the address of the restorer code.
    let retaddr = if flags.contains(SigActionFlags::SA_RESTORER) {
        restorer_addr
    } else {
        cfg_if::cfg_if! {
            if #[cfg(target_arch = "riscv64")] {
                ctx.user_space().vmar().process_vm().vdso_base()
                    + crate::vdso::__VDSO_RT_SIGRETURN_OFFSET
            } else {
                // Note that this should already be rejected at the `rt_sigaction` system call.
                return_errno_with_message!(
                    Errno::EINVAL,
                    "this architecture currently requires SA_RESTORER"
                )
            }
        }
    };
    cfg_if::cfg_if! {
        if #[cfg(target_arch = "x86_64")] {
            stack_pointer = write_u64_to_user_stack(stack_pointer, retaddr as u64)?;
        } else if #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))] {
            user_ctx.set_ra(retaddr);
        } else {
            compile_error!("unsupported target");
        }
    }

    debug!(
        "Before calling to signal handler: stack_pointer = 0x{:x}",
        stack_pointer
    );

    // 4. Set correct register values.
    user_ctx.set_instruction_pointer(handler_addr as _);
    user_ctx.set_stack_pointer(stack_pointer as usize);
    // Set parameters of the signal handler.
    if flags.contains(SigActionFlags::SA_SIGINFO) {
        user_ctx.set_arguments(sig_num, siginfo_addr as usize, ucontext_addr as usize);
    } else {
        user_ctx.set_arguments(sig_num, 0, 0);
    }
    // Perform CPU architecture-dependent logic.
    cfg_if::cfg_if! {
        if #[cfg(target_arch = "x86_64")] {
            // Clear the DF flag. This is to conform to x86-64 calling conventions.
            const X86_RFLAGS_DF: usize = 1 << 10; // Bit 10 is the DF flag.
            user_ctx.general_regs_mut().rflags &= !X86_RFLAGS_DF;
        }
    }

    Ok(())
}

/// Uses the alternate signal stack configured via `sigaltstack`.
///
/// If the current stack pointer `sp` is already within the alternate signal stack
/// or if the stack is disabled, this function returns `None`.
/// Otherwise, it returns the starting stack pointer of the alternate signal stack.
fn use_alternate_signal_stack(
    flags: SigActionFlags,
    thread_local: &ThreadLocal,
    sp: usize,
) -> Option<usize> {
    if !flags.contains(SigActionFlags::SA_ONSTACK) {
        return None;
    }

    let sig_stack = thread_local.sig_stack().borrow();

    if sig_stack.active_status(sp) != SigStackStatus::Inactive {
        return None;
    }

    // Overflow checks are done in the `sigaltstack` system call.
    Some(sig_stack.base() + sig_stack.size())
}

/// Writes a `u64` integer to the user's stack.
#[cfg(target_arch = "x86_64")]
fn write_u64_to_user_stack(sp: u64, value: u64) -> Result<u64> {
    use crate::context::current_userspace;

    let sp = sp.wrapping_sub(size_of::<u64>() as u64);
    current_userspace!().write_val(sp as _, &value)?;
    Ok(sp)
}

/// Allocates `size` bytes on the user's stack.
///
/// The allocation will be aligned to `align`, which must be a power of two.
fn alloc_aligned_in_user_stack(sp: u64, size: usize, align: usize) -> u64 {
    sp.wrapping_sub(size as u64).align_down(align as u64)
}

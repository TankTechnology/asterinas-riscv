// SPDX-License-Identifier: MPL-2.0

use ostd::{
    arch::cpu::context::UserContext,
    irq::DisabledLocalIrqGuard,
    mm::VmIo,
    sync::Waiter,
    task::{Task, TaskOptions},
    user::{ReturnReason, UserContextApi, UserMode, UserModeHooks},
};

use super::{Thread, oops};
#[cfg(target_arch = "riscv64")]
use crate::first_process_diag::FirstProcessDiagnostics;
use crate::{
    context::current_userspace,
    cpu::LinuxAbi,
    prelude::*,
    process::{
        posix_thread::{AsPosixThread, FIRST_POSIX_TID, ThreadLocal, ptrace::PtraceStopResult},
        signal::{
            HandlePendingSignal, PauseReason, handle_pending_signal, restart_syscall_if_needed,
        },
    },
    syscall::handle_syscall,
    thread::{AsThread, exception::handle_exception},
    vm::vmar::is_userspace_vaddr,
};

/// create new task with userspace and parent process
pub(crate) fn create_new_user_task(
    user_ctx: Box<UserContext>,
    thread_ref: Arc<Thread>,
    thread_local: ThreadLocal,
) -> Result<Task> {
    let user_task_entry = move |user_ctx: UserContext| {
        let current_task = Task::current().unwrap();
        let current_thread = current_task.as_thread().unwrap();
        let current_posix_thread = current_thread.as_posix_thread().unwrap();
        let current_thread_local = current_task.as_thread_local().unwrap();
        let current_process = current_posix_thread.process();
        let (stop_waiter, _) = Waiter::new_pair();

        let mut user_mode = UserMode::new(user_ctx);
        debug!(
            "task entry: rip = {:#x}, rsp = {:#x}, rax = {:#x}",
            user_mode.context().instruction_pointer(),
            user_mode.context().stack_pointer(),
            user_mode.context().syscall_ret(),
        );

        // The `clone` syscall may require the child process to write its thread TID to the
        // specified address. Make sure that the store operation completes before we return control
        // to user space in the child process.
        let child_tid_ptr = current_thread_local.set_child_tid().get();
        if is_userspace_vaddr(child_tid_ptr) {
            // At this point, we can do almost nothing if the address is not valid and the store
            // operation fails. So we ignore the error here.
            let _ = current_userspace!().write_val(
                child_tid_ptr,
                &current_posix_thread.local_tid(&current_process),
            );
        }

        let ctx = Context {
            process: current_process,
            thread_local: current_thread_local,
            posix_thread: current_posix_thread,
            thread: current_thread.as_ref(),
            task: &current_task,
        };

        #[cfg(target_arch = "riscv64")]
        let mut first_process_diagnostics = None;

        // The startup method is only executed when the first user thread starts up.
        if ctx.posix_thread.tid() == FIRST_POSIX_TID {
            crate::init::on_first_process_startup(&ctx);
            #[cfg(target_arch = "riscv64")]
            {
                first_process_diagnostics = FirstProcessDiagnostics::new_if_active();
            }
        }

        let prepare_user_entry = |ctx: &Context,
                                  user_ctx: &mut UserContext,
                                  #[cfg(target_arch = "riscv64")] diagnostics: &mut Option<
            FirstProcessDiagnostics,
        >|
         -> bool {
            // Fast path: skip signal/group-stop processing when nothing is pending.
            if ctx.has_kernel_event() {
                // This checkpoint also precedes a cloned thread's first user entry.
                handle_pending_signal(user_ctx, ctx);
                while !ctx.thread.is_exited() && ctx.process.thread_must_stop(ctx.posix_thread) {
                    ctx.posix_thread.group_stop(ctx, user_ctx);
                    // CONT changes the predicate at generation time. Only KILL
                    // interrupts the wait; ordinary signals remain pending.
                    let _ = stop_waiter.pause_until_by(
                        || {
                            // A CONT followed immediately by STOP may leave the
                            // group stopped again before this waiter runs. It must
                            // return to acknowledge the new obligation, not sleep
                            // indefinitely on the previous episode's confirmation.
                            (!ctx.process.thread_must_stop(ctx.posix_thread)
                                || ctx.process.has_group_stop_checkpoint(ctx.posix_thread))
                            .then_some(())
                        },
                        PauseReason::StopBySignal,
                    );
                    handle_pending_signal(user_ctx, ctx);
                }
            }
            if ctx.thread.is_exited() {
                return true;
            }
            if (user_ctx.syscall_ret() as isize) <= -(Errno::ERESTARTSYS as isize)
                || ctx.thread_local.sig_mask_saved().get().is_some()
            {
                restart_syscall_if_needed(user_ctx, ctx);
            }
            #[cfg(target_arch = "riscv64")]
            if let Some(diagnostics) = diagnostics.as_mut() {
                diagnostics.on_user_enter(user_ctx);
            }
            false
        };

        if current_thread.is_exited() {
            return;
        }
        if prepare_user_entry(
            &ctx,
            user_mode.context_mut(),
            #[cfg(target_arch = "riscv64")]
            &mut first_process_diagnostics,
        ) {
            return;
        }

        // Execute the user code
        user_mode.loop_with_until(&ctx, |ctx, return_reason, user_ctx| {
            // Handle user events
            match return_reason {
                ReturnReason::UserException => {
                    let exception = user_ctx.take_exception().unwrap();
                    #[cfg(target_arch = "riscv64")]
                    if let Some(diagnostics) = first_process_diagnostics.as_mut() {
                        diagnostics.on_user_exception(user_ctx, &exception);
                    }
                    ctx.thread_local.set_orig_syscall_ret(None);
                    handle_exception(ctx, user_ctx, exception)
                }
                ReturnReason::UserSyscall => {
                    #[cfg(target_arch = "riscv64")]
                    if let Some(diagnostics) = first_process_diagnostics.as_mut() {
                        diagnostics.on_user_syscall_trap(user_ctx);
                    }
                    ctx.thread_local
                        .set_orig_syscall_ret(Some(user_ctx.syscall_ret()));

                    let is_traced = ctx.posix_thread.tracer().is_some();
                    let interrupted = is_traced
                        && matches!(
                            ctx.posix_thread.ptrace_may_stop_on_syscall(ctx, user_ctx),
                            PtraceStopResult::Interrupted
                        );
                    if !interrupted {
                        #[cfg(target_arch = "riscv64")]
                        if let Some(diagnostics) = first_process_diagnostics.as_mut() {
                            diagnostics.on_syscall_enter(user_ctx);
                        }
                        handle_syscall(ctx, user_ctx);
                        #[cfg(target_arch = "riscv64")]
                        if let Some(diagnostics) = first_process_diagnostics.as_mut() {
                            diagnostics.on_syscall_return(user_ctx);
                        }

                        if is_traced || ctx.posix_thread.tracer().is_some() {
                            ctx.posix_thread.ptrace_may_stop_on_syscall(ctx, user_ctx);
                        }
                    }
                }
                ReturnReason::KernelEvent => {
                    #[cfg(target_arch = "riscv64")]
                    if let Some(diagnostics) = first_process_diagnostics.as_mut() {
                        diagnostics.on_kernel_event(user_ctx);
                    }
                    ctx.thread_local.set_orig_syscall_ret(None);
                }
            };

            // Exit if the thread terminates
            if ctx.thread.is_exited() {
                return true;
            }

            if ctx.posix_thread.take_memory_throttle() {
                crate::pressure::throttle_memory_high();
            }

            prepare_user_entry(
                ctx,
                user_ctx,
                #[cfg(target_arch = "riscv64")]
                &mut first_process_diagnostics,
            )
        });
    };

    let user_task_func = move || user_task_entry(*user_ctx);

    TaskOptions::new(move || {
        // TODO: If a kernel "oops" is caught, we should kill the entire
        // process rather than just ending the thread.
        let _ = oops::catch_panics_as_oops(user_task_func);
    })
    .data(thread_ref)
    .local_data(thread_local)
    .build()
    .map_err(Error::from)
}

impl UserModeHooks for Context<'_> {
    #[inline(always)]
    fn has_kernel_event(&self) -> bool {
        self.process.has_group_stop_work(self.posix_thread) || self.has_pending()
    }

    #[inline(always)]
    fn pre_user_run(&self, guard: &DisabledLocalIrqGuard) {
        self.thread_local
            .supp_user_context()
            .before_user_exec(guard);
        self.posix_thread.cpu_time.enter_user(guard);
    }

    #[inline(always)]
    fn post_user_run(&self, guard: &DisabledLocalIrqGuard) {
        self.posix_thread.cpu_time.leave_user(guard);
    }

    #[cfg(target_arch = "riscv64")]
    #[inline(always)]
    fn prepare_fast_syscall(&self, user_ctx: &mut UserContext, _guard: &DisabledLocalIrqGuard) {
        let user_ns = self.thread_local.borrow_user_ns();
        let enabled = user_ns.is_init()
            && self.posix_thread.tracer().is_none()
            && self.posix_thread.seccomp_mode() == 0
            && !self.has_kernel_event()
            && !self.thread.is_exited()
            && !crate::trace::events::syscall::SYS_ENTER.enabled()
            && !crate::trace::events::syscall::SYS_EXIT.enabled();
        if enabled {
            let creds = self.posix_thread.credentials();
            let umask = self.thread_local.borrow_fs().umask_atomic();
            user_ctx.set_fast_syscall_ids(
                true,
                [
                    self.process.local_pid() as usize,
                    self.process.local_ppid() as usize,
                    u32::from(creds.ruid()) as usize,
                    u32::from(creds.euid()) as usize,
                    u32::from(creds.rgid()) as usize,
                    u32::from(creds.egid()) as usize,
                    self.posix_thread.local_tid(&self.process) as usize,
                ],
                Some(umask),
            );
        } else {
            user_ctx.set_fast_syscall_ids(false, [0; 7], None);
        }
    }
}

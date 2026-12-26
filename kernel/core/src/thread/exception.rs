// SPDX-License-Identifier: MPL-2.0

use ostd::{
    arch::cpu::context::{CpuException, UserContext},
    task::Task,
};

use crate::{
    prelude::*,
    process::{
        posix_thread::{AsPosixThread, PosixThread},
        signal::{
            constants::{BUS_ADRERR, SIGBUS},
            signals::fault::FaultSignal,
        },
    },
    thread::kernel_thread::AsKernelThread,
    vm::vmar::{PageFaultError, PageFaultInfo, Vmar},
};

pub(super) fn handle_exception(ctx: &Context, user_ctx: &UserContext, exception: CpuException) {
    crate::trace::function_entry("handle_exception");
    debug!("handle exception: {:#x?}", exception);

    if let Ok(page_fault_info) = PageFaultInfo::try_from(&exception) {
        page_fault_info.trace_user_fault(ctx.process.pid(), ctx.posix_thread.tid());
        let user_space = ctx.user_space();
        let vmar = user_space.vmar();
        match handle_page_fault_from_vmar(vmar, &page_fault_info, Some(ctx.posix_thread)) {
            Ok(()) => return,
            Err(PageFaultError::OutsideObject(address)) => {
                let signal = FaultSignal::new(SIGBUS, BUS_ADRERR, Some(address as u64));
                ctx.posix_thread.enqueue_signal(Box::new(signal));
                return;
            }
            Err(PageFaultError::Access(_)) => {
                // A fatal SIGKILL (e.g., from a cgroup OOM kill) is already
                // queued for this thread group; deliver it at user return
                // instead of replacing the death status with SIGSEGV.
                if ctx.posix_thread.has_pending_sigkill() {
                    return;
                }
            }
        }
    }

    // We cannot handle most exceptions. Send a fault signal to the current thread before returning
    // to user space.
    generate_fault_signal(exception, ctx, user_ctx);
}

/// Handles the page fault occurs in the VMAR.
fn handle_page_fault_from_vmar(
    vmar: &Vmar,
    page_fault_info: &PageFaultInfo,
    thread: Option<&PosixThread>,
) -> Result<(), PageFaultError> {
    let major = vmar.resolve_page_fault(page_fault_info).inspect_err(|e| {
        debug!(
            "page fault handler failed: info: {:#x?}, err: {:?}",
            page_fault_info, e
        );
    })?;
    if let Some(thread) = thread {
        thread.usage.record_fault(major);
    }
    Ok(())
}

/// A trait that converts CPU exceptions into fault signals.
///
/// This trait should be implemented by architecture-specific code for [`CpuException`].
pub(crate) trait ToFaultSignal {
    /// Converts a CPU exception into a fault signal.
    ///
    /// Returns `None` if the exception must be handled earlier and cannot be delivered as a signal.
    ///
    /// POSIX [requires] `SIGILL` and `SIGFPE` to report the address of the faulting instruction,
    /// and `SIGSEGV` and `SIGBUS` to report the address of the faulting memory reference. Linux
    /// behavior, however, is highly architecture-specific and does not always follow POSIX: for
    /// some exceptions, it reports neither the expected code nor the expected address. Linux may
    /// also attach an instruction address to `SIGTRAP`, but this behavior is not consistent across
    /// architectures.
    ///
    /// [requires]: https://pubs.opengroup.org/onlinepubs/009695399/basedefs/signal.h.html
    fn to_fault_signal(&self, user_ctx: &UserContext) -> Option<FaultSignal>;
}

/// Generates a fault signal for the current thread.
fn generate_fault_signal(exception: CpuException, ctx: &Context, user_ctx: &UserContext) {
    let Some(signal) = exception.to_fault_signal(user_ctx) else {
        panic!("`{:?}` cannot be handled via signals", exception);
    };
    ctx.posix_thread.enqueue_signal(Box::new(signal));
}

pub(super) fn page_fault_handler(info: &CpuException) -> Result<(), ()> {
    let task = Task::current().unwrap();
    let page_fault_info = info.try_into().unwrap();

    if let Some(thread_local) = task.as_thread_local() {
        if thread_local.is_page_fault_disabled() {
            // Do nothing if the page fault handler is disabled. This will typically cause the
            // fallible memory operation to report EFAULT errors immediately.
            return Err(());
        }

        let user_space = CurrentUserSpace::new(thread_local);
        handle_page_fault_from_vmar(user_space.vmar(), &page_fault_info, task.as_posix_thread())
            .map_err(|_| ())
    } else {
        let vmar = task
            .as_kernel_thread()
            .and_then(|kernel_thread| kernel_thread.vmar())
            .ok_or(())?;
        handle_page_fault_from_vmar(vmar, &page_fault_info, None).map_err(|_| ())
    }
}

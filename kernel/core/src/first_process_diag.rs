// SPDX-License-Identifier: MPL-2.0

//! Bounded, opt-in diagnostics for the first userspace process.
//!
//! RISC-V implements full bring-up tracing in [`crate::arch::first_process_diag`];
//! other architectures compile down to zero-cost no-op stubs.

#[cfg(not(target_arch = "riscv64"))]
pub(crate) use self::noop::{
    FirstProcessDiagnostics, on_device_init_ready, on_process_components_ready, on_stdio_init_ready,
};
#[cfg(target_arch = "riscv64")]
pub(crate) use crate::arch::first_process_diag::{
    FirstProcessDiagnostics, on_device_init_ready, on_process_components_ready, on_stdio_init_ready,
};

#[cfg(not(target_arch = "riscv64"))]
mod noop {
    use ostd::arch::cpu::context::{CpuException, UserContext};

    pub(crate) struct FirstProcessDiagnostics;

    impl FirstProcessDiagnostics {
        #[inline(always)]
        pub(crate) fn new_if_active() -> Option<Self> {
            None
        }

        #[inline(always)]
        pub(crate) fn on_user_enter(&mut self, _user_ctx: &UserContext) {}

        #[inline(always)]
        pub(crate) fn on_user_exception(
            &mut self,
            _user_ctx: &UserContext,
            _exception: &CpuException,
        ) {
        }

        #[inline(always)]
        pub(crate) fn on_user_syscall_trap(&mut self, _user_ctx: &UserContext) {}

        #[inline(always)]
        pub(crate) fn on_kernel_event(&mut self, _user_ctx: &UserContext) {}

        #[inline(always)]
        pub(crate) fn on_syscall_enter(&mut self, _user_ctx: &UserContext) {}

        #[inline(always)]
        pub(crate) fn on_syscall_return(&mut self, _user_ctx: &UserContext) {}
    }

    #[inline(always)]
    pub(crate) fn on_process_components_ready() {}

    #[inline(always)]
    pub(crate) fn on_device_init_ready() {}

    #[inline(always)]
    pub(crate) fn on_stdio_init_ready() {}
}

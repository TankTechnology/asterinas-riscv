// SPDX-License-Identifier: MPL-2.0 OR MIT
//
// The original source code is from [trapframe-rs](https://github.com/rcore-os/trapframe-rs),
// which is released under the following license:
//
// SPDX-License-Identifier: MIT
//
// Copyright (c) 2020 - 2024 Runji Wang
//
// We make the following new changes:
// * Implement the `trap_handler` of Asterinas.
// * Remove riscv32 code.
// * Move XLENB, LOAD_SP, and STORE_SP into trap.S.
//
// These changes are released under the following license:
//
// SPDX-License-Identifier: MPL-2.0

use core::arch::{asm, global_asm};

use crate::{
    arch::cpu::{
        context::GeneralRegs,
        extension::{IsaExtensions, has_extensions},
    },
    irq::DisabledLocalIrqGuard,
    mm::fault::TrapFrameApi,
};

/// FPU status bits.
/// Reference: <https://riscv.github.io/riscv-isa-manual/snapshot/privileged/#sstatus>.
pub(in crate::arch) const SSTATUS_FS_MASK: usize = 0b11 << 13;
/// Selects the 64-bit base ISA for U-mode on RV64.
/// Reference: <https://riscv.github.io/riscv-isa-manual/snapshot/privileged/#base-isa-control-in-sstatus-register>.
const SSTATUS_UXL_64: usize = 0b10 << 32;
/// Supervisor User Memory access bit.
/// Reference: <https://riscv.github.io/riscv-isa-manual/snapshot/privileged/#sstatus>.
pub(in crate::arch) const SSTATUS_SUM: usize = 0b1 << 18;
/// Supervisor Previous Privilege bit, selecting S-mode on trap return.
const SSTATUS_SPP: usize = 1 << 8;

global_asm!(
    include_str!("trap.S"),
    SSTATUS_FS_MASK = const SSTATUS_FS_MASK,
    SSTATUS_SUM = const SSTATUS_SUM,
    SSTATUS_SPP = const SSTATUS_SPP
);

/// Initialize interrupt handling for the current HART.
///
/// This function will:
/// - Set `sscratch` to 0.
/// - Set `stvec` to internal exception vector.
///
/// # Safety
///
/// On the current CPU, this function must be called
/// - only once and
/// - before any trap can occur.
pub(super) unsafe fn init_on_cpu() {
    // SAFETY: We believe that these assembly instructions correctly set up
    // the trap handling for the current CPU without side effects.
    unsafe {
        // Set sscratch register to 0, indicating to exception vector that we
        // are presently executing in the kernel.
        asm!("csrw sscratch, zero");
        // Set the exception vector address.
        asm!("csrw stvec, {}", in(reg) trap_entry as *const () as usize);
    }
}

/// Trap frame of kernel interrupt
///
/// # Trap handler
///
/// You need to define a handler function like this:
///
/// ```no_run
/// // SAFETY: The name does not collide with other symbols.
/// #[unsafe(no_mangle)]
/// pub extern "C" fn trap_handler(tf: &mut TrapFrame) {
///     println!("TRAP! tf: {:#x?}", tf);
/// }
/// ```
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TrapFrame {
    /// General registers
    pub general: GeneralRegs,
    /// Supervisor Status
    pub sstatus: usize,
    /// Supervisor Exception Program Counter
    pub sepc: usize,
}

impl TrapFrameApi for TrapFrame {
    fn set_instruction_pointer(&mut self, ip: usize) {
        self.sepc = ip;
    }

    fn instruction_pointer(&self) -> usize {
        self.sepc
    }
}

/// Saved registers on a trap.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(in crate::arch) struct RawUserContext {
    /// General registers
    pub(in crate::arch) general: GeneralRegs,
    /// Supervisor Status
    pub(in crate::arch) sstatus: usize,
    /// Supervisor Exception Program Counter
    pub(in crate::arch) sepc: usize,
    /// Non-zero when the assembly fast-syscall path in `trap.S` is permitted
    /// (no ptrace, seccomp, pending signals, or syscall tracepoints).
    pub(in crate::arch) fast_enabled: usize,
    /// Cached fast-syscall return values for `a7` in `172..=178`
    /// (`getpid`, `getppid`, `getuid`, `geteuid`, `getgid`, `getegid`, `gettid`).
    pub(in crate::arch) fast_ids: [usize; 7],
    /// Pointer to the thread's `AtomicU32` umask word for `SYS_umask (166)` in `trap.S`.
    /// Kept alive by `UserContext::fast_umask`.
    pub(in crate::arch) fast_umask_ptr: usize,
}

impl Default for RawUserContext {
    fn default() -> Self {
        let fpu_status = if has_extensions(IsaExtensions::F)
            || has_extensions(IsaExtensions::D)
            || has_extensions(IsaExtensions::Q)
        {
            const SSTATUS_FS_INITIAL: usize = 0b01 << 13;
            SSTATUS_FS_INITIAL
        } else {
            0
        };

        Self {
            general: GeneralRegs::default(),
            sstatus: SSTATUS_UXL_64 | fpu_status,
            sepc: 0,
            fast_enabled: 0,
            fast_ids: [0; 7],
            fast_umask_ptr: 0,
        }
    }
}

impl RawUserContext {
    /// Goes to user space with the context, and comes back when a trap occurs.
    ///
    /// The IRQ guard ensures that local IRQs are disabled on entry.
    /// They remain disabled throughout the _kernel-side_ execution of this method.
    /// However, the _user-space_ execution part is still interruptible,
    /// even while the IRQ guard is alive.
    /// The underlying mechanism depends on the CPU architecture.
    /// On RISC-V, `sret` restores the saved user Supervisor Interrupt Enable (SIE) bit,
    /// which is always set.
    ///
    /// On return, the context will be reset to the status before the trap.
    /// Trap reason and error code will be placed at `scause` and `stval`.
    #[inline(always)]
    pub(in crate::arch) fn run(&mut self, _guard: &DisabledLocalIrqGuard) {
        static HAS_H_EXT: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(2);
        let h_ext = match HAS_H_EXT.load(core::sync::atomic::Ordering::Relaxed) {
            0 => false,
            1 => true,
            _ => {
                let present = has_extensions(IsaExtensions::H);
                HAS_H_EXT.store(u8::from(present), core::sync::atomic::Ordering::Relaxed);
                present
            }
        };
        if h_ext && clear_previous_virtualization_mode() {
            crate::warn!("Cleared stale hstatus.SPV before returning to user mode");
        }

        // Return to userspace with interrupts disabled. Otherwise, interrupts
        // after switching `sscratch` will mess up the CPU state.

        unsafe { run_user(self) };
    }
}

fn clear_previous_virtualization_mode() -> bool {
    if !has_extensions(IsaExtensions::H) {
        return false;
    }

    const HSTATUS_SPV: usize = 1 << 7;
    let previous: usize;
    // SAFETY: The H extension was detected on every application hart. Clearing
    // SPV only selects ordinary (non-virtualized) mode for the next `sret`.
    unsafe {
        asm!(
            "csrrc {previous}, hstatus, {mask}",
            previous = out(reg) previous,
            mask = in(reg) HSTATUS_SPV,
            options(nostack)
        )
    };
    previous & HSTATUS_SPV != 0
}

unsafe extern "C" {
    unsafe fn trap_entry();
    unsafe fn run_user(regs: &mut RawUserContext);
}

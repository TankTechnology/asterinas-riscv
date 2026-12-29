// SPDX-License-Identifier: MPL-2.0

//! Safe RISC-V H-extension vCPU execution engine.

use core::{
    arch::global_asm,
    sync::atomic::{AtomicI32, Ordering},
};

use super::{
    context::{VcpuArchState, VcpuSuppState},
    csr::{
        Hcounteren, Hedeleg, Henvcfg, HenvcfgFlags, Hgatp, Hideleg, Hstatus, HstatusFlags,
        Htimedelta, Hvip, Vsatp, Vscause, Vsepc, Vsie, Vsscratch, Vsstatus, Vstimecmp, Vstval,
        Vstvec,
    },
    exit::{self, GuestExitInfo},
    gstage::{GStageSpace, hfence_gvma_local, hfence_vvma_local},
    guest_mode::ArchGuestMode,
};
use crate::{
    Result,
    arch::cpu::{
        context::FpuContext,
        extension::{IsaExtensions, has_extensions},
    },
    cpu::{CpuId, CpuSet, PinCurrentCpu},
    irq::disable_local,
    smp::inter_processor_call,
    task::disable_preempt,
    util::id_set::Id,
};

global_asm!(include_str!("switch.S"));

const _: () = {
    assert!(core::mem::offset_of!(VcpuArchState, regs) == 0);
    assert!(core::mem::offset_of!(VcpuArchState, status) == 32 * 8);
    assert!(core::mem::offset_of!(super::context::VcpuStatus, hstatus) == 0);
    assert!(core::mem::offset_of!(super::context::VcpuStatus, scounteren) == 8);
    assert!(core::mem::offset_of!(super::context::VcpuStatus, sepc) == 24);
    assert!(core::mem::offset_of!(super::context::VcpuStatus, sstatus) == 32);
};

unsafe extern "C" {
    fn __riscv_vcpu_run(arch: *mut VcpuArchState);
}

/// Default `hedeleg`: delegate standard guest exceptions to VS-mode
/// (misaligned fetch, breakpoint, user ecall, instruction/load/store page faults).
pub const DEFAULT_HEDELEG: usize = (1 << 0)  // Instruction address misaligned
    | (1 << 3)  // Breakpoint
    | (1 << 8)  // Environment call from U-mode (VU-mode)
    | (1 << 12) // Instruction page fault
    | (1 << 13) // Load page fault
    | (1 << 15); // Store/AMO page fault

/// Default `hideleg`: delegate VS-level interrupts (VSSI=2, VSTI=6, VSEI=10).
pub const DEFAULT_HIDELEG: usize = (1 << 2) | (1 << 6) | (1 << 10);

/// Default `hstatus`: `SPV=1` (return to V=1), `SPVP=1` (VS-mode), `VSXL=2` (RV64).
pub const DEFAULT_HSTATUS: usize =
    HstatusFlags::SPV.bits() | HstatusFlags::SPVP.bits() | (2usize << 32);

/// Default `sstatus` for entering VS-mode: `SPP=1` (supervisor), `SPIE=1`, `FS=Initial`.
pub const DEFAULT_SSTATUS: usize = (1 << 8) | (1 << 5) | (1 << 13);

/// Returns whether the host hardware supports the RISC-V H-extension.
pub fn is_supported() -> bool {
    has_extensions(IsaExtensions::H)
}

/// Reads the host RISC-V `time` CSR (monotonic counter used for guest `htimedelta`).
pub fn read_time() -> u64 {
    riscv::register::time::read64()
}

/// Sends a lightweight IPI to `cpu_id` to immediately kick a guest vCPU out of VS/VU mode.
pub fn kick_cpu(cpu_id: usize) {
    let Ok(target) = CpuId::try_from(cpu_id) else {
        return;
    };
    let preempt_guard = disable_preempt();
    if preempt_guard.current_cpu() == target {
        return;
    }
    let mut set = CpuSet::new_empty();
    set.add(target);
    inter_processor_call(&set, || {});
}

/// A RISC-V H-extension virtual CPU state owned by the kernel VMM.
pub struct RiscvVcpu {
    guest_mode: ArchGuestMode,
    /// Core GPRs and HS-shared status registers (`sepc`, `sstatus`, `hstatus`, `scounteren`).
    pub arch: VcpuArchState,
    /// Guest-only VS CSRs and hypervisor delegation/config registers.
    pub supp: VcpuSuppState,
    /// Guest `htimedelta` offset added to host `time` CSR.
    pub htimedelta: u64,
    /// Guest `vstimecmp` (used when host supports `Sstc`).
    pub vstimecmp: u64,
    /// Guest floating-point context (`f0..f31` and `fcsr`), switched across guest runs.
    guest_fpu: FpuContext,
    /// Scratch buffer for saving/restoring the host task's FPU state across guest runs.
    host_fpu: FpuContext,
}

impl RiscvVcpu {
    /// Creates a new RISC-V vCPU initialized to VS-mode reset state.
    pub fn new() -> Result<Self> {
        let guest_mode = ArchGuestMode::new()?;
        let mut arch = VcpuArchState::default();
        arch.status.hstatus = DEFAULT_HSTATUS;
        arch.status.sstatus = DEFAULT_SSTATUS;
        arch.status.scounteren = 0xffff_ffff;

        let mut supp = VcpuSuppState::default();
        supp.cfg.hedeleg = DEFAULT_HEDELEG;
        supp.cfg.hideleg = DEFAULT_HIDELEG;
        supp.cfg.henvcfg = Self::default_henvcfg();
        supp.csrs.vsstatus = 1 << 13; // FS = Initial

        Ok(Self {
            guest_mode,
            arch,
            supp,
            htimedelta: 0,
            vstimecmp: u64::MAX,
            guest_fpu: FpuContext::new(),
            host_fpu: FpuContext::new(),
        })
    }

    /// Computes the default `henvcfg` value for extensions supported by the host.
    fn default_henvcfg() -> usize {
        let mut val = 0usize;
        if has_extensions(IsaExtensions::SSTC) {
            val |= HenvcfgFlags::STCE.bits();
        }
        if has_extensions(IsaExtensions::SVPBMT) {
            val |= HenvcfgFlags::PBMTE.bits();
        }
        if has_extensions(IsaExtensions::ZICBOM) {
            val |= HenvcfgFlags::CBIE.bits() | HenvcfgFlags::CBCFE.bits();
        }
        if has_extensions(IsaExtensions::ZICBOZ) {
            val |= HenvcfgFlags::CBZE.bits();
        }
        val
    }

    /// Returns whether the host CPU implements `henvcfg` (privileged v1.12+).
    #[inline]
    fn host_has_henvcfg() -> bool {
        has_extensions(IsaExtensions::SSTC)
            || has_extensions(IsaExtensions::SVPBMT)
            || has_extensions(IsaExtensions::ZICBOM)
            || has_extensions(IsaExtensions::ZICBOZ)
    }

    /// Reads guest floating-point register `f[idx]` (`idx < 32`).
    pub fn fp_reg(&self, idx: usize) -> u64 {
        if idx >= 32 {
            return 0;
        }
        let bytes = self.guest_fpu.as_bytes();
        if has_extensions(IsaExtensions::D) && bytes.len() >= 256 {
            let off = idx * 8;
            u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
        } else if has_extensions(IsaExtensions::F) && bytes.len() >= 128 {
            let off = idx * 4;
            u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as u64
        } else {
            0
        }
    }

    /// Writes guest floating-point register `f[idx]` (`idx < 32`).
    pub fn set_fp_reg(&mut self, idx: usize, val: u64) {
        if idx >= 32 {
            return;
        }
        let bytes = self.guest_fpu.as_bytes_mut();
        if has_extensions(IsaExtensions::D) && bytes.len() >= 256 {
            let off = idx * 8;
            bytes[off..off + 8].copy_from_slice(&val.to_le_bytes());
        } else if has_extensions(IsaExtensions::F) && bytes.len() >= 128 {
            let off = idx * 4;
            bytes[off..off + 4].copy_from_slice(&(val as u32).to_le_bytes());
        }
    }

    /// Reads guest `fcsr`.
    pub fn fcsr(&self) -> u32 {
        let bytes = self.guest_fpu.as_bytes();
        let off = if has_extensions(IsaExtensions::Q) {
            512
        } else if has_extensions(IsaExtensions::D) {
            256
        } else if has_extensions(IsaExtensions::F) {
            128
        } else {
            return 0;
        };
        if bytes.len() >= off + 4 {
            u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
        } else {
            0
        }
    }

    /// Writes guest `fcsr`.
    pub fn set_fcsr(&mut self, val: u32) {
        let bytes = self.guest_fpu.as_bytes_mut();
        let off = if has_extensions(IsaExtensions::Q) {
            512
        } else if has_extensions(IsaExtensions::D) {
            256
        } else if has_extensions(IsaExtensions::F) {
            128
        } else {
            return;
        };
        if bytes.len() >= off + 4 {
            bytes[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }
    }

    /// Executes one entry into VS/VU guest mode under `gstage` and returns the raw exit info.
    ///
    /// Local IRQs are disabled across the HS<->VS switch and re-enabled before returning,
    /// so any pending host interrupt is immediately serviced upon returning to HS-mode.
    /// While executing in guest mode, `running_cpu` is updated to the current host CPU ID
    /// (and reset to `-1` on exit) so peer vCPUs can kick this vCPU via [`kick_cpu`].
    pub fn run(&mut self, gstage: &GStageSpace, running_cpu: &AtomicI32) -> GuestExitInfo {
        let has_sstc = has_extensions(IsaExtensions::SSTC);
        let has_henvcfg = Self::host_has_henvcfg();
        let henvcfg_mask = Self::default_henvcfg();

        // Enforce `hstatus.SPV = 1` so `sret` always enters virtualized mode.
        self.arch.status.hstatus |= HstatusFlags::SPV.bits();
        // Keep `x0` hardwired to zero.
        self.arch.regs.zero = 0;

        let exit_info = {
            let irq_guard = disable_local();
            let cur_cpu = irq_guard.current_cpu().as_usize() as i32;
            running_cpu.store(cur_cpu, Ordering::Release);

            // Preserve host task's FPU registers and load guest vCPU's FPU state.
            self.host_fpu.save();
            self.guest_fpu.load();

            // SAFETY: Local IRQs are disabled, `self.guest_mode` proves H-extension exists,
            // and `gstage` keeps its Sv39x4 page table and mapped frames alive for this call.
            let info = unsafe {
                // Install G-stage translation and flush stale VMID=0 translations.
                Hgatp::write(gstage.hgatp_value(), &self.guest_mode);
                hfence_gvma_local();
                hfence_vvma_local();

                // Configure delegation, counter access, and timer delta.
                Hedeleg::write(self.supp.cfg.hedeleg, &self.guest_mode);
                Hideleg::write(self.supp.cfg.hideleg, &self.guest_mode);
                Hcounteren::write(0xffff_ffff, &self.guest_mode);
                Htimedelta::write(self.htimedelta as usize, &self.guest_mode);

                // Load VS-level CSRs.
                Hvip::write(self.supp.csrs.hvip, &self.guest_mode);
                Vsstatus::write(self.supp.csrs.vsstatus, &self.guest_mode);
                Vsie::write(self.supp.csrs.vsie, &self.guest_mode);
                Vstvec::write(self.supp.csrs.vstvec, &self.guest_mode);
                Vsscratch::write(self.supp.csrs.vsscratch, &self.guest_mode);
                Vsepc::write(self.supp.csrs.vsepc, &self.guest_mode);
                Vscause::write(self.supp.csrs.vscause, &self.guest_mode);
                Vstval::write(self.supp.csrs.vstval, &self.guest_mode);
                Vsatp::write(self.supp.csrs.vsatp, &self.guest_mode);

                if has_henvcfg {
                    Henvcfg::write(self.supp.cfg.henvcfg & henvcfg_mask, &self.guest_mode);
                }
                if has_sstc {
                    Vstimecmp::write(self.vstimecmp as usize, &self.guest_mode);
                }

                // World-switch HS -> VS/VU -> HS.
                __riscv_vcpu_run(&mut self.arch);

                // Capture trap exit cause immediately before restoring anything.
                let info = exit::exit_info(&self.guest_mode);

                // Save VS-level CSRs modified by guest execution.
                self.supp.csrs.hvip = Hvip::read(&self.guest_mode);
                self.supp.csrs.vsstatus = Vsstatus::read(&self.guest_mode);
                self.supp.csrs.vsie = Vsie::read(&self.guest_mode);
                self.supp.csrs.vstvec = Vstvec::read(&self.guest_mode);
                self.supp.csrs.vsscratch = Vsscratch::read(&self.guest_mode);
                self.supp.csrs.vsepc = Vsepc::read(&self.guest_mode);
                self.supp.csrs.vscause = Vscause::read(&self.guest_mode);
                self.supp.csrs.vstval = Vstval::read(&self.guest_mode);
                self.supp.csrs.vsatp = Vsatp::read(&self.guest_mode);

                if has_sstc {
                    self.vstimecmp = Vstimecmp::read(&self.guest_mode) as u64;
                }

                // Tear down guest G-stage and hypervisor CSRs before re-enabling IRQs.
                if has_henvcfg {
                    Henvcfg::write(0, &self.guest_mode);
                }
                Hstatus::write(0, &self.guest_mode);
                Hvip::write(0, &self.guest_mode);
                Hedeleg::write(0, &self.guest_mode);
                Hideleg::write(0, &self.guest_mode);
                Hcounteren::write(0, &self.guest_mode);
                Hgatp::write(0, &self.guest_mode);
                hfence_gvma_local();

                info
            };

            // Save guest vCPU's FPU state and restore host task's FPU registers.
            self.guest_fpu.save();
            self.host_fpu.load();

            running_cpu.store(-1, Ordering::Release);
            drop(irq_guard);
            info
        };

        self.arch.regs.zero = 0;
        exit_info
    }
}

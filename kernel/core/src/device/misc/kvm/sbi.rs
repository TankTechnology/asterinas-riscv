// SPDX-License-Identifier: MPL-2.0

//! In-kernel RISC-V SBI (v0.1 + v2.0) emulation for `/dev/kvm`.

use ostd::arch::{
    cpu::extension::cpu_machine_info,
    vm::{RiscvVcpu, read_time},
};

use super::uapi::{
    KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN, KvmRunRiscvSbi, KvmRunSystemEvent,
};

// SBI extension IDs.
const SBI_EXT_0_1_SET_TIMER: u64 = 0x00;
const SBI_EXT_0_1_CONSOLE_PUTCHAR: u64 = 0x01;
const SBI_EXT_0_1_CONSOLE_GETCHAR: u64 = 0x02;
const SBI_EXT_0_1_SEND_IPI: u64 = 0x04;
const SBI_EXT_0_1_REMOTE_FENCE_I: u64 = 0x05;
const SBI_EXT_0_1_REMOTE_SFENCE_VMA: u64 = 0x06;
const SBI_EXT_0_1_REMOTE_SFENCE_VMA_ASID: u64 = 0x07;
const SBI_EXT_0_1_SHUTDOWN: u64 = 0x08;

const SBI_EXT_BASE: u64 = 0x10;
const SBI_EXT_TIME: u64 = 0x5449_4d45; // "TIME"
const SBI_EXT_IPI: u64 = 0x0073_5049; // "sPI"
const SBI_EXT_RFENCE: u64 = 0x5246_4e43; // "RFNC"
const SBI_EXT_HSM: u64 = 0x0048_534d; // "HSM"
const SBI_EXT_SRST: u64 = 0x5352_5354; // "SRST"

// SBI error codes.
const SBI_SUCCESS: isize = 0;
const SBI_ERR_NOT_SUPPORTED: isize = -2;
const SBI_ERR_INVALID_PARAM: isize = -3;

// `hvip` bit masks.
pub(super) const HVIP_VSSIP: usize = 1 << 2;
pub(super) const HVIP_VSTIP: usize = 1 << 6;
pub(super) const HVIP_VSEIP: usize = 1 << 10;

/// Result of handling a guest VS-mode `ecall`.
pub(super) enum SbiOutcome {
    /// Handled in-kernel; resume guest execution.
    Resume,
    /// Exit to userspace with `KVM_EXIT_SYSTEM_EVENT`.
    SystemEvent(KvmRunSystemEvent),
    /// Forward to userspace with `KVM_EXIT_RISCV_SBI`.
    ForwardUserspace(KvmRunRiscvSbi),
}

/// Handles a VS-mode `ecall` (`scause == 10`).
///
/// Advances `sepc += 4` before returning (except if userspace forwarding completes `a0`/`a1`
/// on the next `KVM_RUN`).
pub(super) fn handle_ecall(
    vcpu: &mut RiscvVcpu,
    timer_deadline: &mut Option<u64>,
    inject_ipi: &mut dyn FnMut(u64, u64),
    hsm_start: &mut dyn FnMut(u64, u64, u64) -> isize,
    hsm_status: &mut dyn FnMut(u64) -> isize,
) -> SbiOutcome {
    let eid = vcpu.arch.regs.a7 as u64;
    let fid = vcpu.arch.regs.a6 as u64;
    let a0 = vcpu.arch.regs.a0 as u64;
    let a1 = vcpu.arch.regs.a1 as u64;
    let a2 = vcpu.arch.regs.a2 as u64;
    let a3 = vcpu.arch.regs.a3 as u64;
    let a4 = vcpu.arch.regs.a4 as u64;
    let a5 = vcpu.arch.regs.a5 as u64;

    // Advance past the 4-byte `ecall` instruction.
    vcpu.arch.status.sepc = vcpu.arch.status.sepc.wrapping_add(4);

    match eid {
        SBI_EXT_BASE => {
            let info = cpu_machine_info();
            let (err, val): (isize, u64) = match fid {
                0 => (SBI_SUCCESS, 0x0200_0000), // SBI v2.0
                1 => (SBI_SUCCESS, 0x4153_5452), // "ASTR"
                2 => (SBI_SUCCESS, 1),
                3 => {
                    // PROBE_EXTENSION
                    let avail = matches!(
                        a0,
                        SBI_EXT_BASE
                            | SBI_EXT_TIME
                            | SBI_EXT_IPI
                            | SBI_EXT_RFENCE
                            | SBI_EXT_HSM
                            | SBI_EXT_SRST
                            | SBI_EXT_0_1_SET_TIMER
                            | SBI_EXT_0_1_SHUTDOWN
                    );
                    (SBI_SUCCESS, u64::from(avail))
                }
                4 => (SBI_SUCCESS, info.mvendorid),
                5 => (SBI_SUCCESS, info.marchid),
                6 => (SBI_SUCCESS, info.mimpid),
                _ => (SBI_ERR_NOT_SUPPORTED, 0),
            };
            vcpu.arch.regs.a0 = err as usize;
            vcpu.arch.regs.a1 = val as usize;
            SbiOutcome::Resume
        }
        SBI_EXT_TIME | SBI_EXT_0_1_SET_TIMER => {
            // Set next guest timer deadline (in guest timebase ticks).
            vcpu.supp.csrs.hvip &= !HVIP_VSTIP;
            vcpu.vstimecmp = a0;
            let now = read_time().wrapping_add(vcpu.htimedelta);
            if a0 <= now {
                vcpu.supp.csrs.hvip |= HVIP_VSTIP;
                *timer_deadline = None;
            } else {
                *timer_deadline = Some(a0);
            }
            vcpu.arch.regs.a0 = SBI_SUCCESS as usize;
            if eid == SBI_EXT_TIME {
                vcpu.arch.regs.a1 = 0;
            }
            SbiOutcome::Resume
        }
        SBI_EXT_IPI => {
            if fid == 0 {
                inject_ipi(a0, a1);
                vcpu.arch.regs.a0 = SBI_SUCCESS as usize;
                vcpu.arch.regs.a1 = 0;
            } else {
                vcpu.arch.regs.a0 = SBI_ERR_NOT_SUPPORTED as usize;
                vcpu.arch.regs.a1 = 0;
            }
            SbiOutcome::Resume
        }
        SBI_EXT_0_1_SEND_IPI => {
            inject_ipi(a0, 0);
            vcpu.arch.regs.a0 = SBI_SUCCESS as usize;
            SbiOutcome::Resume
        }
        SBI_EXT_RFENCE
        | SBI_EXT_0_1_REMOTE_FENCE_I
        | SBI_EXT_0_1_REMOTE_SFENCE_VMA
        | SBI_EXT_0_1_REMOTE_SFENCE_VMA_ASID => {
            // `RiscvVcpu::run` executes `hfence.vvma` on entry, so remote TLB flush is safe.
            vcpu.arch.regs.a0 = SBI_SUCCESS as usize;
            if eid == SBI_EXT_RFENCE {
                vcpu.arch.regs.a1 = 0;
            }
            SbiOutcome::Resume
        }
        SBI_EXT_HSM => {
            match fid {
                0 => {
                    // HART_START(hartid, start_addr, opaque)
                    let rc = hsm_start(a0, a1, a2);
                    vcpu.arch.regs.a0 = rc as usize;
                    vcpu.arch.regs.a1 = 0;
                }
                1 => {
                    // HART_STOP
                    vcpu.arch.regs.a0 = SBI_SUCCESS as usize;
                    vcpu.arch.regs.a1 = 0;
                }
                2 => {
                    // HART_GET_STATUS(hartid)
                    let st = hsm_status(a0);
                    if st < 0 {
                        vcpu.arch.regs.a0 = st as usize;
                        vcpu.arch.regs.a1 = 0;
                    } else {
                        vcpu.arch.regs.a0 = SBI_SUCCESS as usize;
                        vcpu.arch.regs.a1 = st as usize;
                    }
                }
                _ => {
                    vcpu.arch.regs.a0 = SBI_ERR_NOT_SUPPORTED as usize;
                    vcpu.arch.regs.a1 = 0;
                }
            }
            SbiOutcome::Resume
        }
        SBI_EXT_SRST => {
            if fid != 0 {
                vcpu.arch.regs.a0 = SBI_ERR_NOT_SUPPORTED as usize;
                vcpu.arch.regs.a1 = 0;
                return SbiOutcome::Resume;
            }
            let ev_type = match a0 {
                0 => KVM_SYSTEM_EVENT_SHUTDOWN,
                1 | 2 => KVM_SYSTEM_EVENT_RESET,
                _ => {
                    vcpu.arch.regs.a0 = SBI_ERR_INVALID_PARAM as usize;
                    vcpu.arch.regs.a1 = 0;
                    return SbiOutcome::Resume;
                }
            };
            let mut ev = KvmRunSystemEvent {
                type_: ev_type,
                ndata: 1,
                data: [0; 16],
            };
            ev.data[0] = a1;
            vcpu.arch.regs.a0 = SBI_SUCCESS as usize;
            vcpu.arch.regs.a1 = 0;
            SbiOutcome::SystemEvent(ev)
        }
        SBI_EXT_0_1_SHUTDOWN => {
            let ev = KvmRunSystemEvent {
                type_: KVM_SYSTEM_EVENT_SHUTDOWN,
                ndata: 0,
                data: [0; 16],
            };
            SbiOutcome::SystemEvent(ev)
        }
        SBI_EXT_0_1_CONSOLE_PUTCHAR | SBI_EXT_0_1_CONSOLE_GETCHAR => {
            // Forward legacy console SBI calls to userspace VMM (QEMU handles v0.1 console).
            SbiOutcome::ForwardUserspace(KvmRunRiscvSbi {
                extension_id: eid,
                function_id: fid,
                args: [a0, a1, a2, a3, a4, a5],
                ret: [0, 0],
            })
        }
        _ => {
            // Return SBI_ERR_NOT_SUPPORTED in-kernel for unimplemented extensions (e.g. DBCN, PMU).
            vcpu.arch.regs.a0 = SBI_ERR_NOT_SUPPORTED as usize;
            vcpu.arch.regs.a1 = 0;
            SbiOutcome::Resume
        }
    }
}

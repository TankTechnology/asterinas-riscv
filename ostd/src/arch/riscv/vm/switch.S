# SPDX-License-Identifier: MPL-2.0

# RISC-V H-extension HS <-> VS/VU world switch.
#
# Layout of `VcpuArchState` (passed in `a0`):
#   offset   0..256 : regs (x0..x31, 32 * 8 bytes)
#   offset 256      : status.hstatus     (CSR 0x600)
#   offset 264      : status.scounteren  (CSR 0x106)
#   offset 272      : status.senvcfg     (unused here for priv v1.11/1.12 compat)
#   offset 280      : status.sepc        (CSR 0x141)
#   offset 288      : status.sstatus     (CSR 0x100)

.equ XLENB, 8

.text

.balign 4
.global __riscv_vcpu_run
__riscv_vcpu_run:
    # Allocate host save frame on host stack (24 * 8 = 192 bytes, 16-byte aligned).
    addi sp, sp, -24 * XLENB
    sd s0,   0 * XLENB(sp)
    sd s1,   1 * XLENB(sp)
    sd s2,   2 * XLENB(sp)
    sd s3,   3 * XLENB(sp)
    sd s4,   4 * XLENB(sp)
    sd s5,   5 * XLENB(sp)
    sd s6,   6 * XLENB(sp)
    sd s7,   7 * XLENB(sp)
    sd s8,   8 * XLENB(sp)
    sd s9,   9 * XLENB(sp)
    sd s10, 10 * XLENB(sp)
    sd s11, 11 * XLENB(sp)
    sd ra,  12 * XLENB(sp)
    sd gp,  13 * XLENB(sp)
    sd tp,  14 * XLENB(sp)
    sd a0,  15 * XLENB(sp)      # pointer to VcpuArchState

    # Save host CSRs.
    csrr t0, sstatus
    csrr t1, stvec
    csrr t2, scounteren
    csrr t3, sscratch
    sd t0, 16 * XLENB(sp)
    sd t1, 17 * XLENB(sp)
    sd t2, 18 * XLENB(sp)
    sd t3, 19 * XLENB(sp)

    # Point sscratch to host save frame and stvec to guest trap entry.
    csrw sscratch, sp
    lla t0, __riscv_guest_trap_entry
    csrw stvec, t0

    # Load guest control CSRs from VcpuArchState.status.
    ld t0, 32 * XLENB(a0)       # hstatus
    ld t1, 33 * XLENB(a0)       # scounteren
    ld t2, 35 * XLENB(a0)       # sepc
    ld t3, 36 * XLENB(a0)       # sstatus
    csrw 0x600, t0              # hstatus
    csrw scounteren, t1
    csrw sepc, t2
    csrw sstatus, t3

    # Restore all 31 guest GPRs (x1..x31), loading a0 (x10) last.
    ld x1,   1 * XLENB(a0)
    ld x2,   2 * XLENB(a0)
    ld x3,   3 * XLENB(a0)
    ld x4,   4 * XLENB(a0)
    ld x5,   5 * XLENB(a0)
    ld x6,   6 * XLENB(a0)
    ld x7,   7 * XLENB(a0)
    ld x8,   8 * XLENB(a0)
    ld x9,   9 * XLENB(a0)
    ld x11, 11 * XLENB(a0)
    ld x12, 12 * XLENB(a0)
    ld x13, 13 * XLENB(a0)
    ld x14, 14 * XLENB(a0)
    ld x15, 15 * XLENB(a0)
    ld x16, 16 * XLENB(a0)
    ld x17, 17 * XLENB(a0)
    ld x18, 18 * XLENB(a0)
    ld x19, 19 * XLENB(a0)
    ld x20, 20 * XLENB(a0)
    ld x21, 21 * XLENB(a0)
    ld x22, 22 * XLENB(a0)
    ld x23, 23 * XLENB(a0)
    ld x24, 24 * XLENB(a0)
    ld x25, 25 * XLENB(a0)
    ld x26, 26 * XLENB(a0)
    ld x27, 27 * XLENB(a0)
    ld x28, 28 * XLENB(a0)
    ld x29, 29 * XLENB(a0)
    ld x30, 30 * XLENB(a0)
    ld x31, 31 * XLENB(a0)
    ld x10, 10 * XLENB(a0)

    # Enter VS/VU guest mode!
    sret

.balign 4
__riscv_guest_trap_entry:
    # Swap guest sp with host save frame pointer in sscratch.
    csrrw sp, sscratch, sp

    # Spill guest t0 (x5) into spare slot 20 so we can use t0 as base ptr.
    sd t0, 20 * XLENB(sp)
    ld t0, 15 * XLENB(sp)       # t0 = &mut VcpuArchState

    # Save guest GPRs (except x0, x2, x5).
    sd x1,   1 * XLENB(t0)
    sd x3,   3 * XLENB(t0)
    sd x4,   4 * XLENB(t0)
    sd x6,   6 * XLENB(t0)
    sd x7,   7 * XLENB(t0)
    sd x8,   8 * XLENB(t0)
    sd x9,   9 * XLENB(t0)
    sd x10, 10 * XLENB(t0)
    sd x11, 11 * XLENB(t0)
    sd x12, 12 * XLENB(t0)
    sd x13, 13 * XLENB(t0)
    sd x14, 14 * XLENB(t0)
    sd x15, 15 * XLENB(t0)
    sd x16, 16 * XLENB(t0)
    sd x17, 17 * XLENB(t0)
    sd x18, 18 * XLENB(t0)
    sd x19, 19 * XLENB(t0)
    sd x20, 20 * XLENB(t0)
    sd x21, 21 * XLENB(t0)
    sd x22, 22 * XLENB(t0)
    sd x23, 23 * XLENB(t0)
    sd x24, 24 * XLENB(t0)
    sd x25, 25 * XLENB(t0)
    sd x26, 26 * XLENB(t0)
    sd x27, 27 * XLENB(t0)
    sd x28, 28 * XLENB(t0)
    sd x29, 29 * XLENB(t0)
    sd x30, 30 * XLENB(t0)
    sd x31, 31 * XLENB(t0)

    # Save guest sp (in sscratch) and guest t0 (in slot 20).
    csrr t1, sscratch
    ld t2, 20 * XLENB(sp)
    sd t1, 2 * XLENB(t0)
    sd t2, 5 * XLENB(t0)

    # Save guest status CSRs.
    csrr t1, 0x600              # hstatus
    csrr t2, scounteren
    csrr t3, sepc
    csrr t4, sstatus
    sd t1, 32 * XLENB(t0)
    sd t2, 33 * XLENB(t0)
    sd t3, 35 * XLENB(t0)
    sd t4, 36 * XLENB(t0)

    # Restore host CSRs.
    ld t0, 16 * XLENB(sp)       # host sstatus
    ld t1, 17 * XLENB(sp)       # host stvec
    ld t2, 18 * XLENB(sp)       # host scounteren
    ld t3, 19 * XLENB(sp)       # host sscratch
    csrw sstatus, t0
    csrw stvec, t1
    csrw scounteren, t2
    csrw sscratch, t3

    # Restore host callee-saved registers, gp, tp, ra.
    ld s0,   0 * XLENB(sp)
    ld s1,   1 * XLENB(sp)
    ld s2,   2 * XLENB(sp)
    ld s3,   3 * XLENB(sp)
    ld s4,   4 * XLENB(sp)
    ld s5,   5 * XLENB(sp)
    ld s6,   6 * XLENB(sp)
    ld s7,   7 * XLENB(sp)
    ld s8,   8 * XLENB(sp)
    ld s9,   9 * XLENB(sp)
    ld s10, 10 * XLENB(sp)
    ld s11, 11 * XLENB(sp)
    ld ra,  12 * XLENB(sp)
    ld gp,  13 * XLENB(sp)
    ld tp,  14 * XLENB(sp)
    addi sp, sp, 24 * XLENB
    ret

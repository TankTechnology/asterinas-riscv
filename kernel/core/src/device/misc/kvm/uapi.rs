// SPDX-License-Identifier: MPL-2.0

//! Linux RISC-V KVM UAPI definitions (`include/uapi/linux/kvm.h` and `asm/kvm.h`).

#![allow(dead_code)]

use crate::prelude::*;

pub(super) const KVM_MINOR: u32 = 232;
pub(super) const KVM_API_VERSION: i32 = 12;

// System ioctls (`/dev/kvm`).
pub(super) const KVM_GET_API_VERSION: u32 = 0xae00;
pub(super) const KVM_CREATE_VM: u32 = 0xae01;
pub(super) const KVM_CHECK_EXTENSION: u32 = 0xae03;
pub(super) const KVM_GET_VCPU_MMAP_SIZE: u32 = 0xae04;

// VM ioctls (`vm_fd`).
pub(super) const KVM_CREATE_VCPU: u32 = 0xae41;
pub(super) const KVM_GET_DIRTY_LOG: u32 = 0x4010_ae42;
pub(super) const KVM_SET_USER_MEMORY_REGION: u32 = 0x4020_ae46;
pub(super) const KVM_SET_USER_MEMORY_REGION2: u32 = 0x4038_ae49;
pub(super) const KVM_IRQFD: u32 = 0x4020_ae76;
pub(super) const KVM_IOEVENTFD: u32 = 0x4040_ae79;
pub(super) const KVM_CREATE_DEVICE: u32 = 0xc00c_aee0;

// vCPU ioctls (`vcpu_fd`).
pub(super) const KVM_RUN: u32 = 0xae80;
pub(super) const KVM_INTERRUPT: u32 = 0x4004_ae86;
pub(super) const KVM_SET_SIGNAL_MASK: u32 = 0x4004_ae8b;
pub(super) const KVM_GET_MP_STATE: u32 = 0x8004_ae98;
pub(super) const KVM_SET_MP_STATE: u32 = 0x4004_ae99;
pub(super) const KVM_GET_ONE_REG: u32 = 0x4010_aeab;
pub(super) const KVM_SET_ONE_REG: u32 = 0x4010_aeac;
pub(super) const KVM_GET_REG_LIST: u32 = 0xc008_aeb0;

// Capabilities (`KVM_CHECK_EXTENSION`).
pub(super) const KVM_CAP_IRQCHIP: usize = 0;
pub(super) const KVM_CAP_HLT: usize = 1;
pub(super) const KVM_CAP_USER_MEMORY: usize = 3;
pub(super) const KVM_CAP_NR_VCPUS: usize = 9;
pub(super) const KVM_CAP_NR_MEMSLOTS: usize = 10;
pub(super) const KVM_CAP_MP_STATE: usize = 14;
pub(super) const KVM_CAP_COALESCED_MMIO: usize = 15;
pub(super) const KVM_CAP_DESTROY_MEMORY_REGION_WORKS: usize = 21;
pub(super) const KVM_CAP_JOIN_MEMORY_REGIONS_WORKS: usize = 30;
pub(super) const KVM_CAP_IRQFD: usize = 32;
pub(super) const KVM_CAP_INTERNAL_ERROR_DATA: usize = 40;
pub(super) const KVM_CAP_MAX_VCPUS: usize = 66;
pub(super) const KVM_CAP_ONE_REG: usize = 70;
pub(super) const KVM_CAP_IOEVENTFD: usize = 36;
pub(super) const KVM_CAP_IOEVENTFD_NO_LENGTH: usize = 100;
pub(super) const KVM_CAP_IOEVENTFD_ANY_LENGTH: usize = 122;
pub(super) const KVM_CAP_MAX_VCPU_ID: usize = 128;
pub(super) const KVM_CAP_IMMEDIATE_EXIT: usize = 136;
pub(super) const KVM_CAP_READONLY_MEM: usize = 81;

// `KVM_SET_USER_MEMORY_REGION` flags.
pub(super) const KVM_MEM_LOG_DIRTY_PAGES: u32 = 1 << 0;
pub(super) const KVM_MEM_READONLY: u32 = 1 << 1;

// `KVM_INTERRUPT` magic values on RISC-V.
pub(super) const KVM_INTERRUPT_SET: u32 = 0xffff_ffff;
pub(super) const KVM_INTERRUPT_UNSET: u32 = 0xffff_fffe;

// `KVM_GET_MP_STATE` / `KVM_SET_MP_STATE` values.
pub(super) const KVM_MP_STATE_RUNNABLE: u32 = 0;
pub(super) const KVM_MP_STATE_STOPPED: u32 = 5;

// `kvm_run.exit_reason` values.
pub(super) const KVM_EXIT_UNKNOWN: u32 = 0;
pub(super) const KVM_EXIT_MMIO: u32 = 6;
pub(super) const KVM_EXIT_SHUTDOWN: u32 = 8;
pub(super) const KVM_EXIT_FAIL_ENTRY: u32 = 9;
pub(super) const KVM_EXIT_INTR: u32 = 10;
pub(super) const KVM_EXIT_SYSTEM_EVENT: u32 = 24;
pub(super) const KVM_EXIT_RISCV_SBI: u32 = 35;
pub(super) const KVM_EXIT_RISCV_CSR: u32 = 36;

// `kvm_run.system_event.type_` values.
pub(super) const KVM_SYSTEM_EVENT_SHUTDOWN: u32 = 1;
pub(super) const KVM_SYSTEM_EVENT_RESET: u32 = 2;
pub(super) const KVM_SYSTEM_EVENT_CRASH: u32 = 3;

// RISC-V `KVM_GET_ONE_REG` / `KVM_SET_ONE_REG` ID encoding.
pub(super) const KVM_REG_RISCV: u64 = 0x8000_0000_0000_0000;
pub(super) const KVM_REG_SIZE_U64: u64 = 0x0030_0000_0000_0000;
pub(super) const KVM_REG_SIZE_MASK: u64 = 0x00f0_0000_0000_0000;
pub(super) const KVM_REG_RISCV_TYPE_MASK: u64 = 0x0000_0000_ff00_0000;
pub(super) const KVM_REG_RISCV_SUBTYPE_MASK: u64 = 0x0000_0000_00ff_0000;

pub(super) const KVM_REG_RISCV_CONFIG: u64 = 0x0100_0000;
pub(super) const KVM_REG_RISCV_CORE: u64 = 0x0200_0000;
pub(super) const KVM_REG_RISCV_CSR: u64 = 0x0300_0000;
pub(super) const KVM_REG_RISCV_TIMER: u64 = 0x0400_0000;
pub(super) const KVM_REG_RISCV_FP_F: u64 = 0x0500_0000;
pub(super) const KVM_REG_RISCV_FP_D: u64 = 0x0600_0000;
pub(super) const KVM_REG_RISCV_ISA_EXT: u64 = 0x0700_0000;
pub(super) const KVM_REG_RISCV_SBI_EXT: u64 = 0x0800_0000;

// `KVM_REG_RISCV_CONFIG` indices.
pub(super) const KVM_REG_RISCV_CONFIG_ISA: u64 = 0;
pub(super) const KVM_REG_RISCV_CONFIG_ZICBOM_BLOCK_SIZE: u64 = 1;
pub(super) const KVM_REG_RISCV_CONFIG_MVENDORID: u64 = 2;
pub(super) const KVM_REG_RISCV_CONFIG_MARCHID: u64 = 3;
pub(super) const KVM_REG_RISCV_CONFIG_MIMPID: u64 = 4;
pub(super) const KVM_REG_RISCV_CONFIG_ZICBOZ_BLOCK_SIZE: u64 = 5;
pub(super) const KVM_REG_RISCV_CONFIG_SATP_MODE: u64 = 6;

// `KVM_REG_RISCV_CORE` indices (`struct kvm_riscv_core`: pc, ra..t6, mode).
pub(super) const KVM_REG_RISCV_CORE_PC: u64 = 0;
pub(super) const KVM_REG_RISCV_CORE_MODE: u64 = 32;

// `KVM_REG_RISCV_CSR` subtypes & indices.
pub(super) const KVM_REG_RISCV_CSR_GENERAL: u64 = 0x0000_0000;
pub(super) const KVM_REG_RISCV_CSR_SSTATUS: u64 = 0;
pub(super) const KVM_REG_RISCV_CSR_SIE: u64 = 1;
pub(super) const KVM_REG_RISCV_CSR_STVEC: u64 = 2;
pub(super) const KVM_REG_RISCV_CSR_SSCRATCH: u64 = 3;
pub(super) const KVM_REG_RISCV_CSR_SEPC: u64 = 4;
pub(super) const KVM_REG_RISCV_CSR_SCAUSE: u64 = 5;
pub(super) const KVM_REG_RISCV_CSR_STVAL: u64 = 6;
pub(super) const KVM_REG_RISCV_CSR_SIP: u64 = 7;
pub(super) const KVM_REG_RISCV_CSR_SATP: u64 = 8;
pub(super) const KVM_REG_RISCV_CSR_SCOUNTEREN: u64 = 9;
pub(super) const KVM_REG_RISCV_CSR_SENVCFG: u64 = 10;

// `KVM_REG_RISCV_TIMER` indices.
pub(super) const KVM_REG_RISCV_TIMER_FREQUENCY: u64 = 0;
pub(super) const KVM_REG_RISCV_TIMER_TIME: u64 = 1;
pub(super) const KVM_REG_RISCV_TIMER_COMPARE: u64 = 2;
pub(super) const KVM_REG_RISCV_TIMER_STATE: u64 = 3;

// `KVM_REG_RISCV_ISA_EXT` / `KVM_REG_RISCV_SBI_EXT` subtypes.
pub(super) const KVM_REG_RISCV_ISA_SINGLE: u64 = 0x0000_0000;
pub(super) const KVM_REG_RISCV_ISA_MULTI_EN: u64 = 0x0001_0000;
pub(super) const KVM_REG_RISCV_ISA_MULTI_DIS: u64 = 0x0002_0000;
pub(super) const KVM_REG_RISCV_SBI_SINGLE: u64 = 0x0000_0000;
pub(super) const KVM_REG_RISCV_SBI_MULTI_EN: u64 = 0x0001_0000;
pub(super) const KVM_REG_RISCV_SBI_MULTI_DIS: u64 = 0x0002_0000;

// `KVM_REG_RISCV_ISA_EXT` single extension IDs (`enum KVM_RISCV_ISA_EXT_ID` in Linux `asm/kvm.h`).
pub(super) const KVM_RISCV_ISA_EXT_A: u64 = 0;
pub(super) const KVM_RISCV_ISA_EXT_C: u64 = 1;
pub(super) const KVM_RISCV_ISA_EXT_D: u64 = 2;
pub(super) const KVM_RISCV_ISA_EXT_F: u64 = 3;
pub(super) const KVM_RISCV_ISA_EXT_H: u64 = 4;
pub(super) const KVM_RISCV_ISA_EXT_I: u64 = 5;
pub(super) const KVM_RISCV_ISA_EXT_M: u64 = 6;
pub(super) const KVM_RISCV_ISA_EXT_SVPBMT: u64 = 7;
pub(super) const KVM_RISCV_ISA_EXT_SSTC: u64 = 8;
pub(super) const KVM_RISCV_ISA_EXT_SVINVAL: u64 = 9;
pub(super) const KVM_RISCV_ISA_EXT_ZIHINTPAUSE: u64 = 10;
pub(super) const KVM_RISCV_ISA_EXT_ZICBOM: u64 = 11;
pub(super) const KVM_RISCV_ISA_EXT_ZICBOZ: u64 = 12;
pub(super) const KVM_RISCV_ISA_EXT_ZBB: u64 = 13;
pub(super) const KVM_RISCV_ISA_EXT_SSAIA: u64 = 14;
pub(super) const KVM_RISCV_ISA_EXT_V: u64 = 15;
pub(super) const KVM_RISCV_ISA_EXT_SVNAPOT: u64 = 16;
pub(super) const KVM_RISCV_ISA_EXT_ZBA: u64 = 17;
pub(super) const KVM_RISCV_ISA_EXT_ZBS: u64 = 18;
pub(super) const KVM_RISCV_ISA_EXT_ZICNTR: u64 = 19;
pub(super) const KVM_RISCV_ISA_EXT_ZICSR: u64 = 20;
pub(super) const KVM_RISCV_ISA_EXT_ZIFENCEI: u64 = 21;
pub(super) const KVM_RISCV_ISA_EXT_ZIHPM: u64 = 22;
pub(super) const KVM_RISCV_ISA_EXT_SMSTATEEN: u64 = 23;
pub(super) const KVM_RISCV_ISA_EXT_ZICOND: u64 = 24;
pub(super) const KVM_RISCV_ISA_EXT_ZBC: u64 = 25;
pub(super) const KVM_RISCV_ISA_EXT_ZBKB: u64 = 26;
pub(super) const KVM_RISCV_ISA_EXT_ZBKC: u64 = 27;
pub(super) const KVM_RISCV_ISA_EXT_ZBKX: u64 = 28;
pub(super) const KVM_RISCV_ISA_EXT_ZKND: u64 = 29;
pub(super) const KVM_RISCV_ISA_EXT_ZKNE: u64 = 30;
pub(super) const KVM_RISCV_ISA_EXT_ZKNH: u64 = 31;
pub(super) const KVM_RISCV_ISA_EXT_ZKR: u64 = 32;
pub(super) const KVM_RISCV_ISA_EXT_ZKSED: u64 = 33;
pub(super) const KVM_RISCV_ISA_EXT_ZKSH: u64 = 34;
pub(super) const KVM_RISCV_ISA_EXT_ZKT: u64 = 35;
pub(super) const KVM_RISCV_ISA_EXT_ZFH: u64 = 46;
pub(super) const KVM_RISCV_ISA_EXT_ZFHMIN: u64 = 47;
pub(super) const KVM_RISCV_ISA_EXT_ZIHINTNTL: u64 = 48;
pub(super) const KVM_RISCV_ISA_EXT_ZFA: u64 = 51;
pub(super) const KVM_RISCV_ISA_EXT_ZTSO: u64 = 52;
pub(super) const KVM_RISCV_ISA_EXT_ZACAS: u64 = 53;
pub(super) const KVM_RISCV_ISA_EXT_ZIMOP: u64 = 55;
pub(super) const KVM_RISCV_ISA_EXT_ZCA: u64 = 56;
pub(super) const KVM_RISCV_ISA_EXT_ZCB: u64 = 57;
pub(super) const KVM_RISCV_ISA_EXT_ZCD: u64 = 58;
pub(super) const KVM_RISCV_ISA_EXT_ZCF: u64 = 59;
pub(super) const KVM_RISCV_ISA_EXT_ZCMOP: u64 = 60;
pub(super) const KVM_RISCV_ISA_EXT_ZAWRS: u64 = 61;
pub(super) const KVM_RISCV_ISA_EXT_MAX: u64 = 62;

// `KVM_REG_RISCV_SBI_EXT` single extension IDs (`enum KVM_RISCV_SBI_EXT_ID`).
pub(super) const KVM_RISCV_SBI_EXT_V01: u64 = 0;
pub(super) const KVM_RISCV_SBI_EXT_TIME: u64 = 1;
pub(super) const KVM_RISCV_SBI_EXT_IPI: u64 = 2;
pub(super) const KVM_RISCV_SBI_EXT_RFENCE: u64 = 3;
pub(super) const KVM_RISCV_SBI_EXT_SRST: u64 = 4;
pub(super) const KVM_RISCV_SBI_EXT_HSM: u64 = 5;
pub(super) const KVM_RISCV_SBI_EXT_PMU: u64 = 6;
pub(super) const KVM_RISCV_SBI_EXT_DBCN: u64 = 7;

// `KVM_IRQFD` flags.
pub(super) const KVM_IRQFD_FLAG_DEASSIGN: u32 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct KvmIrqFd {
    pub fd: u32,
    pub gsi: u32,
    pub flags: u32,
    pub resamplefd: u32,
    pub pad: [u8; 16],
}

// `KVM_IOEVENTFD` flags.
pub(super) const KVM_IOEVENTFD_FLAG_DATAMATCH: u32 = 1 << 0;
pub(super) const KVM_IOEVENTFD_FLAG_PIO: u32 = 1 << 1;
pub(super) const KVM_IOEVENTFD_FLAG_DEASSIGN: u32 = 1 << 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(super) struct KvmIoEventFd {
    pub datamatch: u64,
    pub addr: u64,
    pub len: u32,
    pub fd: i32,
    pub flags: u32,
    pub pad: [u8; 36],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct KvmDirtyLog {
    pub slot: u32,
    pub padding1: u32,
    pub dirty_bitmap: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct KvmUserspaceMemoryRegion {
    pub slot: u32,
    pub flags: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub userspace_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct KvmOneReg {
    pub id: u64,
    pub addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct KvmInterrupt {
    pub irq: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct KvmMpState {
    pub mp_state: u32,
}

/// Header of Linux `struct kvm_run` (bytes `0..32`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct KvmRunHeader {
    pub request_interrupt_window: u8,
    pub immediate_exit: u8,
    pub padding1: [u8; 6],
    pub exit_reason: u32,
    pub ready_for_interrupt_injection: u8,
    pub if_flag: u8,
    pub flags: u16,
    pub cr8: u64,
    pub apic_base: u64,
}

/// `kvm_run.mmio` payload (starts at offset 32).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct KvmRunMmio {
    pub phys_addr: u64,
    pub data: [u8; 8],
    pub len: u32,
    pub is_write: u8,
    pub _pad: [u8; 3],
}

/// `kvm_run.riscv_sbi` payload (starts at offset 32).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct KvmRunRiscvSbi {
    pub extension_id: u64,
    pub function_id: u64,
    pub args: [u64; 6],
    pub ret: [u64; 2],
}

/// `kvm_run.system_event` payload (starts at offset 32).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct KvmRunSystemEvent {
    pub type_: u32,
    pub ndata: u32,
    pub data: [u64; 16],
}

pub(super) const KVM_RUN_UNION_OFFSET: usize = 32;

const _: () = {
    assert!(size_of::<KvmRunHeader>() == KVM_RUN_UNION_OFFSET);
    assert!(size_of::<KvmIoEventFd>() == 64);
};

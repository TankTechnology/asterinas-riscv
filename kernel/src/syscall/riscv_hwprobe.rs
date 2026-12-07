// SPDX-License-Identifier: MPL-2.0

use ostd::{
    arch::{
        cpu::extension::{IsaExtensions, cpu_machine_info, isa_extensions},
        tsc_freq,
    },
    cpu::{CpuId, CpuSet, num_cpus},
    mm::{MAX_USERSPACE_VADDR, VmIo},
};

use super::SyscallReturn;
use crate::prelude::*;

/// A key-value pair passed to `riscv_hwprobe(2)`.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.12/source/arch/riscv/include/uapi/asm/hwprobe.h>
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct RiscvHwprobe {
    key: i64,
    value: u64,
}

const RISCV_HWPROBE_KEY_MVENDORID: i64 = 0;
const RISCV_HWPROBE_KEY_MARCHID: i64 = 1;
const RISCV_HWPROBE_KEY_MIMPID: i64 = 2;
const RISCV_HWPROBE_KEY_BASE_BEHAVIOR: i64 = 3;
const RISCV_HWPROBE_BASE_BEHAVIOR_IMA: u64 = 1 << 0;
const RISCV_HWPROBE_KEY_IMA_EXT_0: i64 = 4;
const RISCV_HWPROBE_KEY_CPUPERF_0: i64 = 5;
const RISCV_HWPROBE_MISALIGNED_FAST: u64 = 3;
const RISCV_HWPROBE_MISALIGNED_MASK: u64 = 7;
const RISCV_HWPROBE_KEY_ZICBOZ_BLOCK_SIZE: i64 = 6;
const RISCV_HWPROBE_KEY_HIGHEST_VIRT_ADDRESS: i64 = 7;
const RISCV_HWPROBE_KEY_TIME_CSR_FREQ: i64 = 8;
const RISCV_HWPROBE_KEY_MISALIGNED_SCALAR_PERF: i64 = 9;
const RISCV_HWPROBE_MISALIGNED_SCALAR_FAST: u64 = 3;

const RISCV_HWPROBE_IMA_FD: u64 = 1 << 0;
const RISCV_HWPROBE_IMA_C: u64 = 1 << 1;
const RISCV_HWPROBE_IMA_V: u64 = 1 << 2;
const RISCV_HWPROBE_EXT_ZBA: u64 = 1 << 3;
const RISCV_HWPROBE_EXT_ZBB: u64 = 1 << 4;
const RISCV_HWPROBE_EXT_ZBS: u64 = 1 << 5;
const RISCV_HWPROBE_EXT_ZICBOZ: u64 = 1 << 6;
const RISCV_HWPROBE_EXT_ZBC: u64 = 1 << 7;
const RISCV_HWPROBE_EXT_ZBKB: u64 = 1 << 8;
const RISCV_HWPROBE_EXT_ZBKC: u64 = 1 << 9;
const RISCV_HWPROBE_EXT_ZBKX: u64 = 1 << 10;
const RISCV_HWPROBE_EXT_ZKND: u64 = 1 << 11;
const RISCV_HWPROBE_EXT_ZKNE: u64 = 1 << 12;
const RISCV_HWPROBE_EXT_ZKNH: u64 = 1 << 13;
const RISCV_HWPROBE_EXT_ZKSED: u64 = 1 << 14;
const RISCV_HWPROBE_EXT_ZKSH: u64 = 1 << 15;
const RISCV_HWPROBE_EXT_ZKT: u64 = 1 << 16;
const RISCV_HWPROBE_EXT_ZVBB: u64 = 1 << 17;
const RISCV_HWPROBE_EXT_ZVBC: u64 = 1 << 18;
const RISCV_HWPROBE_EXT_ZVKB: u64 = 1 << 19;
const RISCV_HWPROBE_EXT_ZVKG: u64 = 1 << 20;
const RISCV_HWPROBE_EXT_ZVKNED: u64 = 1 << 21;
const RISCV_HWPROBE_EXT_ZVKNHA: u64 = 1 << 22;
const RISCV_HWPROBE_EXT_ZVKNHB: u64 = 1 << 23;
const RISCV_HWPROBE_EXT_ZVKSED: u64 = 1 << 24;
const RISCV_HWPROBE_EXT_ZVKSH: u64 = 1 << 25;
const RISCV_HWPROBE_EXT_ZVKT: u64 = 1 << 26;
const RISCV_HWPROBE_EXT_ZFH: u64 = 1 << 27;
const RISCV_HWPROBE_EXT_ZFHMIN: u64 = 1 << 28;
const RISCV_HWPROBE_EXT_ZIHINTNTL: u64 = 1 << 29;
const RISCV_HWPROBE_EXT_ZVFH: u64 = 1 << 30;
const RISCV_HWPROBE_EXT_ZVFHMIN: u64 = 1 << 31;
const RISCV_HWPROBE_EXT_ZFA: u64 = 1 << 32;
const RISCV_HWPROBE_EXT_ZTSO: u64 = 1 << 33;
const RISCV_HWPROBE_EXT_ZACAS: u64 = 1 << 34;
const RISCV_HWPROBE_EXT_ZICOND: u64 = 1 << 35;
const RISCV_HWPROBE_EXT_ZIHINTPAUSE: u64 = 1 << 36;
const RISCV_HWPROBE_EXT_ZVE32X: u64 = 1 << 37;
const RISCV_HWPROBE_EXT_ZVE32F: u64 = 1 << 38;
const RISCV_HWPROBE_EXT_ZVE64X: u64 = 1 << 39;
const RISCV_HWPROBE_EXT_ZVE64F: u64 = 1 << 40;
const RISCV_HWPROBE_EXT_ZVE64D: u64 = 1 << 41;
const RISCV_HWPROBE_EXT_ZIMOP: u64 = 1 << 42;
const RISCV_HWPROBE_EXT_ZCA: u64 = 1 << 43;
const RISCV_HWPROBE_EXT_ZCB: u64 = 1 << 44;
const RISCV_HWPROBE_EXT_ZCD: u64 = 1 << 45;
const RISCV_HWPROBE_EXT_ZCF: u64 = 1 << 46;
const RISCV_HWPROBE_EXT_ZCMOP: u64 = 1 << 47;
const RISCV_HWPROBE_EXT_ZAWRS: u64 = 1 << 48;

const RISCV_HWPROBE_WHICH_CPUS: u64 = 1 << 0;

/// RISC-V hardware probing (syscall 258).
pub fn sys_riscv_hwprobe(
    pairs_addr: Vaddr,
    pair_count: usize,
    cpu_set_size: usize,
    cpu_set_addr: Vaddr,
    flags: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags & !RISCV_HWPROBE_WHICH_CPUS != 0 {
        return_errno_with_message!(Errno::EINVAL, "invalid riscv_hwprobe flags");
    }

    let which_cpus = flags & RISCV_HWPROBE_WHICH_CPUS != 0;
    if cpu_set_addr == 0 {
        if cpu_set_size != 0 || which_cpus {
            return_errno_with_message!(Errno::EINVAL, "invalid riscv_hwprobe cpuset arguments");
        }
    } else if cpu_set_size == 0 {
        return_errno_with_message!(Errno::EINVAL, "empty riscv_hwprobe cpuset size");
    }

    if pair_count > 0 && pairs_addr == 0 {
        return_errno_with_message!(Errno::EFAULT, "null riscv_hwprobe pairs pointer");
    }

    let user_space = ctx.user_space();
    let mut active_cpus = if cpu_set_addr != 0 {
        let user_cpus = read_user_cpuset(&user_space, cpu_set_addr, cpu_set_size)?;
        if user_cpus.is_empty() {
            if which_cpus {
                CpuSet::new_full()
            } else {
                return_errno_with_message!(Errno::EINVAL, "empty riscv_hwprobe cpuset");
            }
        } else {
            user_cpus
        }
    } else {
        CpuSet::new_full()
    };

    if which_cpus {
        for idx in 0..pair_count {
            let offset = idx
                .checked_mul(size_of::<RiscvHwprobe>())
                .and_then(|off| pairs_addr.checked_add(off))
                .ok_or_else(|| Error::with_message(Errno::EFAULT, "hwprobe pair address overflow"))?;
            let pair: RiscvHwprobe = user_space.read_val(offset)?;
            if !pair_matches_all_cpus(pair) {
                active_cpus = CpuSet::new_empty();
            }
        }
        write_user_cpuset(&user_space, cpu_set_addr, cpu_set_size, &active_cpus)?;
        return Ok(SyscallReturn::Return(0));
    }

    for idx in 0..pair_count {
        let offset = idx
            .checked_mul(size_of::<RiscvHwprobe>())
            .and_then(|off| pairs_addr.checked_add(off))
            .ok_or_else(|| Error::with_message(Errno::EFAULT, "hwprobe pair address overflow"))?;
        let mut pair: RiscvHwprobe = user_space.read_val(offset)?;
        match probe_key(pair.key) {
            Some(value) => pair.value = value,
            None => {
                pair.key = -1;
                pair.value = 0;
            }
        }
        user_space.write_val(offset, &pair)?;
    }

    Ok(SyscallReturn::Return(0))
}

fn probe_key(key: i64) -> Option<u64> {
    let ext = isa_extensions();
    let info = cpu_machine_info();

    match key {
        RISCV_HWPROBE_KEY_MVENDORID => Some(info.mvendorid),
        RISCV_HWPROBE_KEY_MARCHID => Some(info.marchid),
        RISCV_HWPROBE_KEY_MIMPID => Some(info.mimpid),
        RISCV_HWPROBE_KEY_BASE_BEHAVIOR => {
            let mut val = 0;
            if ext.contains(IsaExtensions::I | IsaExtensions::M | IsaExtensions::A) {
                val |= RISCV_HWPROBE_BASE_BEHAVIOR_IMA;
            }
            Some(val)
        }
        RISCV_HWPROBE_KEY_IMA_EXT_0 => Some(ima_ext_0_bits(ext)),
        RISCV_HWPROBE_KEY_CPUPERF_0 => Some(RISCV_HWPROBE_MISALIGNED_FAST),
        RISCV_HWPROBE_KEY_ZICBOZ_BLOCK_SIZE => {
            (info.zicboz_block_size != 0).then_some(info.zicboz_block_size as u64)
        }
        RISCV_HWPROBE_KEY_HIGHEST_VIRT_ADDRESS => Some((MAX_USERSPACE_VADDR - 1) as u64),
        RISCV_HWPROBE_KEY_TIME_CSR_FREQ => Some(tsc_freq()),
        RISCV_HWPROBE_KEY_MISALIGNED_SCALAR_PERF => Some(RISCV_HWPROBE_MISALIGNED_SCALAR_FAST),
        _ => None,
    }
}

fn pair_matches_all_cpus(pair: RiscvHwprobe) -> bool {
    let Some(supported) = probe_key(pair.key) else {
        return false;
    };

    match pair.key {
        RISCV_HWPROBE_KEY_BASE_BEHAVIOR | RISCV_HWPROBE_KEY_IMA_EXT_0 => {
            (pair.value & !supported) == 0
        }
        RISCV_HWPROBE_KEY_CPUPERF_0 => {
            (pair.value & !RISCV_HWPROBE_MISALIGNED_MASK) == 0
                && (pair.value & RISCV_HWPROBE_MISALIGNED_MASK)
                    == (supported & RISCV_HWPROBE_MISALIGNED_MASK)
        }
        _ => pair.value == supported,
    }
}

fn ima_ext_0_bits(ext: IsaExtensions) -> u64 {
    let mut val = 0u64;
    if ext.contains(IsaExtensions::F | IsaExtensions::D) {
        val |= RISCV_HWPROBE_IMA_FD;
    }
    if ext.contains(IsaExtensions::C) {
        val |= RISCV_HWPROBE_IMA_C | RISCV_HWPROBE_EXT_ZCA;
        if ext.contains(IsaExtensions::D) {
            val |= RISCV_HWPROBE_EXT_ZCD;
        }
    }
    if ext.contains(IsaExtensions::V) {
        val |= RISCV_HWPROBE_IMA_V
            | RISCV_HWPROBE_EXT_ZVE32X
            | RISCV_HWPROBE_EXT_ZVE32F
            | RISCV_HWPROBE_EXT_ZVE64X
            | RISCV_HWPROBE_EXT_ZVE64F
            | RISCV_HWPROBE_EXT_ZVE64D;
    }

    const EXT_MAP: &[(IsaExtensions, u64)] = &[
        (IsaExtensions::ZBA, RISCV_HWPROBE_EXT_ZBA),
        (IsaExtensions::ZBB, RISCV_HWPROBE_EXT_ZBB),
        (IsaExtensions::ZBS, RISCV_HWPROBE_EXT_ZBS),
        (IsaExtensions::ZICBOZ, RISCV_HWPROBE_EXT_ZICBOZ),
        (IsaExtensions::ZBC, RISCV_HWPROBE_EXT_ZBC),
        (IsaExtensions::ZBKB, RISCV_HWPROBE_EXT_ZBKB),
        (IsaExtensions::ZBKC, RISCV_HWPROBE_EXT_ZBKC),
        (IsaExtensions::ZBKX, RISCV_HWPROBE_EXT_ZBKX),
        (IsaExtensions::ZKND, RISCV_HWPROBE_EXT_ZKND),
        (IsaExtensions::ZKNE, RISCV_HWPROBE_EXT_ZKNE),
        (IsaExtensions::ZKNH, RISCV_HWPROBE_EXT_ZKNH),
        (IsaExtensions::ZKSED, RISCV_HWPROBE_EXT_ZKSED),
        (IsaExtensions::ZKSH, RISCV_HWPROBE_EXT_ZKSH),
        (IsaExtensions::ZKT, RISCV_HWPROBE_EXT_ZKT),
        (IsaExtensions::ZVBB, RISCV_HWPROBE_EXT_ZVBB),
        (IsaExtensions::ZVBC, RISCV_HWPROBE_EXT_ZVBC),
        (IsaExtensions::ZVKB, RISCV_HWPROBE_EXT_ZVKB),
        (IsaExtensions::ZVKG, RISCV_HWPROBE_EXT_ZVKG),
        (IsaExtensions::ZVKNED, RISCV_HWPROBE_EXT_ZVKNED),
        (IsaExtensions::ZVKNHA, RISCV_HWPROBE_EXT_ZVKNHA),
        (IsaExtensions::ZVKNHB, RISCV_HWPROBE_EXT_ZVKNHB),
        (IsaExtensions::ZVKSED, RISCV_HWPROBE_EXT_ZVKSED),
        (IsaExtensions::ZVKSH, RISCV_HWPROBE_EXT_ZVKSH),
        (IsaExtensions::ZVKT, RISCV_HWPROBE_EXT_ZVKT),
        (IsaExtensions::ZFH, RISCV_HWPROBE_EXT_ZFH),
        (IsaExtensions::ZFHMIN, RISCV_HWPROBE_EXT_ZFHMIN),
        (IsaExtensions::ZIHINTNTL, RISCV_HWPROBE_EXT_ZIHINTNTL),
        (IsaExtensions::ZVFH, RISCV_HWPROBE_EXT_ZVFH),
        (IsaExtensions::ZVFHMIN, RISCV_HWPROBE_EXT_ZVFHMIN),
        (IsaExtensions::ZFA, RISCV_HWPROBE_EXT_ZFA),
        (IsaExtensions::ZTSO, RISCV_HWPROBE_EXT_ZTSO),
        (IsaExtensions::ZACAS, RISCV_HWPROBE_EXT_ZACAS),
        (IsaExtensions::ZICOND, RISCV_HWPROBE_EXT_ZICOND),
        (IsaExtensions::ZIHINTPAUSE, RISCV_HWPROBE_EXT_ZIHINTPAUSE),
        (IsaExtensions::ZVE32X, RISCV_HWPROBE_EXT_ZVE32X),
        (IsaExtensions::ZVE32F, RISCV_HWPROBE_EXT_ZVE32F),
        (IsaExtensions::ZVE64X, RISCV_HWPROBE_EXT_ZVE64X),
        (IsaExtensions::ZVE64F, RISCV_HWPROBE_EXT_ZVE64F),
        (IsaExtensions::ZVE64D, RISCV_HWPROBE_EXT_ZVE64D),
        (IsaExtensions::ZIMOP, RISCV_HWPROBE_EXT_ZIMOP),
        (IsaExtensions::ZCA, RISCV_HWPROBE_EXT_ZCA),
        (IsaExtensions::ZCB, RISCV_HWPROBE_EXT_ZCB),
        (IsaExtensions::ZCD, RISCV_HWPROBE_EXT_ZCD),
        (IsaExtensions::ZCF, RISCV_HWPROBE_EXT_ZCF),
        (IsaExtensions::ZCMOP, RISCV_HWPROBE_EXT_ZCMOP),
        (IsaExtensions::ZAWRS, RISCV_HWPROBE_EXT_ZAWRS),
    ];

    for &(flag, bit) in EXT_MAP {
        if ext.contains(flag) {
            val |= bit;
        }
    }
    val
}

fn read_user_cpuset(
    user_space: &CurrentUserSpace<'_>,
    cpu_set_addr: Vaddr,
    cpu_set_size: usize,
) -> Result<CpuSet> {
    let online_bytes = num_cpus().div_ceil(8);
    let bytes_to_read = cpu_set_size.min(online_bytes);
    let mut cpus = CpuSet::new_empty();
    for byte_idx in 0..bytes_to_read {
        let addr = cpu_set_addr
            .checked_add(byte_idx)
            .ok_or_else(|| Error::with_message(Errno::EFAULT, "cpuset address overflow"))?;
        let byte: u8 = user_space.read_val(addr)?;
        for bit in 0..8 {
            if byte & (1 << bit) != 0
                && let Ok(cpu_id) = CpuId::try_from(byte_idx * 8 + bit)
            {
                cpus.add(cpu_id);
            }
        }
    }
    Ok(cpus)
}

fn write_user_cpuset(
    user_space: &CurrentUserSpace<'_>,
    cpu_set_addr: Vaddr,
    cpu_set_size: usize,
    cpus: &CpuSet,
) -> Result<()> {
    let online_bytes = num_cpus().div_ceil(8);
    let active_bytes = cpu_set_size.min(online_bytes);
    for byte_idx in 0..active_bytes {
        let mut byte = 0u8;
        for bit in 0..8 {
            if let Ok(cpu_id) = CpuId::try_from(byte_idx * 8 + bit)
                && cpus.contains(cpu_id)
            {
                byte |= 1 << bit;
            }
        }
        let addr = cpu_set_addr
            .checked_add(byte_idx)
            .ok_or_else(|| Error::with_message(Errno::EFAULT, "cpuset address overflow"))?;
        user_space.write_val(addr, &byte)?;
    }
    // Zero any trailing user buffer bytes beyond online CPUs, capped to avoid huge loops.
    let clear_end = cpu_set_size.min(1024);
    for byte_idx in active_bytes..clear_end {
        let addr = cpu_set_addr
            .checked_add(byte_idx)
            .ok_or_else(|| Error::with_message(Errno::EFAULT, "cpuset address overflow"))?;
        user_space.write_val(addr, &0u8)?;
    }
    Ok(())
}

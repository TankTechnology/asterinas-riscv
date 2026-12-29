// SPDX-License-Identifier: MPL-2.0

//! RISC-V guest MMIO instruction decoder and VS-stage address translator.

use ostd::arch::vm::{GStageSpace, VcpuRegs};

use crate::prelude::*;

/// Decoded guest MMIO access awaiting userspace emulation.
#[derive(Clone, Copy, Debug)]
pub(super) struct DecodedMmio {
    pub phys_addr: u64,
    pub len: u32,
    pub is_write: bool,
    pub signed: bool,
    pub rd: usize,
    pub data: [u8; 8],
    pub insn_len: usize,
}

/// Translates a guest virtual address (`gva`) through VS-stage `vsatp` into a GPA.
///
/// Supports Bare (`mode == 0`) and Sv39 (`mode == 8`).
pub(super) fn translate_gva_to_gpa(
    gstage: &GStageSpace,
    vsatp: usize,
    gva: usize,
) -> Result<usize> {
    let mode = (vsatp >> 60) & 0xf;
    match mode {
        0 => Ok(gva),
        8 => {
            // Sv39: 3 levels (VPN[2], VPN[1], VPN[0]).
            let mut table_gpa = (vsatp & 0xfff_ffff_ffff) << 12;
            for level in (0..3).rev() {
                let shift = 12 + level * 9;
                let vpn = (gva >> shift) & 0x1ff;
                let mut raw = [0u8; 8];
                gstage
                    .read_bytes(table_gpa + vpn * 8, &mut raw)
                    .map_err(|_| errno!(EFAULT, "failed to read guest VS page table"))?;
                let pte = usize::from_le_bytes(raw);
                if (pte & 1) == 0 {
                    return Err(errno!(EFAULT, "guest VS PTE invalid"));
                }
                let rwx = (pte >> 1) & 0x7;
                if rwx != 0 {
                    // Leaf PTE (4 KiB, 2 MiB, or 1 GiB superpage).
                    let ppn = (pte >> 10) & 0xfff_ffff_ffff;
                    let page_mask = (1usize << shift) - 1;
                    let base_gpa = (ppn << 12) & !page_mask;
                    return Ok(base_gpa | (gva & page_mask));
                }
                table_gpa = ((pte >> 10) & 0xfff_ffff_ffff) << 12;
            }
            Err(errno!(EFAULT, "guest VS page table walk exceeded depth"))
        }
        _ => Err(errno!(EOPNOTSUPP, "unsupported guest vsatp mode")),
    }
}

/// Fetches the faulting guest instruction at `sepc` (from `htinst` if transformed, else guest RAM).
fn fetch_fault_insn(
    gstage: &GStageSpace,
    vsatp: usize,
    sepc: usize,
    htinst: usize,
) -> Result<(u32, usize)> {
    // RISC-V H-extension: if `htinst != 0` and `(htinst & 0x1) != 0`, hardware provided
    // a transformed standard 32-bit instruction where bit 1 indicates original length
    // (0 = 16-bit compressed, 1 = 32-bit uncompressed).
    if htinst != 0 && (htinst & 0x1) != 0 {
        let orig_len = if (htinst & 0x2) != 0 { 4 } else { 2 };
        let insn = (htinst as u32) | 0x3;
        return Ok((insn, orig_len));
    }

    let pc_gpa = translate_gva_to_gpa(gstage, vsatp, sepc)?;
    let mut half = [0u8; 2];
    gstage
        .read_bytes(pc_gpa, &mut half)
        .map_err(|_| errno!(EFAULT, "failed to fetch guest instruction"))?;
    let low = u16::from_le_bytes(half);
    if (low & 0x3) != 0x3 {
        return Ok((low as u32, 2));
    }
    let pc_gpa_hi = translate_gva_to_gpa(gstage, vsatp, sepc + 2)?;
    let mut hi_half = [0u8; 2];
    gstage
        .read_bytes(pc_gpa_hi, &mut hi_half)
        .map_err(|_| errno!(EFAULT, "failed to fetch upper guest instruction half"))?;
    let hi = u16::from_le_bytes(hi_half);
    Ok((((hi as u32) << 16) | (low as u32), 4))
}

/// Decodes a guest load/store MMIO instruction at `sepc`.
pub(super) fn decode_mmio_insn(
    gstage: &GStageSpace,
    vsatp: usize,
    sepc: usize,
    htinst: usize,
    phys_addr: u64,
    is_store_fault: bool,
    regs: &VcpuRegs,
) -> Result<DecodedMmio> {
    let (insn, insn_len) = fetch_fault_insn(gstage, vsatp, sepc, htinst)?;

    if (insn & 0x3) == 0x3 {
        // Standard 32-bit RV64I load/store.
        let opcode = insn & 0x7f;
        let funct3 = (insn >> 12) & 0x7;
        match opcode {
            // LOAD (LB, LH, LW, LD, LBU, LHU, LWU)
            0x03 if !is_store_fault => {
                let rd = ((insn >> 7) & 0x1f) as usize;
                let (len, signed) = match funct3 {
                    0 => (1, true),  // LB
                    1 => (2, true),  // LH
                    2 => (4, true),  // LW
                    3 => (8, false), // LD
                    4 => (1, false), // LBU
                    5 => (2, false), // LHU
                    6 => (4, false), // LWU
                    _ => return Err(errno!(EINVAL, "unsupported load funct3")),
                };
                Ok(DecodedMmio {
                    phys_addr,
                    len,
                    is_write: false,
                    signed,
                    rd,
                    data: [0; 8],
                    insn_len,
                })
            }
            // STORE (SB, SH, SW, SD)
            0x23 if is_store_fault => {
                let rs2 = ((insn >> 20) & 0x1f) as usize;
                let len = match funct3 {
                    0 => 1, // SB
                    1 => 2, // SH
                    2 => 4, // SW
                    3 => 8, // SD
                    _ => return Err(errno!(EINVAL, "unsupported store funct3")),
                };
                let val = read_gpr(regs, rs2) as u64;
                Ok(DecodedMmio {
                    phys_addr,
                    len,
                    is_write: true,
                    signed: false,
                    rd: 0,
                    data: val.to_le_bytes(),
                    insn_len,
                })
            }
            _ => Err(errno!(EINVAL, "unsupported 32-bit MMIO instruction")),
        }
    } else {
        // Compressed 16-bit RV64C load/store.
        let op = insn & 0x3;
        let funct3 = (insn >> 13) & 0x7;
        match (op, funct3) {
            // C.LW (op=00, funct3=010), C.LD (op=00, funct3=011)
            (0x0, 0x2) if !is_store_fault => {
                let rd = 8 + (((insn >> 2) & 0x7) as usize);
                Ok(DecodedMmio {
                    phys_addr,
                    len: 4,
                    is_write: false,
                    signed: true,
                    rd,
                    data: [0; 8],
                    insn_len: 2,
                })
            }
            (0x0, 0x3) if !is_store_fault => {
                let rd = 8 + (((insn >> 2) & 0x7) as usize);
                Ok(DecodedMmio {
                    phys_addr,
                    len: 8,
                    is_write: false,
                    signed: false,
                    rd,
                    data: [0; 8],
                    insn_len: 2,
                })
            }
            // C.SW (op=00, funct3=110), C.SD (op=00, funct3=111)
            (0x0, 0x6) if is_store_fault => {
                let rs2 = 8 + (((insn >> 2) & 0x7) as usize);
                let val = read_gpr(regs, rs2) as u64;
                Ok(DecodedMmio {
                    phys_addr,
                    len: 4,
                    is_write: true,
                    signed: false,
                    rd: 0,
                    data: val.to_le_bytes(),
                    insn_len: 2,
                })
            }
            (0x0, 0x7) if is_store_fault => {
                let rs2 = 8 + (((insn >> 2) & 0x7) as usize);
                let val = read_gpr(regs, rs2) as u64;
                Ok(DecodedMmio {
                    phys_addr,
                    len: 8,
                    is_write: true,
                    signed: false,
                    rd: 0,
                    data: val.to_le_bytes(),
                    insn_len: 2,
                })
            }
            // C.LWSP (op=10, funct3=010), C.LDSP (op=10, funct3=011)
            (0x2, 0x2) if !is_store_fault => {
                let rd = ((insn >> 7) & 0x1f) as usize;
                Ok(DecodedMmio {
                    phys_addr,
                    len: 4,
                    is_write: false,
                    signed: true,
                    rd,
                    data: [0; 8],
                    insn_len: 2,
                })
            }
            (0x2, 0x3) if !is_store_fault => {
                let rd = ((insn >> 7) & 0x1f) as usize;
                Ok(DecodedMmio {
                    phys_addr,
                    len: 8,
                    is_write: false,
                    signed: false,
                    rd,
                    data: [0; 8],
                    insn_len: 2,
                })
            }
            // C.SWSP (op=10, funct3=110), C.SDSP (op=10, funct3=111)
            (0x2, 0x6) if is_store_fault => {
                let rs2 = ((insn >> 2) & 0x1f) as usize;
                let val = read_gpr(regs, rs2) as u64;
                Ok(DecodedMmio {
                    phys_addr,
                    len: 4,
                    is_write: true,
                    signed: false,
                    rd: 0,
                    data: val.to_le_bytes(),
                    insn_len: 2,
                })
            }
            (0x2, 0x7) if is_store_fault => {
                let rs2 = ((insn >> 2) & 0x1f) as usize;
                let val = read_gpr(regs, rs2) as u64;
                Ok(DecodedMmio {
                    phys_addr,
                    len: 8,
                    is_write: true,
                    signed: false,
                    rd: 0,
                    data: val.to_le_bytes(),
                    insn_len: 2,
                })
            }
            _ => Err(errno!(EINVAL, "unsupported compressed MMIO instruction")),
        }
    }
}

/// Applies the result of a completed userspace MMIO load into `regs[rd]`.
pub(super) fn complete_mmio_load(regs: &mut VcpuRegs, pending: DecodedMmio, data: [u8; 8]) {
    if pending.is_write || pending.rd == 0 {
        return;
    }
    let val: usize = match (pending.len, pending.signed) {
        (1, true) => (data[0] as i8) as isize as usize,
        (1, false) => data[0] as usize,
        (2, true) => (i16::from_le_bytes([data[0], data[1]])) as isize as usize,
        (2, false) => u16::from_le_bytes([data[0], data[1]]) as usize,
        (4, true) => (i32::from_le_bytes([data[0], data[1], data[2], data[3]])) as isize as usize,
        (4, false) => u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize,
        _ => u64::from_le_bytes(data) as usize,
    };
    write_gpr(regs, pending.rd, val);
}

pub(super) fn read_gpr(regs: &VcpuRegs, idx: usize) -> usize {
    match idx {
        0 => 0,
        1 => regs.ra,
        2 => regs.sp,
        3 => regs.gp,
        4 => regs.tp,
        5 => regs.t0,
        6 => regs.t1,
        7 => regs.t2,
        8 => regs.s0,
        9 => regs.s1,
        10 => regs.a0,
        11 => regs.a1,
        12 => regs.a2,
        13 => regs.a3,
        14 => regs.a4,
        15 => regs.a5,
        16 => regs.a6,
        17 => regs.a7,
        18 => regs.s2,
        19 => regs.s3,
        20 => regs.s4,
        21 => regs.s5,
        22 => regs.s6,
        23 => regs.s7,
        24 => regs.s8,
        25 => regs.s9,
        26 => regs.s10,
        27 => regs.s11,
        28 => regs.t3,
        29 => regs.t4,
        30 => regs.t5,
        31 => regs.t6,
        _ => 0,
    }
}

pub(super) fn write_gpr(regs: &mut VcpuRegs, idx: usize, val: usize) {
    match idx {
        0 => {}
        1 => regs.ra = val,
        2 => regs.sp = val,
        3 => regs.gp = val,
        4 => regs.tp = val,
        5 => regs.t0 = val,
        6 => regs.t1 = val,
        7 => regs.t2 = val,
        8 => regs.s0 = val,
        9 => regs.s1 = val,
        10 => regs.a0 = val,
        11 => regs.a1 = val,
        12 => regs.a2 = val,
        13 => regs.a3 = val,
        14 => regs.a4 = val,
        15 => regs.a5 = val,
        16 => regs.a6 = val,
        17 => regs.a7 = val,
        18 => regs.s2 = val,
        19 => regs.s3 = val,
        20 => regs.s4 = val,
        21 => regs.s5 = val,
        22 => regs.s6 = val,
        23 => regs.s7 = val,
        24 => regs.s8 = val,
        25 => regs.s9 = val,
        26 => regs.s10 = val,
        27 => regs.s11 = val,
        28 => regs.t3 = val,
        29 => regs.t4 = val,
        30 => regs.t5 = val,
        31 => regs.t6 = val,
        _ => {}
    }
}

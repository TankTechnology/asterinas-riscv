// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700X 10-core SiFive E31 NPU firmware loader & IPC hardware handles.
//!
//! Implements the exact `.nim` firmware boot contract from ESWIN's
//! `npu_e31.c` and `hetero_host.h`:
//! - Core 0: Emission core (`0x5a00_0000`, DTIM `0x5a01_0000`)
//! - Core 1: Program core (`0x5a10_0000`, DTIM `0x5a11_0000`)
//! - Cores 2..9: 8 Major cores (`0x5a20_0000..0x5a90_0000`)

use ostd::{
    io::IoMem,
    mm::{HasPaddr, VmIo, VmIoOnce, dma::DmaCoherent},
};
use spin::Once;

use crate::{fs::vfs::path::FsPath, prelude::*};

pub(super) const NUM_NPU_CORES: usize = 10;

// Die-0 32-bit DMA range directly addressable by E31 (SMMU bypass).
const DIE0_DRAM_START: usize = 0x8000_0000;
const DIE0_DRAM_END: usize = 0x1_0000_0000;

// CRG & NPU control physical bases
const CRG_NPU_RST_CTRL_PHYS: usize = 0x5182_8418;
const NPU_CTRL_BASE: usize = 0x51d8_0000;
const NPU_TOP_CSR_BASE: usize = 0x51d9_8000;
const NPU_CPU_BASE: usize = 0x5a00_0000;
const NPU_CPU_STRIDE: usize = 0x0010_0000;
const NPU_ITIM_OFF: usize = 0x0000_0000;
const NPU_DTIM_OFF: usize = 0x0001_0000;
const NPU_TIM_SIZE: usize = 0x0000_8000; // 32 KiB ITIM / DTIM per core

// E31 control registers relative to NPU_CTRL_BASE (0x51d8_0000)
const NPU_E31_GPR_REST: usize = 0x00;
const NPU_E31_BUS_REST: usize = 0x08;
const NPU_E31_CORE_REST: usize = 0x0c;
const NPU_E31_CORE_CLOCK_GATE: usize = 0x10;
const NPU_E31_CLOCK_GATE: usize = 0x14;
const NODE_CTRL_STRIDE: usize = 0x18;
const E31_STREAMID_CFG_OFF: usize = 0x108;
const SCIE_CMD_DEC_MODE_OFF: usize = 0x10c;

const fn jtag_id_code_off(core: usize) -> usize {
    0x18 + core * NODE_CTRL_STRIDE
}
const fn reset_vector_off(core: usize) -> usize {
    0x1c + core * NODE_CTRL_STRIDE
}
pub(super) const fn int_set_bits_off(core: usize) -> usize {
    0x20 + core * NODE_CTRL_STRIDE
}

// NPU_TOP_CSR_BASE (0x51d9_8000) StreamID registers
const NPU_DMA_MMU_RID_OFF: usize = 0x34;
const NPU_DMA_MMU_WID_OFF: usize = 0x38;
const E31_MMU_RID_OFF: usize = 0x3c;
const E31_MMU_WID_OFF: usize = 0x40;
const WIN2030_SID_NPU_DMA: u32 = 0x2d;

// E31 internal ITIM/DTIM link addresses in ELF32 sections
const E31_CORE_ITIM_BASE: u32 = 0x0180_0000;
const E31_CORE_ITIM_MAX: u32 = 0x0180_8000;
const E31_CORE_DTIM_BASE: u32 = 0x3000_0000;
const E31_CORE_DTIM_MAX: u32 = 0x3000_8000;

// `.nim` container constants (`hetero_host.h`)
const NIM_LEGAL_TOKEN: u32 = 0x6d69_6e2e; // ".nim"
const NIM_SIGNATURE: u32 = 0x2030;
const NODE_SIGNATURE: u32 = 0x0e31;
const IRQ_E31_INTER_CORE_COMM: u32 = 1 << 0;

// ELF32 constants
const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS32: u8 = 1;
const ET_EXEC: u16 = 2;
const SHT_NOBITS: u32 = 8;
const SHF_ALLOC: u32 = 2;

const NPU_RST_ALL_MASK: u32 = 0x7f; // AXI|CFG|CORE|E31CORE|E31BUS|E31DBG|LLC

const E31_FW_PATH: &str = "/lib/firmware/eic7700_die0_e31_fw";

pub(super) struct NpuE31Runtime {
    _boot_dma: DmaCoherent,
    pub(super) boot_dma_addr: u32,
    pub(super) active_mask: u32,
    pub(super) ctrl_io: IoMem,
    pub(super) emission_dtim: IoMem,
    pub(super) program_dtim: IoMem,
}

static E31_RUNTIME: Once<core::result::Result<NpuE31Runtime, &'static str>> = Once::new();

fn read_le_u16(buf: &[u8], off: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_le_u32(buf: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn load_firmware_file_from_vfs(path_str: &str) -> core::result::Result<Vec<u8>, &'static str> {
    let current_task = ostd::task::Task::current().ok_or("no_current_task")?;
    let thread_local = current_task.as_thread_local().ok_or("no_thread_local")?;
    let fs_path = FsPath::try_from(path_str).map_err(|_| "invalid_fw_path")?;
    let path = thread_local
        .borrow_fs()
        .resolver()
        .read()
        .lookup(&fs_path)
        .map_err(|_| "fw_not_found")?;
    let size = path.inode().size();
    if size < 64 || size > 1024 * 1024 {
        return Err("fw_bad_size");
    }
    let mut buf = vec![0u8; size];
    let mut off = 0usize;
    while off < size {
        let n = path
            .inode()
            .read_bytes_at(off, &mut buf[off..])
            .map_err(|_| "fw_read_failed")?;
        if n == 0 {
            break;
        }
        off += n;
    }
    if off < size {
        buf.truncate(off);
    }
    Ok(buf)
}

fn validate_elf32(elf: &[u8]) -> bool {
    elf.len() >= 52
        && elf[0..4] == ELF_MAGIC
        && elf[4] == ELFCLASS32
        && read_le_u16(elf, 16) == Some(ET_EXEC)
}

fn find_bootloader_section(nim: &[u8], num_desc: usize) -> Option<&[u8]> {
    for i in 0..num_desc {
        let base = 20 + i * 12;
        let elf_start = read_le_u32(nim, base)? as usize;
        let elf_len = read_le_u32(nim, base + 4)? as usize;
        let node_bitmap = read_le_u32(nim, base + 8)?;
        if node_bitmap != 0 {
            continue;
        }
        let elf = nim.get(elf_start..elf_start.checked_add(elf_len)?)?;
        if !validate_elf32(elf) {
            return None;
        }
        let shoff = read_le_u32(elf, 32)? as usize;
        let shentsize = read_le_u16(elf, 46)? as usize;
        let shnum = read_le_u16(elf, 48)? as usize;
        for s in 0..shnum {
            let sh = shoff.checked_add(s.checked_mul(shentsize)?)?;
            let sh_flags = read_le_u32(elf, sh + 8)?;
            let sh_addr = read_le_u32(elf, sh + 12)?;
            let sh_offset = read_le_u32(elf, sh + 16)? as usize;
            let sh_size = read_le_u32(elf, sh + 20)? as usize;
            if (sh_flags & SHF_ALLOC) != 0 && sh_addr != 0 && sh_size != 0 {
                return elf.get(sh_offset..sh_offset.checked_add(sh_size)?);
            }
        }
    }
    None
}

fn write_slice_to_iomem(
    io: &IoMem,
    dst_off: usize,
    data: &[u8],
) -> core::result::Result<(), &'static str> {
    let mut i = 0usize;
    while i + 4 <= data.len() {
        let w = u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
        io.write_once(dst_off + i, &w)
            .map_err(|_| "tim_write_u32_failed")?;
        i += 4;
    }
    while i < data.len() {
        io.write_once(dst_off + i, &data[i])
            .map_err(|_| "tim_write_u8_failed")?;
        i += 1;
    }
    Ok(())
}

fn load_elf_to_core_tim(
    elf: &[u8],
    itim: &IoMem,
    dtim: &IoMem,
) -> core::result::Result<(), &'static str> {
    if !validate_elf32(elf) {
        return Err("invalid_core_elf32");
    }
    let shoff = read_le_u32(elf, 32).ok_or("elf_shoff")? as usize;
    let shentsize = read_le_u16(elf, 46).ok_or("elf_shentsize")? as usize;
    let shnum = read_le_u16(elf, 48).ok_or("elf_shnum")? as usize;

    for s in 0..shnum {
        let sh = shoff + s * shentsize;
        let sh_type = read_le_u32(elf, sh + 4).ok_or("sh_type")?;
        let sh_flags = read_le_u32(elf, sh + 8).ok_or("sh_flags")?;
        let sh_addr = read_le_u32(elf, sh + 12).ok_or("sh_addr")?;
        let sh_offset = read_le_u32(elf, sh + 16).ok_or("sh_offset")? as usize;
        let sh_size = read_le_u32(elf, sh + 20).ok_or("sh_size")? as usize;
        if (sh_flags & SHF_ALLOC) == 0 || sh_addr == 0 || sh_size == 0 || sh_type == SHT_NOBITS {
            continue;
        }
        let sh_end = sh_addr.saturating_add(sh_size as u32);
        let src = elf
            .get(sh_offset..sh_offset + sh_size)
            .ok_or("sh_slice_oob")?;
        if sh_addr >= E31_CORE_ITIM_BASE && sh_end <= E31_CORE_ITIM_MAX {
            write_slice_to_iomem(itim, (sh_addr - E31_CORE_ITIM_BASE) as usize, src)?;
        } else if sh_addr >= E31_CORE_DTIM_BASE && sh_end <= E31_CORE_DTIM_MAX {
            write_slice_to_iomem(dtim, (sh_addr - E31_CORE_DTIM_BASE) as usize, src)?;
        }
    }
    Ok(())
}

fn activate_bootloader(ctrl: &IoMem, core: usize, boot_dma_addr: u32) {
    let bit = 1u32 << core;
    let v = ctrl.read_once::<u32>(NPU_E31_CORE_REST).unwrap_or(0);
    let _ = ctrl.write_once(NPU_E31_CORE_REST, &(v | bit));

    let v = ctrl.read_once::<u32>(NPU_E31_BUS_REST).unwrap_or(0);
    let _ = ctrl.write_once(NPU_E31_BUS_REST, &(v & !bit));

    let v = ctrl.read_once::<u32>(NPU_E31_GPR_REST).unwrap_or(0);
    let _ = ctrl.write_once(NPU_E31_GPR_REST, &(v & !bit));

    let _ = ctrl.write_once(reset_vector_off(core), &boot_dma_addr);
    let _ = ctrl.write_once(jtag_id_code_off(core), &((core as u32) + 1));

    let v = ctrl.read_once::<u32>(NPU_E31_CLOCK_GATE).unwrap_or(0);
    let _ = ctrl.write_once(NPU_E31_CLOCK_GATE, &(v | bit));

    let v = ctrl.read_once::<u32>(NPU_E31_CORE_CLOCK_GATE).unwrap_or(0);
    let _ = ctrl.write_once(NPU_E31_CORE_CLOCK_GATE, &(v | bit));

    let v = ctrl.read_once::<u32>(NPU_E31_CORE_REST).unwrap_or(0);
    let _ = ctrl.write_once(NPU_E31_CORE_REST, &(v & !bit));
}

fn boot_e31_cores_once() -> core::result::Result<NpuE31Runtime, &'static str> {
    aster_logger::println!("ASTERINAS_NPU_E31_STEP step=start");
    let nim = load_firmware_file_from_vfs(E31_FW_PATH)?;
    let token = read_le_u32(&nim, 0).ok_or("nim_short")?;
    let sig = read_le_u32(&nim, 12).ok_or("nim_short")?;
    let num_desc = read_le_u32(&nim, 16).ok_or("nim_short")? as usize;
    if token != NIM_LEGAL_TOKEN || sig != NIM_SIGNATURE || num_desc == 0 || num_desc > 16 {
        return Err("nim_header_invalid");
    }

    let boot_sec = find_bootloader_section(&nim, num_desc).ok_or("nim_bootloader_missing")?;
    if boot_sec.len() > 4096 {
        return Err("nim_bootloader_too_large");
    }

    // Stage 128-byte position-independent E31 bootloader in 32-bit Die-0 DMA RAM.
    let boot_dma = DmaCoherent::alloc_in(1, false, DIE0_DRAM_START..DIE0_DRAM_END)
        .map_err(|_| "e31_boot_dma_alloc_failed")?
        .into_uncached()
        .map_err(|_| "e31_boot_dma_uncached_failed")?;
    let paddr = boot_dma.paddr();
    if paddr < DIE0_DRAM_START || paddr + 4096 > DIE0_DRAM_END {
        return Err("e31_boot_dma_outside_32bit");
    }
    boot_dma
        .write_bytes(0, boot_sec)
        .map_err(|_| "e31_boot_dma_write_failed")?;
    let _ = ostd::mm::dma::sync_eic7700_dram_to_device(paddr..paddr + 4096);
    let boot_dma_addr = paddr as u32;
    aster_logger::println!(
        "ASTERINAS_NPU_E31_STEP step=fw_staged boot_dma={:#x} boot_len={}",
        boot_dma_addr,
        boot_sec.len(),
    );

    // Acquire NPU control aperture and reuse `top_io` / `crg_rst` from Phase 1 probe.
    let hw_io = super::hw_io().ok_or("npu_hw_io_unavailable")?;
    let ctrl_io = IoMem::acquire(NPU_CTRL_BASE..NPU_CTRL_BASE + 0x1000)
        .map_err(|_| "npu_ctrl_unavailable")?;
    let top_io = &hw_io.top_io;

    // Deassert SW_NPU_E31CORE_RSTN (bit 3 -> 0x7f) FIRST so E31 cluster & ctrl are out of reset
    // (matches `npu_main.c`: `npu_init_reset` runs before `npu_e31_load_fw`).
    let _ = hw_io.crg_rst.write_once(0, &NPU_RST_ALL_MASK);
    for _ in 0..10_000 {
        core::hint::spin_loop();
    }
    aster_logger::println!("ASTERINAS_NPU_E31_STEP step=rst_deasserted");

    // Configure E31 & NPU DMA StreamIDs (`npu_e31.c`).
    let sid_cfg = ctrl_io.read_once::<u32>(E31_STREAMID_CFG_OFF).unwrap_or(0);
    let _ = ctrl_io.write_once(E31_STREAMID_CFG_OFF, &(sid_cfg & !(1u32 << 3)));
    let _ = top_io.write_once(E31_MMU_RID_OFF, &WIN2030_SID_NPU_DMA);
    let _ = top_io.write_once(E31_MMU_WID_OFF, &WIN2030_SID_NPU_DMA);
    let _ = top_io.write_once(NPU_DMA_MMU_RID_OFF, &WIN2030_SID_NPU_DMA);
    let _ = top_io.write_once(NPU_DMA_MMU_WID_OFF, &WIN2030_SID_NPU_DMA);

    // Enable SCIe hardware pattern (`hetero_host.h::npu_clk_reset`).
    let _ = ctrl_io.write_once(SCIE_CMD_DEC_MODE_OFF, &1u32);
    aster_logger::println!(
        "ASTERINAS_NPU_E31_STEP step=ctrl_configured sid_cfg={:#x}",
        sid_cfg
    );

    // Release all 10 E31 cores into the 128-byte bootloader WFI loop.
    for core in 0..NUM_NPU_CORES {
        activate_bootloader(&ctrl_io, core, boot_dma_addr);
    }
    for _ in 0..10_000 {
        core::hint::spin_loop();
    }
    aster_logger::println!("ASTERINAS_NPU_E31_STEP step=bootloaders_activated");

    // Acquire ITIM & DTIM for all 10 cores, keeping core 0 (Emission) & core 1 (Program) DTIM.
    let mut itims = Vec::with_capacity(NUM_NPU_CORES);
    let mut dtims = Vec::with_capacity(NUM_NPU_CORES);
    for core in 0..NUM_NPU_CORES {
        let base = NPU_CPU_BASE + core * NPU_CPU_STRIDE;
        let itim = IoMem::acquire(base + NPU_ITIM_OFF..base + NPU_ITIM_OFF + NPU_TIM_SIZE)
            .map_err(|_| "e31_itim_unavailable")?;
        let dtim = IoMem::acquire(base + NPU_DTIM_OFF..base + NPU_DTIM_OFF + NPU_TIM_SIZE)
            .map_err(|_| "e31_dtim_unavailable")?;
        itims.push(itim);
        dtims.push(dtim);
    }

    // Load `.nim` ELF32 sections into each target E31 core's ITIM/DTIM.
    for i in 0..num_desc {
        let base = 20 + i * 12;
        let elf_start = read_le_u32(&nim, base).ok_or("desc_start")? as usize;
        let elf_len = read_le_u32(&nim, base + 4).ok_or("desc_len")? as usize;
        let mut bitmap = read_le_u32(&nim, base + 8).ok_or("desc_bmap")?;
        if bitmap == 0 {
            continue;
        }
        let elf = nim
            .get(elf_start..elf_start.saturating_add(elf_len))
            .ok_or("desc_elf_oob")?;
        while bitmap != 0 {
            let core = bitmap.trailing_zeros() as usize;
            bitmap &= !(1u32 << core);
            if core < NUM_NPU_CORES {
                load_elf_to_core_tim(elf, &itims[core], &dtims[core])?;
            }
        }
    }
    aster_logger::println!("ASTERINAS_NPU_E31_STEP step=elf_loaded");

    // Write `cpu_node.node_id` (DTIM + 4) and send `IRQ_E31_INTER_CORE_COMM` to wake each core.
    for core in 0..NUM_NPU_CORES {
        let _ = dtims[core].write_once(0, &0u32);
        let _ = dtims[core].write_once(4, &(core as u32));
        let _ = ctrl_io.write_once(int_set_bits_off(core), &IRQ_E31_INTER_CORE_COMM);
        if core == 0 {
            for _ in 0..50_000 {
                core::hint::spin_loop();
            }
        }
    }
    aster_logger::println!("ASTERINAS_NPU_E31_STEP step=cores_woken");

    // Poll `cpu_node.signature` (DTIM + 0) for `0xE31` across all 10 E31 cores.
    let mut active_mask: u32 = 0;
    let target_mask: u32 = (1u32 << NUM_NPU_CORES) - 1;
    for _ in 0..20_000 {
        for core in 0..NUM_NPU_CORES {
            if (active_mask & (1u32 << core)) == 0
                && dtims[core].read_once::<u32>(0).unwrap_or(0) == NODE_SIGNATURE
            {
                active_mask |= 1u32 << core;
            }
        }
        if active_mask == target_mask {
            break;
        }
        core::hint::spin_loop();
    }

    aster_logger::println!(
        "ASTERINAS_NPU_E31 status={} cores={}/{} mask={:#x} boot_dma={:#x} fw_len={}",
        if active_mask == target_mask {
            "active"
        } else {
            "partial"
        },
        active_mask.count_ones(),
        NUM_NPU_CORES,
        active_mask,
        boot_dma_addr,
        nim.len(),
    );

    if active_mask != target_mask {
        return Err("e31_activation_timeout");
    }

    // Extract Emission (core 0) & Program (core 1) DTIM handles for host IPC.
    let mut dtim_iter = dtims.into_iter();
    let emission_dtim = dtim_iter.next().ok_or("missing_emission_dtim")?;
    let program_dtim = dtim_iter.next().ok_or("missing_program_dtim")?;

    Ok(NpuE31Runtime {
        _boot_dma: boot_dma,
        boot_dma_addr,
        active_mask,
        ctrl_io,
        emission_dtim,
        program_dtim,
    })
}

pub(super) fn ensure_e31_booted() -> core::result::Result<&'static NpuE31Runtime, &'static str> {
    E31_RUNTIME
        .call_once(boot_e31_cores_once)
        .as_ref()
        .map_err(|e| *e)
}

pub(super) fn active_mask() -> u32 {
    E31_RUNTIME
        .get()
        .and_then(|r| r.as_ref().ok())
        .map(|rt| rt.active_mask)
        .unwrap_or(0)
}

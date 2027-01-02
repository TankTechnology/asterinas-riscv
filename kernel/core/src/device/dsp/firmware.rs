// SPDX-License-Identifier: MPL-2.0

//! Xtensa ELF32 base firmware (`eic7700_dsp_fw`) loader for ESWIN EIC7700X
//! Vision DSP cores (`dsp_firmware.c` + `dsp_platform.c`).

use ostd::{io::IoMem, mm::VmIoOnce};

use super::abi::{DSP_FIRMWARE_IOVA, DSP_FIRMWARE_IOVA_SIZE, rd_u16, rd_u32};
use crate::{device::npu::dmabuf::NpuDmaBuf, fs::vfs::path::FsPath, prelude::*};

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS32: u8 = 1;
const ET_EXEC: u16 = 2;
const EM_XTENSA: u16 = 94;
const PT_LOAD: u32 = 1;
const PF_RWX_MASK: u32 = 0x7;

// Per-core DSP local memory address translation (`eswin-win2030-die0-soc.dtsi` `ranges`):
//   0x2800_0000 (32 KiB IRAM)  -> 0x5b00_0000 + core * 0x8000
//   0x2810_0000 (128 KiB DRAM0) -> 0x5b10_0000 + core * 0x40000
//   0x2812_0000 (128 KiB DRAM1) -> 0x5b12_0000 + core * 0x40000
const DSP_LOCAL_IRAM_DEV: u32 = 0x2800_0000;
const DSP_LOCAL_IRAM_SIZE: u32 = 0x8000;
const DSP_LOCAL_DRAM0_DEV: u32 = 0x2810_0000;
const DSP_LOCAL_DRAM0_SIZE: u32 = 0x2_0000;
const DSP_LOCAL_DRAM1_DEV: u32 = 0x2812_0000;
const DSP_LOCAL_DRAM1_SIZE: u32 = 0x2_0000;

const DSP_IRAM_PHYS_BASE: usize = 0x5b00_0000;
const DSP_IRAM_PHYS_STRIDE: usize = 0x8000;
const DSP_DRAM_PHYS_BASE: usize = 0x5b10_0000;
const DSP_DRAM_PHYS_STRIDE: usize = 0x4_0000;
const DSP_DRAM1_PHYS_OFF: usize = 0x2_0000;

/// Per-core local SRAM MMIO apertures acquired once during core boot so
/// multi-segment firmware loading and DRAM1 telemetry never re-acquire ranges.
pub(crate) struct DspLocalSramIo {
    pub(crate) iram: IoMem,
    pub(crate) dram0: IoMem,
    pub(crate) dram1: IoMem,
}

impl DspLocalSramIo {
    pub(crate) fn acquire(core_id: usize) -> core::result::Result<Self, &'static str> {
        if core_id >= 4 {
            return Err("dsp_bad_core_id");
        }
        let iram_base = DSP_IRAM_PHYS_BASE + core_id * DSP_IRAM_PHYS_STRIDE;
        let dram0_base = DSP_DRAM_PHYS_BASE + core_id * DSP_DRAM_PHYS_STRIDE;
        let dram1_base = dram0_base + DSP_DRAM1_PHYS_OFF;
        let iram = IoMem::acquire(iram_base..iram_base + DSP_LOCAL_IRAM_SIZE as usize)
            .map_err(|_| "dsp_iram_iomem_unavailable")?;
        let dram0 = IoMem::acquire(dram0_base..dram0_base + DSP_LOCAL_DRAM0_SIZE as usize)
            .map_err(|_| "dsp_dram0_iomem_unavailable")?;
        let dram1 = IoMem::acquire(dram1_base..dram1_base + DSP_LOCAL_DRAM1_SIZE as usize)
            .map_err(|_| "dsp_dram1_iomem_unavailable")?;
        Ok(Self { iram, dram0, dram1 })
    }

    fn resolve_segment<'a>(&'a self, dev_addr: u32, memsz: u32) -> Option<(&'a IoMem, usize)> {
        if memsz == 0 {
            return None;
        }
        let end = dev_addr.checked_add(memsz)?;
        if dev_addr >= DSP_LOCAL_IRAM_DEV && end <= DSP_LOCAL_IRAM_DEV + DSP_LOCAL_IRAM_SIZE {
            return Some((&self.iram, (dev_addr - DSP_LOCAL_IRAM_DEV) as usize));
        }
        if dev_addr >= DSP_LOCAL_DRAM0_DEV && end <= DSP_LOCAL_DRAM0_DEV + DSP_LOCAL_DRAM0_SIZE {
            return Some((&self.dram0, (dev_addr - DSP_LOCAL_DRAM0_DEV) as usize));
        }
        if dev_addr >= DSP_LOCAL_DRAM1_DEV && end <= DSP_LOCAL_DRAM1_DEV + DSP_LOCAL_DRAM1_SIZE {
            return Some((&self.dram1, (dev_addr - DSP_LOCAL_DRAM1_DEV) as usize));
        }
        None
    }
}

/// Translates a DSP-local SRAM address (`0x2800_0000` / `0x2810_0000` / `0x2812_0000`)
/// to its Die-0 host physical address for `core_id` (`0..4`).
pub(crate) fn translate_dsp_local_sram(core_id: usize, dev_addr: u32, memsz: u32) -> Option<usize> {
    if core_id >= 4 || memsz == 0 {
        return None;
    }
    let end = dev_addr.checked_add(memsz)?;
    if dev_addr >= DSP_LOCAL_IRAM_DEV && end <= DSP_LOCAL_IRAM_DEV + DSP_LOCAL_IRAM_SIZE {
        let off = (dev_addr - DSP_LOCAL_IRAM_DEV) as usize;
        return Some(DSP_IRAM_PHYS_BASE + core_id * DSP_IRAM_PHYS_STRIDE + off);
    }
    if dev_addr >= DSP_LOCAL_DRAM0_DEV && end <= DSP_LOCAL_DRAM0_DEV + DSP_LOCAL_DRAM0_SIZE {
        let off = (dev_addr - DSP_LOCAL_DRAM0_DEV) as usize;
        return Some(DSP_DRAM_PHYS_BASE + core_id * DSP_DRAM_PHYS_STRIDE + off);
    }
    if dev_addr >= DSP_LOCAL_DRAM1_DEV && end <= DSP_LOCAL_DRAM1_DEV + DSP_LOCAL_DRAM1_SIZE {
        let off = (dev_addr - DSP_LOCAL_DRAM1_DEV) as usize;
        return Some(
            DSP_DRAM_PHYS_BASE + core_id * DSP_DRAM_PHYS_STRIDE + DSP_DRAM1_PHYS_OFF + off,
        );
    }
    None
}

/// Reads the DSP base firmware ELF from VFS.
pub(crate) fn read_firmware_from_vfs(
    path_str: &str,
) -> core::result::Result<Vec<u8>, &'static str> {
    let current_task = ostd::task::Task::current().ok_or("no_current_task")?;
    let thread_local = current_task.as_thread_local().ok_or("no_thread_local")?;
    let fs_path = FsPath::try_from(path_str).map_err(|_| "invalid_dsp_fw_path")?;
    let path = thread_local
        .borrow_fs()
        .resolver()
        .read()
        .lookup(&fs_path)
        .map_err(|_| "dsp_fw_not_found")?;
    let size = path.inode().size();
    if !(64..=DSP_FIRMWARE_IOVA_SIZE).contains(&size) {
        return Err("dsp_fw_bad_size");
    }
    let mut buf = vec![0u8; size];
    let mut off = 0usize;
    while off < size {
        let n = path
            .inode()
            .read_bytes_at(off, &mut buf[off..])
            .map_err(|_| "dsp_fw_read_failed")?;
        if n == 0 {
            break;
        }
        off += n;
    }
    buf.truncate(off);
    Ok(buf)
}

fn write_iomem_aligned32(
    io: &IoMem,
    base_off: usize,
    src: &[u8],
    memsz: usize,
) -> core::result::Result<(), &'static str> {
    let filesz_aligned = src.len().div_ceil(4) * 4;
    let memsz_aligned = memsz.div_ceil(4) * 4;
    let mut off = 0usize;
    while off < filesz_aligned {
        let b0 = src.get(off).copied().unwrap_or(0);
        let b1 = src.get(off + 1).copied().unwrap_or(0);
        let b2 = src.get(off + 2).copied().unwrap_or(0);
        let b3 = src.get(off + 3).copied().unwrap_or(0);
        let w = u32::from_le_bytes([b0, b1, b2, b3]);
        io.write_once(base_off + off, &w)
            .map_err(|_| "dsp_sram_write_failed")?;
        off += 4;
    }
    while off < memsz_aligned {
        io.write_once(base_off + off, &0u32)
            .map_err(|_| "dsp_sram_zero_failed")?;
        off += 4;
    }
    Ok(())
}

/// Validates and loads all `PT_LOAD` segments of `eic7700_dsp_fw` into either
/// the core's firmware DRAM buffer (`>= 0xfe00_0000`) or local IRAM/DRAM0/DRAM1.
pub(crate) fn load_dsp_firmware_elf(
    core_id: usize,
    elf: &[u8],
    fw_dram_buf: &NpuDmaBuf,
    sram: &DspLocalSramIo,
) -> core::result::Result<usize, &'static str> {
    if elf.len() < 52 || elf[0..4] != ELF_MAGIC || elf[4] != ELFCLASS32 {
        return Err("dsp_fw_bad_elf_magic");
    }
    if rd_u16(elf, 16) != ET_EXEC {
        return Err("dsp_fw_not_et_exec");
    }
    if rd_u16(elf, 18) != EM_XTENSA {
        return Err("dsp_fw_not_xtensa");
    }

    let phoff = rd_u32(elf, 28) as usize;
    let phentsize = rd_u16(elf, 42) as usize;
    let phnum = rd_u16(elf, 44) as usize;
    if phentsize < 32
        || phnum == 0
        || phoff
            .checked_add(phnum * phentsize)
            .is_none_or(|e| e > elf.len())
    {
        return Err("dsp_fw_bad_phdrs");
    }

    let mut loaded_segments = 0usize;
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        let p_type = rd_u32(elf, ph);
        let p_offset = rd_u32(elf, ph + 4) as usize;
        let p_paddr = rd_u32(elf, ph + 12);
        let p_filesz = rd_u32(elf, ph + 16) as usize;
        let p_memsz = rd_u32(elf, ph + 20) as usize;
        let p_flags = rd_u32(elf, ph + 24);

        if p_type != PT_LOAD || (p_flags & PF_RWX_MASK) == 0 || p_memsz == 0 {
            continue;
        }
        if p_offset.checked_add(p_filesz).is_none_or(|e| e > elf.len()) || p_filesz > p_memsz {
            return Err("dsp_fw_segment_oob");
        }
        let seg_src = &elf[p_offset..p_offset + p_filesz];

        if p_paddr >= DSP_FIRMWARE_IOVA {
            let dst_off = (p_paddr - DSP_FIRMWARE_IOVA) as usize;
            if dst_off
                .checked_add(p_memsz)
                .is_none_or(|e| e > fw_dram_buf.size())
            {
                return Err("dsp_fw_dram_seg_oob");
            }
            if !seg_src.is_empty() {
                fw_dram_buf
                    .write_bytes(dst_off, seg_src)
                    .map_err(|_| "dsp_fw_dram_write_failed")?;
            }
            let bss_len = p_memsz - p_filesz;
            if bss_len > 0 {
                let zeros = vec![0u8; bss_len.min(4096)];
                let mut zoff = dst_off + p_filesz;
                let mut rem = bss_len;
                while rem > 0 {
                    let chunk = rem.min(zeros.len());
                    fw_dram_buf
                        .write_bytes(zoff, &zeros[..chunk])
                        .map_err(|_| "dsp_fw_dram_zero_failed")?;
                    zoff += chunk;
                    rem -= chunk;
                }
            }
        } else {
            let _ = translate_dsp_local_sram(core_id, p_paddr, p_memsz as u32)
                .ok_or("dsp_fw_local_addr_unmapped")?;
            let (io, seg_off) = sram
                .resolve_segment(p_paddr, p_memsz as u32)
                .ok_or("dsp_fw_local_addr_unmapped")?;
            write_iomem_aligned32(io, seg_off, seg_src, p_memsz)?;
        }
        loaded_segments += 1;
    }

    fw_dram_buf.flush_cache();
    Ok(loaded_segments)
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::*;

    use super::*;

    #[ktest]
    fn dsp_local_sram_dts_translation() {
        // Core 0: IRAM 0x5b00_0000, DRAM0 0x5b10_0000, DRAM1 0x5b12_0000
        assert_eq!(
            translate_dsp_local_sram(0, 0x2800_0000, 0x1000),
            Some(0x5b00_0000)
        );
        assert_eq!(
            translate_dsp_local_sram(0, 0x2810_0400, 0x400),
            Some(0x5b10_0400)
        );
        assert_eq!(
            translate_dsp_local_sram(0, 0x2812_0000, 0x2_0000),
            Some(0x5b12_0000)
        );
        // Core 3: IRAM 0x5b01_8000, DRAM0 0x5b1c_0000, DRAM1 0x5b1e_0000
        assert_eq!(
            translate_dsp_local_sram(3, 0x2800_0000, 0x8000),
            Some(0x5b01_8000)
        );
        assert_eq!(
            translate_dsp_local_sram(3, 0x2810_0000, 0x2_0000),
            Some(0x5b1c_0000)
        );
        assert_eq!(
            translate_dsp_local_sram(3, 0x2812_0000, 0x2_0000),
            Some(0x5b1e_0000)
        );
        // Out-of-bounds rejected cleanly.
        assert_eq!(translate_dsp_local_sram(0, 0x2800_7000, 0x2000), None);
        assert_eq!(translate_dsp_local_sram(4, 0x2800_0000, 0x100), None);
    }
}

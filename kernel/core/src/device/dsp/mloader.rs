// SPDX-License-Identifier: MPL-2.0

//! Pure Safe Rust Cadence Xtensa Multi-Section Dynamic Loader (`mloader`) for
//! ESWIN EIC7700X Vision DSP operator packages (`es_<op_name>.pkg.lib`).
//!
//! Ports the exact ELF32 `ET_DYN` multi-section loader, `.dyninfo` memory
//! requirement parser, `CONST16` 24/64/128-bit instruction immediate patcher
//! (`core-const16w.inc`), and `.symtab` `prepare`/`eval` resolver from ESWIN's
//! `drivers/soc/eswin/ai_driver/dsp/mloader/`.

use super::abi::{DSP_2M_SIZE, DSP_IDDR_IOVA, OperatorFuncs, rd_i32, rd_u16, rd_u32};
use crate::{fs::vfs::path::FsPath, prelude::*};

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS32: u8 = 1;
const ET_DYN: u16 = 3;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;

const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;

const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const STT_FUNC: u8 = 2;

const DT_NULL: i32 = 0;
const DT_RELA: i32 = 7;
const DT_RELASZ: i32 = 8;

const R_XTENSA_NONE: u8 = 0;
const R_XTENSA_RELATIVE: u8 = 5;
const R_XTENSA_32_PCREL: u8 = 14;
const R_XTENSA_SLOT0_OP: u8 = 20;
const R_XTENSA_SLOT14_OP: u8 = 34;
const R_XTENSA_SLOT0_ALT: u8 = 35;
const R_XTENSA_SLOT14_ALT: u8 = 49;

const XTMLD_MAX_CODE_SECTIONS: usize = 4;
const XTMLD_MAX_DATA_SECTIONS: usize = 4;
const XTMLD_MAX_SECTIONS: usize = XTMLD_MAX_CODE_SECTIONS + XTMLD_MAX_DATA_SECTIONS + 1;
const XTMLD_DATA_MARKER: u32 = 0x7000_0003;
const XTMLD_DYNINFO_MAGIC: u32 = 0x7000_0002;
const XTMLD_DATARAM0_ADDR: u32 = 0x2810_0000;
const DSP_CACHE_LINE_SIZE: usize = 64;
const MIN_SEPARATION: u32 = 0x400;

const MEM_REQ_NORMAL: u32 = 1;
const MEM_REQ_REQUIRE_DRAM0: u32 = 4;
const MEM_REQ_REQUIRE_DRAM1: u32 = 5;

#[derive(Clone, Copy, Debug)]
struct Phdr32 {
    p_type: u32,
    p_offset: u32,
    p_vaddr: u32,
    p_paddr: u32,
    p_filesz: u32,
    p_memsz: u32,
    p_flags: u32,
    p_align: u32,
}

impl Phdr32 {
    fn parse(elf: &[u8], off: usize) -> Option<Self> {
        if off.checked_add(32)? > elf.len() {
            return None;
        }
        Some(Self {
            p_type: rd_u32(elf, off),
            p_offset: rd_u32(elf, off + 4),
            p_vaddr: rd_u32(elf, off + 8),
            p_paddr: rd_u32(elf, off + 12),
            p_filesz: rd_u32(elf, off + 16),
            p_memsz: rd_u32(elf, off + 20),
            p_flags: rd_u32(elf, off + 24),
            p_align: rd_u32(elf, off + 28),
        })
    }

    const fn is_code(&self) -> bool {
        (self.p_flags & (PF_R | PF_W | PF_X)) == (PF_R | PF_X)
    }

    const fn is_data(&self) -> bool {
        (self.p_flags & (PF_R | PF_W | PF_X)) == (PF_R | PF_W | PF_X)
    }

    const fn is_scratch(&self) -> bool {
        (self.p_flags & (PF_R | PF_W | PF_X)) == (PF_W | PF_X)
    }
}

#[derive(Clone, Copy, Debug)]
struct Shdr32 {
    sh_name: u32,
    sh_type: u32,
    sh_addr: u32,
    sh_offset: u32,
    sh_size: u32,
}

impl Shdr32 {
    fn parse(elf: &[u8], off: usize) -> Option<Self> {
        if off.checked_add(40)? > elf.len() {
            return None;
        }
        Some(Self {
            sh_name: rd_u32(elf, off),
            sh_type: rd_u32(elf, off + 4),
            sh_addr: rd_u32(elf, off + 12),
            sh_offset: rd_u32(elf, off + 16),
            sh_size: rd_u32(elf, off + 20),
        })
    }
}

/// Pre-relocation parsed package metadata.
pub(crate) struct ParsedOperatorLib {
    elf: Vec<u8>,
    sections: Vec<Phdr32>,
    code_sizes: [usize; XTMLD_MAX_CODE_SECTIONS],
    data_sizes: [usize; XTMLD_MAX_DATA_SECTIONS],
    data_mem_req: [u32; XTMLD_MAX_DATA_SECTIONS],
    scratch_index: Option<usize>,
    dyn_phdr: Phdr32,
    pub(crate) shared_seg_size: usize,
}

/// Relocated Xtensa operator ready to copy into the core's mapped DMA buffer.
pub(crate) struct RelocatedOperator {
    pub(crate) code_image: Vec<u8>,
    pub(crate) funcs: OperatorFuncs,
}

fn cstr_at(buf: &[u8], off: usize) -> Option<&str> {
    let tail = buf.get(off..)?;
    let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    core::str::from_utf8(&tail[..end]).ok()
}

fn align_addr(base: u32, align: u32, paddr: u32) -> u32 {
    let align = align.max(1);
    if !align.is_power_of_two() {
        return base;
    }
    let mask = align - 1;
    let offset = paddr & mask;
    let adj = align.wrapping_sub(offset).wrapping_sub(1);
    (base.wrapping_add(adj) & !mask).wrapping_add(offset)
}

/// Reads an operator package file (`<dir>/es_<name>.pkg.lib`) from VFS.
pub(crate) fn read_operator_file(
    op_dir: &str,
    op_name: &str,
) -> core::result::Result<Vec<u8>, &'static str> {
    let path_str = alloc::format!("{}/es_{}.pkg.lib", op_dir, op_name);
    let current_task = ostd::task::Task::current().ok_or("no_current_task")?;
    let thread_local = current_task.as_thread_local().ok_or("no_thread_local")?;
    let fs_path = FsPath::try_from(path_str.as_str()).map_err(|_| "invalid_op_path")?;
    let path = thread_local
        .borrow_fs()
        .resolver()
        .read()
        .lookup(&fs_path)
        .map_err(|_| "op_file_not_found")?;
    let size = path.inode().size();
    if !(64..=16 * 1024 * 1024).contains(&size) {
        return Err("op_file_bad_size");
    }
    let mut buf = vec![0u8; size];
    let mut off = 0usize;
    while off < size {
        let n = path
            .inode()
            .read_bytes_at(off, &mut buf[off..])
            .map_err(|_| "op_file_read_failed")?;
        if n == 0 {
            break;
        }
        off += n;
    }
    buf.truncate(off);
    Ok(buf)
}

/// Parses and validates an Xtensa `.pkg.lib` ELF32 `ET_DYN` image.
pub(crate) fn parse_operator_lib(
    elf: Vec<u8>,
) -> core::result::Result<ParsedOperatorLib, &'static str> {
    if elf.len() < 52 || elf[0..4] != ELF_MAGIC || elf[4] != ELFCLASS32 {
        return Err("mloader_bad_elf_magic");
    }
    if rd_u16(&elf, 16) != ET_DYN {
        return Err("mloader_not_et_dyn");
    }
    let phoff = rd_u32(&elf, 28) as usize;
    let phentsize = rd_u16(&elf, 42) as usize;
    let phnum = rd_u16(&elf, 44) as usize;
    if phnum < 3 || phentsize < 32 || phoff + phnum * phentsize > elf.len() {
        return Err("mloader_bad_phdrs");
    }

    let mut sections = Vec::with_capacity(XTMLD_MAX_SECTIONS);
    let mut num_code = 0usize;
    let mut num_data = 0usize;
    let mut scratch_index = None;
    let mut dyn_phdr = None;

    for i in 0..phnum {
        let ph = Phdr32::parse(&elf, phoff + i * phentsize).ok_or("mloader_phdr_oob")?;
        if ph.p_type == PT_LOAD && ph.p_memsz > 0 {
            if ph.is_code() {
                if num_code < XTMLD_MAX_CODE_SECTIONS {
                    sections.push(ph);
                    num_code += 1;
                }
            } else if ph.is_data() {
                if num_data < XTMLD_MAX_DATA_SECTIONS {
                    sections.push(ph);
                    num_data += 1;
                }
            } else if ph.is_scratch() && scratch_index.is_none() {
                scratch_index = Some(sections.len());
                sections.push(ph);
            }
        } else if ph.p_type == PT_DYNAMIC && (ph.p_flags & (PF_R | PF_W | PF_X)) == (PF_R | PF_W) {
            dyn_phdr = Some(ph);
        }
    }

    let dyn_phdr = dyn_phdr.ok_or("mloader_missing_pt_dynamic")?;
    if num_code == 0 || num_data == 0 {
        return Err("mloader_missing_code_or_data");
    }

    // Parse `.dyninfo` requirements following `DT_NULL` inside `PT_DYNAMIC`.
    let mut data_mem_req = [MEM_REQ_NORMAL; XTMLD_MAX_DATA_SECTIONS];
    let dyn_off = dyn_phdr.p_offset as usize;
    let dyn_sz = dyn_phdr.p_memsz as usize;
    if dyn_off.checked_add(dyn_sz).is_some_and(|e| e <= elf.len()) {
        let mut cur = dyn_off;
        while cur + 8 <= dyn_off + dyn_sz {
            let tag = rd_i32(&elf, cur);
            cur += 8;
            if tag == DT_NULL {
                break;
            }
        }
        // Scan u32 words starting at the `DT_NULL` entry (`dyn_entry` in `xt_mld_loader.c`).
        let scan_start = cur.saturating_sub(8);
        let words = (dyn_off + dyn_sz - scan_start) / 4;
        for w in 0..words {
            if rd_u32(&elf, scan_start + w * 4) == XTMLD_DYNINFO_MAGIC {
                for d in (w + 1)..words {
                    if rd_u32(&elf, scan_start + d * 4) == XTMLD_DATA_MARKER
                        && d + XTMLD_MAX_DATA_SECTIONS < words
                    {
                        for (slot, req) in data_mem_req.iter_mut().enumerate() {
                            *req = rd_u32(&elf, scan_start + (d + 1 + slot) * 4);
                        }
                        break;
                    }
                }
                break;
            }
        }
    }

    // Override requirements for `.dram0.data` / `.dram1.data` section headers (`xt_mld_loader.c`).
    let shoff = rd_u32(&elf, 32) as usize;
    let shentsize = rd_u16(&elf, 46) as usize;
    let shnum = rd_u16(&elf, 48) as usize;
    let shstrndx = rd_u16(&elf, 50) as usize;
    if shentsize >= 40
        && shnum > 0
        && shstrndx < shnum
        && shoff
            .checked_add(shnum * shentsize)
            .is_some_and(|e| e <= elf.len())
        && let Some(shstr) = Shdr32::parse(&elf, shoff + shstrndx * shentsize)
    {
        let strtab_off = shstr.sh_offset as usize;
        let strtab_end = strtab_off.saturating_add(shstr.sh_size as usize);
        if let Some(shstr_bytes) = elf.get(strtab_off..strtab_end) {
            let mut data_idx = 0usize;
            for ph in &sections {
                if ph.is_data() && data_idx < XTMLD_MAX_DATA_SECTIONS {
                    for j in 0..shnum {
                        if let Some(sh) = Shdr32::parse(&elf, shoff + j * shentsize)
                            && sh.sh_addr == ph.p_vaddr
                            && let Some(name) = cstr_at(shstr_bytes, sh.sh_name as usize)
                        {
                            if name == ".dram0.data" {
                                data_mem_req[data_idx] = MEM_REQ_REQUIRE_DRAM0;
                            } else if name == ".dram1.data" {
                                data_mem_req[data_idx] = MEM_REQ_REQUIRE_DRAM1;
                            }
                        }
                    }
                    data_idx += 1;
                }
            }
        }
    }

    // Compute per-section padded sizes identically to `xtmld_library_info`.
    let mut code_sizes = [0usize; XTMLD_MAX_CODE_SECTIONS];
    let mut data_sizes = [0usize; XTMLD_MAX_DATA_SECTIONS];
    let mut ci = 0usize;
    let mut di = 0usize;
    for ph in &sections {
        let align = (ph.p_align as usize).max(1);
        let memsz = ph.p_memsz as usize;
        if ph.is_code() {
            code_sizes[ci] = (align + memsz + align - 1) & !(align - 1);
            ci += 1;
        } else if ph.is_data() {
            let dalign = align.max(DSP_CACHE_LINE_SIZE);
            data_sizes[di] = (dalign + memsz + dalign - 1) & !(dalign - 1);
            di += 1;
        }
    }

    let total_code: usize = code_sizes[..num_code].iter().sum::<usize>() + DSP_CACHE_LINE_SIZE * 2;
    let shared_seg_size = total_code.div_ceil(DSP_2M_SIZE) * DSP_2M_SIZE;

    Ok(ParsedOperatorLib {
        elf,
        sections,
        code_sizes,
        data_sizes,
        data_mem_req,
        scratch_index,
        dyn_phdr,
        shared_seg_size,
    })
}

/// Section placement record for safe relocation.
#[derive(Clone, Copy, Debug)]
struct PlacedSection {
    buf_off: Option<usize>,
    dsp_iova: u32,
    src_offs: u32,
    size: u32,
    is_text: bool,
}

impl ParsedOperatorLib {
    /// Copies code sections into a flat buffer anchored at `iova_base`, applies all
    /// Xtensa `DT_RELA` relocations, and resolves `prepare` & `eval` function IOVAs.
    pub(crate) fn relocate_at(
        &self,
        iova_base: u32,
    ) -> core::result::Result<RelocatedOperator, &'static str> {
        let mut code_image = vec![0u8; self.shared_seg_size];
        let mut placed = Vec::with_capacity(self.sections.len());

        // Place code sections sequentially inside `code_image` (mapped at `iova_base`).
        let mut cur_code_off = 0usize;
        let mut code_idx = 0usize;
        let mut data_idx = 0usize;
        let mut cur_ddr_data = DSP_IDDR_IOVA;
        let mut cur_dram_data = XTMLD_DATARAM0_ADDR;

        for ph in &self.sections {
            if ph.is_code() {
                let raw_iova = iova_base.wrapping_add(cur_code_off as u32);
                let aligned_iova = align_addr(raw_iova, ph.p_align, ph.p_paddr);
                let buf_off = aligned_iova.wrapping_sub(iova_base) as usize;
                let filesz = ph.p_filesz as usize;
                let memsz = ph.p_memsz as usize;
                let file_off = ph.p_offset as usize;
                if file_off
                    .checked_add(filesz)
                    .is_none_or(|e| e > self.elf.len())
                    || buf_off
                        .checked_add(memsz)
                        .is_none_or(|e| e > code_image.len())
                {
                    return Err("mloader_code_section_oob");
                }
                code_image[buf_off..buf_off + filesz]
                    .copy_from_slice(&self.elf[file_off..file_off + filesz]);
                placed.push(PlacedSection {
                    buf_off: Some(buf_off),
                    dsp_iova: aligned_iova,
                    src_offs: ph.p_paddr,
                    size: ph.p_memsz,
                    is_text: true,
                });
                cur_code_off += self.code_sizes[code_idx];
                code_idx += 1;
            } else if ph.is_data() {
                let req = self.data_mem_req[data_idx];
                let raw_iova = if req == MEM_REQ_REQUIRE_DRAM0 || req == MEM_REQ_REQUIRE_DRAM1 {
                    let a = cur_dram_data;
                    cur_dram_data = cur_dram_data.wrapping_add(self.data_sizes[data_idx] as u32);
                    a
                } else {
                    let a = cur_ddr_data;
                    cur_ddr_data = cur_ddr_data.wrapping_add(self.data_sizes[data_idx] as u32);
                    a
                };
                let aligned_iova = align_addr(raw_iova, ph.p_align, ph.p_paddr);
                placed.push(PlacedSection {
                    buf_off: None,
                    dsp_iova: aligned_iova,
                    src_offs: ph.p_paddr,
                    size: ph.p_memsz,
                    is_text: false,
                });
                data_idx += 1;
            } else {
                // Scratch section holds relocation data in the ELF file, not loaded into DSP RAM.
                placed.push(PlacedSection {
                    buf_off: None,
                    dsp_iova: 0,
                    src_offs: ph.p_paddr,
                    size: ph.p_memsz,
                    is_text: false,
                });
            }
        }

        // Locate `DT_RELA` and `DT_RELASZ`.
        let mut rela_ptr = None;
        let mut rela_sz = 0usize;
        let dyn_off = self.dyn_phdr.p_offset as usize;
        let dyn_end = dyn_off.saturating_add(self.dyn_phdr.p_memsz as usize);
        let mut cur = dyn_off;
        while cur + 8 <= dyn_end && cur + 8 <= self.elf.len() {
            let tag = rd_i32(&self.elf, cur);
            let val = rd_u32(&self.elf, cur + 4);
            cur += 8;
            match tag {
                DT_NULL => break,
                DT_RELA => rela_ptr = Some(val),
                DT_RELASZ => rela_sz = val as usize,
                _ => {}
            }
        }

        if let Some(d_ptr) = rela_ptr
            && rela_sz > 0
        {
            let rela_file_off = if let Some(si) = self.scratch_index {
                let sp = self.sections[si];
                sp.p_offset.wrapping_add(d_ptr).wrapping_sub(sp.p_vaddr) as usize
            } else {
                self.sections[0].p_offset.wrapping_add(d_ptr) as usize
            };
            let rela_count = rela_sz / 12;
            if rela_file_off
                .checked_add(rela_count * 12)
                .is_none_or(|e| e > self.elf.len())
            {
                return Err("mloader_rela_oob");
            }
            let sep = if self.scratch_index.is_some() {
                MIN_SEPARATION
            } else {
                0
            };

            for i in 0..rela_count {
                let roff = rela_file_off + i * 12;
                let r_offset = rd_u32(&self.elf, roff);
                let r_info = rd_u32(&self.elf, roff + 4);
                let r_addend = rd_i32(&self.elf, roff + 8) as u32;

                // Skip relocations targeting data segments (matching `is_data_segment`).
                let Some(src_sec) = find_section(&placed, r_offset, sep) else {
                    return Err("mloader_reloc_src_not_found");
                };
                if !src_sec.is_text {
                    continue;
                }
                if (r_info >> 8) != 0 {
                    return Err("mloader_unexpected_sym_reloc");
                }
                let r_type = (r_info & 0xff) as u8;
                let patch_off = src_sec
                    .buf_off
                    .ok_or("mloader_missing_text_buf")?
                    .wrapping_add(r_offset.wrapping_sub(src_sec.src_offs) as usize);
                let src_iova = src_sec
                    .dsp_iova
                    .wrapping_add(r_offset.wrapping_sub(src_sec.src_offs));

                if (R_XTENSA_SLOT0_OP..=R_XTENSA_SLOT14_OP).contains(&r_type) {
                    let target_iova = resolve_iova(&placed, r_addend, sep)?;
                    relocate_const16_op(
                        &mut code_image,
                        patch_off,
                        (r_type - R_XTENSA_SLOT0_OP) as usize,
                        target_iova,
                    )?;
                } else if (R_XTENSA_SLOT0_ALT..=R_XTENSA_SLOT14_ALT).contains(&r_type) {
                    let target_iova = resolve_iova(&placed, r_addend, sep)?;
                    relocate_const16_op(
                        &mut code_image,
                        patch_off,
                        (r_type - R_XTENSA_SLOT0_ALT) as usize,
                        target_iova >> 16,
                    )?;
                } else if r_type == R_XTENSA_RELATIVE {
                    let cur_val = read_unaligned_u32(&code_image, patch_off)?;
                    let target_iova = resolve_iova(&placed, cur_val.wrapping_add(r_addend), sep)?;
                    write_unaligned_u32(&mut code_image, patch_off, target_iova)?;
                } else if r_type == R_XTENSA_32_PCREL {
                    let target_iova = resolve_iova(&placed, r_addend, sep)?;
                    write_unaligned_u32(
                        &mut code_image,
                        patch_off,
                        target_iova.wrapping_sub(src_iova),
                    )?;
                } else if r_type != R_XTENSA_NONE {
                    return Err("mloader_unsupported_reloc");
                }
            }
        }

        // Resolve `prepare` and `eval` symbol IOVAs from `.symtab` + `.strtab`.
        let funcs = self.resolve_op_funcs(&placed)?;
        Ok(RelocatedOperator { code_image, funcs })
    }

    fn resolve_op_funcs(
        &self,
        placed: &[PlacedSection],
    ) -> core::result::Result<OperatorFuncs, &'static str> {
        let shoff = rd_u32(&self.elf, 32) as usize;
        let shentsize = rd_u16(&self.elf, 46) as usize;
        let shnum = rd_u16(&self.elf, 48) as usize;
        let shstrndx = rd_u16(&self.elf, 50) as usize;
        if shentsize < 40
            || shnum == 0
            || shstrndx >= shnum
            || shoff
                .checked_add(shnum * shentsize)
                .is_none_or(|e| e > self.elf.len())
        {
            return Err("mloader_bad_shdrs");
        }

        let shstr =
            Shdr32::parse(&self.elf, shoff + shstrndx * shentsize).ok_or("mloader_bad_shstr")?;
        let shstr_bytes = self
            .elf
            .get(shstr.sh_offset as usize..(shstr.sh_offset + shstr.sh_size) as usize)
            .ok_or("mloader_shstr_oob")?;

        let mut symstr_bytes: Option<&[u8]> = None;
        for k in 0..shnum {
            let sh = Shdr32::parse(&self.elf, shoff + k * shentsize).ok_or("mloader_sh_oob")?;
            if sh.sh_type == SHT_STRTAB
                && cstr_at(shstr_bytes, sh.sh_name as usize) == Some(".strtab")
            {
                symstr_bytes = self
                    .elf
                    .get(sh.sh_offset as usize..(sh.sh_offset + sh.sh_size) as usize);
                break;
            }
        }
        let symstr = symstr_bytes.ok_or("mloader_missing_strtab")?;

        let mut funcs = OperatorFuncs::default();
        for k in 0..shnum {
            let sh = Shdr32::parse(&self.elf, shoff + k * shentsize).ok_or("mloader_sh_oob")?;
            if sh.sh_type != SHT_SYMTAB {
                continue;
            }
            let sym_off = sh.sh_offset as usize;
            let sym_num = (sh.sh_size as usize) / 16;
            for i in 0..sym_num {
                let s = sym_off + i * 16;
                if s + 16 > self.elf.len() {
                    break;
                }
                let st_name = rd_u32(&self.elf, s) as usize;
                let st_value = rd_u32(&self.elf, s + 4);
                let st_info = self.elf[s + 12];
                if (st_info & 0x0f) != STT_FUNC {
                    continue;
                }
                let Some(name) = cstr_at(symstr, st_name) else {
                    continue;
                };
                if name != "prepare" && name != "eval" {
                    continue;
                }
                for sec in placed {
                    if st_value >= sec.src_offs && st_value < sec.src_offs.wrapping_add(sec.size) {
                        let real_addr = sec
                            .dsp_iova
                            .wrapping_add(st_value.wrapping_sub(sec.src_offs));
                        if name == "prepare" {
                            funcs.prepare_fn = real_addr;
                        } else if name == "eval" {
                            funcs.eval_fn = real_addr;
                        }
                        break;
                    }
                }
            }
        }

        if funcs.eval_fn == 0 {
            return Err("mloader_eval_not_found");
        }
        Ok(funcs)
    }
}

fn find_section(placed: &[PlacedSection], addr: u32, sep: u32) -> Option<PlacedSection> {
    for &sec in placed {
        if sec.dsp_iova == 0 {
            continue;
        }
        if addr.saturating_add(sep) >= sec.src_offs
            && addr < sec.src_offs.saturating_add(sec.size).saturating_add(sep)
        {
            return Some(sec);
        }
    }
    None
}

fn resolve_iova(
    placed: &[PlacedSection],
    addr: u32,
    sep: u32,
) -> core::result::Result<u32, &'static str> {
    let sec = find_section(placed, addr, sep).ok_or("mloader_reloc_target_not_found")?;
    Ok(sec.dsp_iova.wrapping_add(addr.wrapping_sub(sec.src_offs)))
}

fn read_unaligned_u32(buf: &[u8], off: usize) -> core::result::Result<u32, &'static str> {
    let bytes: [u8; 4] = buf
        .get(off..off + 4)
        .ok_or("mloader_patch_oob")?
        .try_into()
        .map_err(|_| "mloader_patch_oob")?;
    Ok(u32::from_le_bytes(bytes))
}

fn write_unaligned_u32(
    buf: &mut [u8],
    off: usize,
    val: u32,
) -> core::result::Result<(), &'static str> {
    let dst = buf.get_mut(off..off + 4).ok_or("mloader_patch_oob")?;
    dst.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

/// Returns the Xtensa bundle format length in bits (24, 64, or 128) for formats
/// containing `CONST16` (`core-const16w.inc`).
const fn xtimm_get_format_length(insn0: u32) -> usize {
    if (insn0 & 0x8) == 0 {
        24
    } else if (insn0 & 0x0100_000f) == 0xf || (insn0 & 0xf) == 0xe {
        128
    } else if (insn0 & 0x0300_000f) == 0x0100_000f {
        64
    } else {
        0
    }
}

/// Patches the 16-bit immediate field of a `CONST16` instruction inside a
/// 24-bit, 64-bit (N0/N1/N2), or 128-bit (F0/F1/F2/F3/F4/F6/F7/F11) Xtensa bundle.
fn relocate_const16_op(
    buf: &mut [u8],
    off: usize,
    _slot: usize,
    value: u32,
) -> core::result::Result<(), &'static str> {
    // Read first 4 bytes to decode bundle format length.
    let insn0 = read_unaligned_u32(buf, off)?;
    let fmt_bits = xtimm_get_format_length(insn0);
    if fmt_bits == 0 {
        return Err("mloader_unknown_const16_fmt");
    }

    if fmt_bits <= 32 {
        let patched = ((value << 16) >> 8) | (insn0 & !0x00ff_ff00);
        // 24-bit instruction occupies 3 bytes; keep byte 3 untouched.
        let b = patched.to_le_bytes();
        let dst = buf.get_mut(off..off + 3).ok_or("mloader_patch_oob")?;
        dst.copy_from_slice(&b[0..3]);
        return Ok(());
    }

    let nbytes = fmt_bits / 8; // 8 or 16 bytes
    let nwords = nbytes / 4; // 2 or 4 words
    let slice = buf.get_mut(off..off + nbytes).ok_or("mloader_patch_oob")?;
    let mut insn = [0u32; 4];
    for w in 0..nwords {
        insn[w] = u32::from_le_bytes([
            slice[w * 4],
            slice[w * 4 + 1],
            slice[w * 4 + 2],
            slice[w * 4 + 3],
        ]);
    }

    if !xtimm_fmt_large_immediate_field_set(&mut insn, value) {
        return Err("mloader_unsupported_large_const16_fmt");
    }

    for w in 0..nwords {
        slice[w * 4..w * 4 + 4].copy_from_slice(&insn[w].to_le_bytes());
    }
    Ok(())
}

/// Exact bit-level port of `xtimm_fmt_large_immediate_field_set` (`core-const16w.inc`).
fn xtimm_fmt_large_immediate_field_set(insn: &mut [u32; 4], value: u32) -> bool {
    if (insn[0] & 0x0100_000f) == 0xf && (insn[3] & 0x410c_0000) == 0x4100_0000 {
        /* F0 */
        insn[0] = ((value << 24) >> 16) | (((value << 23) >> 31) << 26) | (insn[0] & !0x0400_ff00);
        insn[1] = (((value << 21) >> 31) << 29) | (insn[1] & !0x2000_0000);
        insn[2] = (((value << 18) >> 31) << 16)
            | (((value << 19) >> 30) << 17)
            | (((value << 17) >> 31) << 19)
            | (((value << 22) >> 31) << 20)
            | (((value << 16) >> 31) << 22)
            | (insn[2] & !0x005f_0000);
        true
    } else if (insn[0] & 0x0100_000f) == 0xf && (insn[3] & 0x4000_0000) == 0 {
        /* F11 */
        insn[0] = ((value << 24) >> 16) | (insn[0] & !0xff00);
        insn[1] = (((value << 21) >> 29) << 25)
            | (((value << 20) >> 31) << 29)
            | (insn[1] & !0x2e00_0000);
        insn[2] = (((value << 19) >> 31) << 13)
            | (((value << 17) >> 30) << 17)
            | (((value << 16) >> 31) << 30)
            | (insn[2] & !0x4006_2000);
        true
    } else if (insn[0] & 0x0100_000f) == 0xf && (insn[3] & 0x410e_0000) == 0x4104_0000 {
        /* F1 */
        insn[0] = ((value << 24) >> 16) | (((value << 23) >> 31) << 26) | (insn[0] & !0x0400_ff00);
        insn[1] =
            (((value << 22) >> 31) << 3) | (((value << 21) >> 31) << 29) | (insn[1] & !0x2000_0008);
        insn[2] = (((value << 16) >> 27) << 15) | (insn[2] & !0x000f_8000);
        true
    } else if (insn[0] & 0x0100_000f) == 0xf && (insn[3] & 0x410e_8000) == 0x4108_0000 {
        /* F2 */
        insn[0] = ((value << 24) >> 16) | (insn[0] & !0xff00);
        insn[1] = (((value << 17) >> 30) << 29) | (insn[1] & !0x6000_0000);
        insn[2] = (((value << 19) >> 28) << 15)
            | (((value << 16) >> 31) << 19)
            | (((value << 23) >> 31) << 20)
            | (insn[2] & !0x001f_8000);
        true
    } else if (insn[0] & 0xf) == 0xe {
        /* F3 */
        insn[0] = ((value << 24) >> 16) | (((value << 23) >> 31) << 26) | (insn[0] & !0x0400_ff00);
        insn[1] = (((value << 21) >> 31) << 29) | (insn[1] & !0x2000_0000);
        insn[2] = (((value << 22) >> 31) << 14)
            | (((value << 19) >> 30) << 17)
            | ((value >> 13) << 30)
            | (insn[2] & !0xc006_4000);
        insn[3] = ((value << 16) >> 31) | (insn[3] & !0x1);
        true
    } else if (insn[0] & 0x0100_000f) == 0xf && (insn[3] & 0x4100_0000) == 0x4000_0000 {
        /* F4 */
        insn[0] = ((value << 24) >> 16) | (((value << 22) >> 31) << 26) | (insn[0] & !0x0400_ff00);
        insn[1] = (((value << 21) >> 31) << 29) | (insn[1] & !0x2000_0000);
        insn[2] = (((value << 23) >> 31) << 14) | (insn[2] & !0x4000);
        insn[3] = ((value << 16) >> 27) | (insn[3] & !0x1f);
        true
    } else if (insn[0] & 0x0100_000f) == 0xf && (insn[3] & 0x410e_8000) == 0x4108_8000 {
        /* F6 */
        insn[0] = ((value << 24) >> 16) | (insn[0] & !0xff00);
        insn[1] = (((value << 17) >> 30) << 29) | (insn[1] & !0x6000_0000);
        insn[2] = (((value << 16) >> 31) << 7)
            | (((value << 19) >> 28) << 15)
            | (((value << 23) >> 31) << 20)
            | (insn[2] & !0x0017_8080);
        true
    } else if (insn[0] & 0x0100_000f) == 0xf && (insn[3] & 0x410e_0000) == 0x4106_0000 {
        /* F7 */
        insn[0] = ((value << 24) >> 16) | (((value << 23) >> 31) << 26) | (insn[0] & !0x0400_ff00);
        insn[1] =
            (((value << 22) >> 31) << 3) | (((value << 21) >> 31) << 29) | (insn[1] & !0x2000_0008);
        insn[2] = (((value << 17) >> 30) << 15)
            | (((value << 19) >> 30) << 17)
            | (((value << 16) >> 31) << 19)
            | (insn[2] & !0x000f_8000);
        true
    } else if (insn[0] & 0x0300_000f) == 0x0100_000f && (insn[1] & 0x4200_0000) == 0x4000_0000 {
        /* N1 */
        insn[0] = ((value << 23) >> 15) | (insn[0] & !0x0001_ff00);
        insn[1] = (((value << 21) >> 30) << 1)
            | (((value << 19) >> 30) << 5)
            | (((value << 16) >> 29) << 9)
            | (insn[1] & !0xe66);
        true
    } else if (insn[0] & 0x0300_000f) == 0x0100_000f && (insn[1] & 0x4200_0000) == 0x4200_0000 {
        /* N2 */
        insn[0] = ((value << 24) >> 16) | (((value << 23) >> 31) << 26) | (insn[0] & !0x0400_ff00);
        insn[1] = (((value << 19) >> 30) << 1)
            | (((value << 21) >> 30) << 3)
            | (((value << 17) >> 30) << 5)
            | (((value << 16) >> 31) << 8)
            | (insn[1] & !0x17e);
        true
    } else if (insn[0] & 0x0300_000f) == 0x0100_000f && (insn[1] & 0x4000_0000) == 0 {
        /* N0 */
        insn[0] = ((value << 23) >> 15) | (insn[0] & !0x0001_ff00);
        insn[1] =
            (((value << 21) >> 30) << 1) | (((value << 16) >> 27) << 18) | (insn[1] & !0x007c_0006);
        true
    } else {
        false
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::*;

    use super::*;

    #[ktest]
    fn const16_small_and_large_formats() {
        // 24-bit format (bit 3 == 0): patch bits 23..8 without disturbing opcode byte 0 or byte 3.
        let mut buf = [0x02u8, 0x00, 0x00, 0xaa];
        relocate_const16_op(&mut buf, 0, 0, 0x1234).unwrap();
        assert_eq!(buf, [0x02, 0x34, 0x12, 0xaa]);

        // Format length classifier.
        assert_eq!(xtimm_get_format_length(0x0000_0002), 24);
        assert_eq!(xtimm_get_format_length(0x0100_000f), 64);
        assert_eq!(xtimm_get_format_length(0x0000_000f), 128);
        assert_eq!(xtimm_get_format_length(0x0000_000e), 128);
    }
}

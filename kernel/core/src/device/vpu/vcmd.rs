// SPDX-License-Identifier: MPL-2.0

//! Safe-Rust VeriSilicon Hantro VCMD 1.2.1 (`0x43421201`) command-buffer ring
//! scheduler and Uncached DRAM pool manager for EIC7700X VC8000D.
//!
//! Matches RockOS 6.6 `drivers/staging/media/eswin/vdec/hantro_vcmd.c`:
//! - Two physically contiguous 2 MiB Uncached DRAM pools (`cmdbuf_pool` and
//!   `status_pool`, 256 × 8 KiB units each) mapped directly into userspace via
//!   the EIC7700 hardware non-cacheable DRAM alias (zero L3 flush overhead).
//! - Slot 0 is reserved for `config_status_cmdbuf_id`, populated on init by
//!   running a real VCMD `RREG + END` command buffer through VC8000D hardware.
//! - Hardware interrupt-driven completion on PLIC0 IRQ 236 with automatic
//!   chaining (`JMP_RDY_1`) and per-process leak cleanup on fd close.

use alloc::{collections::VecDeque, sync::Arc};
use core::{
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
    time::Duration,
};

use ostd::{
    io::IoMem,
    mm::{FrameAllocOptions, HasPaddr, HasSize, PAGE_SIZE, USegment, VmIo, VmIoOnce},
    sync::WaitQueue,
};

use super::regs::{
    AXIFE_OFFSET, VCMD_OFFSET, VCMD_REG_CONTROL, VCMD_REG_EXT_INT_GATE, VCMD_REG_INT_CTL,
    VCMD_REG_INT_STATUS, VDEC_OFFSET,
};
use crate::{fs::file::MappedObject, prelude::*, vm::vmar::MapHandle};

pub(super) const CMDBUF_UNIT_SIZE: usize = 8192; // 512 * 4 * 4 (matches RockOS CMDBUF_MAX_SIZE)
pub(super) const CMDBUF_POOL_TOTAL_SIZE: usize = 2 * 1024 * 1024; // 2 MiB
pub(super) const MAX_CMDBUFS: usize = CMDBUF_POOL_TOTAL_SIZE / CMDBUF_UNIT_SIZE; // 256
pub(super) const ANY_CMDBUF_ID: u16 = 0xffff;

// VCMD 1.2.1 register offsets (relative to VCMD_OFFSET = 0x0)
const VCMD_REG_EXE_CMDBUF_COUNT: usize = 0x0c;
const VCMD_REG_TIMEOUT: usize = 0x4c;
const VCMD_REG_EXE_CMD_ADDR_LO: usize = 0x50;
const VCMD_REG_EXE_CMD_ADDR_HI: usize = 0x54;
const VCMD_REG_EXE_CMDBUF_LEN: usize = 0x58;
const VCMD_REG_AXI_CFG: usize = 0x5c;
const VCMD_REG_RDY_CMDBUF_COUNT: usize = 0x60;
const VCMD_REG_CMDBUF_EXE_ID: usize = 0x68;

// VCMD opcodes (bits [31:27])
const OPCODE_MASK: u32 = 0x1f << 27;
const OPCODE_END: u32 = 0x02 << 27;
const OPCODE_RREG: u32 = 0x16 << 27;
const OPCODE_JMP: u32 = 0x19 << 27;
const JMP_RDY_1: u32 = 1 << 26;
const JMP_IE_1: u32 = 1 << 25;

// VCMD_REG_CONTROL (0x40) bits
const CTRL_START_TRIGGER: u32 = 1 << 0;
const CTRL_RESET_ALL: u32 = 1 << 1;
const CTRL_MASTER_OUT_CLK_GATE_DIS: u32 = 1 << 5;

// VCMD_REG_INT_STATUS (0x44) / INT_CTL (0x48) bits
const IRQ_ENDCMD: u32 = 1 << 0;
const IRQ_BUSERR: u32 = 1 << 1;
const IRQ_TIMEOUT: u32 = 1 << 2;
const IRQ_CMDERR: u32 = 1 << 3;
const IRQ_ABORT: u32 = 1 << 4;
const IRQ_JMPD: u32 = 1 << 6;
const IRQ_JMPP: u32 = 1 << 7;
const IRQ_ERR_MASK: u32 = IRQ_BUSERR | IRQ_TIMEOUT | IRQ_CMDERR | IRQ_ABORT;
const IRQ_ENABLE_MASK: u32 = IRQ_ENDCMD | IRQ_ERR_MASK | IRQ_JMPD | IRQ_JMPP;

/// Contiguous 2 MiB VCMD buffer pool backed by EIC7700 Uncached DRAM alias.
pub(super) struct VcmdPool {
    segment: USegment,
    uncached_view: Option<ostd::mm::dma::UncachedView>,
    paddr: usize,
    size: usize,
}

impl VcmdPool {
    fn alloc(size: usize) -> core::result::Result<Arc<Self>, &'static str> {
        let aligned = size.next_multiple_of(PAGE_SIZE);
        let nframes = aligned / PAGE_SIZE;
        let seg = FrameAllocOptions::new()
            .zeroed(true)
            .alloc_segment(nframes)
            .map_err(|_| "vpu_vcmd_pool_alloc_failed")?;
        let segment: USegment = seg.into();
        let paddr = segment.paddr();
        let actual_size = segment.size();
        // Clean CPU-zeroed lines once so dirty zero cachelines never evict over DMA.
        let _ = ostd::mm::dma::sync_segment_to_device(&segment, 0..actual_size);
        let uncached_view = ostd::mm::dma::UncachedView::try_from_segment(&segment, 0..actual_size)
            .ok()
            .flatten();
        Ok(Arc::new(Self {
            segment,
            uncached_view,
            paddr,
            size: actual_size,
        }))
    }

    pub(super) fn paddr(&self) -> usize {
        self.paddr
    }

    pub(super) fn size(&self) -> usize {
        self.size
    }

    fn read_u32(&self, byte_off: usize) -> u32 {
        if let Some(ref view) = self.uncached_view {
            view.io_mem().read_once::<u32>(byte_off).unwrap_or(0)
        } else {
            let mut b = [0u8; 4];
            let _ = self.segment.read_bytes(byte_off, &mut b);
            u32::from_le_bytes(b)
        }
    }

    fn write_u32(&self, byte_off: usize, val: u32) {
        if let Some(ref view) = self.uncached_view {
            let _ = view.io_mem().write_once(byte_off, &val);
        } else {
            let _ = self.segment.write_bytes(byte_off, &val.to_le_bytes());
        }
    }

    fn flush_slot(&self, slot_id: u16) {
        if self.uncached_view.is_some() {
            return;
        }
        let start = (slot_id as usize) * CMDBUF_UNIT_SIZE;
        let _ =
            ostd::mm::dma::sync_segment_to_device(&self.segment, start..start + CMDBUF_UNIT_SIZE);
    }

    pub(super) fn map_into_userspace(
        self: &Arc<Self>,
        handle: &mut MapHandle,
    ) -> Box<dyn MappedObject> {
        if let Some(ref view) = self.uncached_view {
            handle.map_iomem(0, view.io_mem().clone());
        } else {
            let npages = self.size / PAGE_SIZE;
            for page_idx in 0..npages {
                let slice = self
                    .segment
                    .slice(&(page_idx * PAGE_SIZE..(page_idx + 1) * PAGE_SIZE));
                if let Some(frame) = slice.into_iter().next() {
                    handle.map_frame(page_idx * PAGE_SIZE, frame);
                }
            }
        }
        Box::new(VcmdPoolMapHandle(Arc::clone(self)))
    }
}

struct VcmdPoolMapHandle(Arc<VcmdPool>);

impl core::fmt::Debug for VcmdPoolMapHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VcmdPoolMapHandle")
            .field("paddr", &self.0.paddr())
            .field("size", &self.0.size())
            .finish()
    }
}

impl MappedObject for VcmdPoolMapHandle {
    fn dup_at_offset(&self, _offset: usize) -> Box<dyn MappedObject> {
        Box::new(Self(Arc::clone(&self.0)))
    }
}

#[derive(Clone, Copy, Debug)]
struct CmdbufSlot {
    in_use: bool,
    owner_id: u64,
    cmdbuf_size: usize,
    has_end_cmd: bool,
    linked: bool,
    run_done: bool,
    waited: bool,
}

impl Default for CmdbufSlot {
    fn default() -> Self {
        Self {
            in_use: false,
            owner_id: 0,
            cmdbuf_size: 0,
            has_end_cmd: false,
            linked: false,
            run_done: false,
            waited: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct VcmdInitReport {
    pub(super) cmdbuf_pool_paddr: usize,
    pub(super) status_pool_paddr: usize,
    pub(super) dma_selftest_ok: bool,
    pub(super) dma_asic_id: u32,
    pub(super) last_irq_status: u32,
    pub(super) hw_exe_count: u32,
}

pub(super) struct VcmdEngine {
    vdec_io: IoMem,
    cmdbuf_pool: Arc<VcmdPool>,
    status_pool: Arc<VcmdPool>,
    reg_mem_pool: Arc<VcmdPool>,
    slots: [CmdbufSlot; MAX_CMDBUFS],
    active_queue: VecDeque<u16>,
    /// Last completed JMP-terminated `(slot_id, cmdbuf_size)` where VCMD hardware
    /// is currently parked in PEND state (`START_TRIGGER=1`, `JMP RDY=0`).
    /// Chaining the next job onto this slot's JMP avoids aborting/restarting VCMD.
    parked_tail: Option<(u16, usize)>,
    working: bool,
    sw_rdy_count: u32,
    hw_exe_count_prev: u32,
    last_irq_status: u32,
    pub(super) init_report: VcmdInitReport,
}

impl VcmdEngine {
    pub(super) fn init(
        vdec_io: IoMem,
        wait_queue: &WaitQueue,
        irq_count: &AtomicU64,
        irq_status_latch: &AtomicU32,
    ) -> core::result::Result<Self, &'static str> {
        let cmdbuf_pool = VcmdPool::alloc(CMDBUF_POOL_TOTAL_SIZE)?;
        let status_pool = VcmdPool::alloc(CMDBUF_POOL_TOTAL_SIZE)?;
        // Dedicated 4 KiB Uncached DRAM page for VCMD 1.2.1 automatic register
        // readback slots (`word[1..2]` and `word[n-7..n-6]` patched on link).
        let reg_mem_pool = VcmdPool::alloc(PAGE_SIZE)?;

        let mut slots = [CmdbufSlot::default(); MAX_CMDBUFS];
        // Reserve slot 0 permanently for `config_status_cmdbuf_id`.
        slots[0].in_use = true;
        slots[0].owner_id = 0;

        let mut engine = Self {
            vdec_io,
            cmdbuf_pool: Arc::clone(&cmdbuf_pool),
            status_pool: Arc::clone(&status_pool),
            reg_mem_pool,
            slots,
            active_queue: VecDeque::new(),
            parked_tail: None,
            working: false,
            sw_rdy_count: 0,
            hw_exe_count_prev: 0,
            last_irq_status: 0,
            init_report: VcmdInitReport {
                cmdbuf_pool_paddr: cmdbuf_pool.paddr(),
                status_pool_paddr: status_pool.paddr(),
                dma_selftest_ok: false,
                dma_asic_id: 0,
                last_irq_status: 0,
                hw_exe_count: 0,
            },
        };

        engine.hw_reset(irq_status_latch);
        engine.run_config_status_selftest(wait_queue, irq_count, irq_status_latch);
        Ok(engine)
    }

    pub(super) fn cmdbuf_pool(&self) -> &Arc<VcmdPool> {
        &self.cmdbuf_pool
    }

    pub(super) fn status_pool(&self) -> &Arc<VcmdPool> {
        &self.status_pool
    }

    fn read_reg(&self, off: usize) -> u32 {
        self.vdec_io
            .read_once::<u32>(VCMD_OFFSET + off)
            .unwrap_or(0)
    }

    fn write_reg(&self, off: usize, val: u32) {
        let _ = self.vdec_io.write_once(VCMD_OFFSET + off, &val);
    }

    fn hw_reset(&mut self, irq_status_latch: &AtomicU32) {
        self.write_reg(VCMD_REG_CONTROL, CTRL_RESET_ALL);
        for _ in 0..2000 {
            core::hint::spin_loop();
        }
        self.write_reg(VCMD_REG_CONTROL, 0);
        let st = self.read_reg(VCMD_REG_INT_STATUS);
        if st != 0 {
            self.write_reg(VCMD_REG_INT_STATUS, st);
        }
        irq_status_latch.store(0, Ordering::Release);
        self.parked_tail = None;
        self.working = false;
        self.sw_rdy_count = 0;
        self.hw_exe_count_prev = self.read_reg(VCMD_REG_EXE_CMDBUF_COUNT);
    }

    /// Executes slot 0 (`config_status_cmdbuf_id`): a real VCMD command buffer
    /// that reads VC8000D's 512 registers into `status_pool[0] + VDEC_OFFSET/2`
    /// via `OPCODE_RREG`, followed by `OPCODE_END`.
    ///
    /// Proves live VCMD DMA read/write coherency + hardware execution on boot.
    fn run_config_status_selftest(
        &mut self,
        wait_queue: &WaitQueue,
        irq_count: &AtomicU64,
        irq_status_latch: &AtomicU32,
    ) {
        const REG_COUNT: u32 = 512;
        let status_off_in_slot = VDEC_OFFSET / 2; // matches RockOS create_read_all_registers_cmdbuf
        let status_dst_paddr = (self.status_pool.paddr() + status_off_in_slot) as u64;

        // Write VCMD slot 0:
        // [0..4]: RREG 512 regs starting at VDEC_OFFSET (0x800) into status_dst_paddr
        // [4..6]: END command (64-bit aligned)
        self.cmdbuf_pool
            .write_u32(0, OPCODE_RREG | (REG_COUNT << 16) | (VDEC_OFFSET as u32));
        self.cmdbuf_pool.write_u32(4, status_dst_paddr as u32);
        self.cmdbuf_pool
            .write_u32(8, (status_dst_paddr >> 32) as u32);
        self.cmdbuf_pool.write_u32(12, 0);
        self.cmdbuf_pool.write_u32(16, OPCODE_END);
        self.cmdbuf_pool.write_u32(20, 0);
        self.cmdbuf_pool.flush_slot(0);

        self.slots[0].cmdbuf_size = 24;
        self.slots[0].has_end_cmd = true;
        self.slots[0].linked = true;
        self.slots[0].run_done = false;
        self.active_queue.push_back(0);
        self.sw_rdy_count = self.sw_rdy_count.wrapping_add(1);
        self.start_hw_with_head(0);

        // Wait up to 200 ms for VCMD ENDCMD (works both via IRQ and direct poll).
        let start = aster_time::read_monotonic_time();
        let deadline = start + Duration::from_millis(200);
        let mut completed = false;
        while aster_time::read_monotonic_time() < deadline {
            let irq_seq = irq_count.load(Ordering::Acquire);
            if self.poll_hw_completion(irq_status_latch) || self.slots[0].run_done {
                completed = true;
                break;
            }
            let _ = wait_queue.wait_until_or_timeout(
                || {
                    if irq_count.load(Ordering::Acquire) != irq_seq {
                        Some(())
                    } else {
                        None
                    }
                },
                &Duration::from_millis(2),
            );
        }
        if !completed {
            let _ = self.poll_hw_completion(irq_status_latch);
        }
        self.status_pool.flush_slot(0);
        let dma_asic_id = self.status_pool.read_u32(status_off_in_slot);
        let hw_exe_count = self.read_reg(VCMD_REG_EXE_CMDBUF_COUNT);
        self.init_report = VcmdInitReport {
            cmdbuf_pool_paddr: self.cmdbuf_pool.paddr(),
            status_pool_paddr: self.status_pool.paddr(),
            dma_selftest_ok: self.slots[0].run_done && (dma_asic_id >> 16) == 0x9001,
            dma_asic_id,
            last_irq_status: self.last_irq_status,
            hw_exe_count,
        };
        // Keep slot 0 reserved (`in_use = true`) with populated status_pool[0]
        // for userspace CWL `config_status_cmdbuf_id = 0` queries.
        self.slots[0].linked = false;
        self.slots[0].run_done = true;
    }

    fn start_hw_with_head(&mut self, head_id: u16) {
        let slot = self.slots[head_id as usize];
        let cmd_paddr = (self.cmdbuf_pool.paddr() + (head_id as usize) * CMDBUF_UNIT_SIZE) as u64;
        let qwords = ((slot.cmdbuf_size + 7) / 8) as u32;

        core::sync::atomic::fence(Ordering::SeqCst);

        // Clear any stale IRQ status bits
        let stale = self.read_reg(VCMD_REG_INT_STATUS);
        if stale != 0 {
            self.write_reg(VCMD_REG_INT_STATUS, stale);
        }

        // Program VCMD 1.2.1 registers matching RockOS `vcmd_start()`
        self.write_reg(VCMD_REG_CONTROL, CTRL_MASTER_OUT_CLK_GATE_DIS);
        self.write_reg(VCMD_REG_INT_CTL, IRQ_ENABLE_MASK);
        self.write_reg(VCMD_REG_TIMEOUT, 0x8000_0000 | 0x1dcd_6500);
        self.write_reg(VCMD_REG_EXE_CMD_ADDR_LO, cmd_paddr as u32);
        self.write_reg(VCMD_REG_EXE_CMD_ADDR_HI, (cmd_paddr >> 32) as u32);
        self.write_reg(VCMD_REG_EXE_CMDBUF_LEN, qwords);
        self.write_reg(VCMD_REG_AXI_CFG, 0x0010_0000); // MAX_BURST_LEN = 0x10
        self.write_reg(VCMD_REG_RDY_CMDBUF_COUNT, self.sw_rdy_count);
        self.write_reg(VCMD_REG_EXT_INT_GATE, 0xffff_ffff);
        self.write_reg(VCMD_REG_CMDBUF_EXE_ID, head_id as u32);

        self.working = true;
        core::sync::atomic::fence(Ordering::SeqCst);
        self.write_reg(VCMD_REG_CONTROL, CTRL_START_TRIGGER);
    }

    pub(super) fn reserve_cmdbuf(&mut self, owner_id: u64) -> Result<u16> {
        let parked_id = self.parked_tail.map(|(id, _)| id);
        for id in 1..MAX_CMDBUFS {
            if !self.slots[id].in_use && parked_id != Some(id as u16) {
                self.slots[id] = CmdbufSlot {
                    in_use: true,
                    owner_id,
                    cmdbuf_size: CMDBUF_UNIT_SIZE,
                    has_end_cmd: false,
                    linked: false,
                    run_done: false,
                    waited: false,
                };
                return Ok(id as u16);
            }
        }
        Err(errno!(EBUSY, "all 255 VCMD cmdbuf slots busy"))
    }

    pub(super) fn link_and_run_cmdbuf(
        &mut self,
        owner_id: u64,
        cmdbuf_id: u16,
        cmdbuf_size: usize,
        irq_status_latch: &AtomicU32,
    ) -> Result<()> {
        let idx = cmdbuf_id as usize;
        if idx == 0 || idx >= MAX_CMDBUFS {
            return Err(errno!(EINVAL, "invalid VCMD cmdbuf_id"));
        }
        if !self.slots[idx].in_use || self.slots[idx].owner_id != owner_id {
            return Err(errno!(EINVAL, "VCMD cmdbuf_id not owned by caller"));
        }
        if cmdbuf_size < 8 || cmdbuf_size > CMDBUF_UNIT_SIZE {
            return Err(errno!(EINVAL, "invalid VCMD cmdbuf_size"));
        }

        // First drain any already-finished hardware state so `working` is accurate.
        let _ = self.poll_hw_completion(irq_status_latch);

        let slot_base = idx * CMDBUF_UNIT_SIZE;

        // Patch VCMD 1.2.1 (`> HW_ID_1_0_C`) per-core register copy destinations
        // matching RockOS `hantro_vcmd.c:link_and_run_cmdbuf()`. Userspace
        // `libes_vdec` emits:
        // - `word[0] = OPCODE_RREG | (1<<16) | 0x68` (EXECUTING_CMDBUF_ID)
        // - `word[n-8] = OPCODE_RREG | (27<<16) | 0x00` (all 27 VCMD regs)
        // with placeholder destination addresses (e.g. `0x0` or `0x18`) that the
        // kernel must overwrite with this core's `reg_mem_pool` physical address;
        // without patching, VCMD DMAs to low unmapped addresses and raises
        // `IRQ_BUSERR (0x2)`.
        let reg_mem_pa = self.reg_mem_pool.paddr() as u64;
        if cmdbuf_size >= 16 {
            let head_w = self.cmdbuf_pool.read_u32(slot_base);
            if (head_w & OPCODE_MASK) == OPCODE_RREG
                && (head_w & 0xffff) == VCMD_REG_CMDBUF_EXE_ID as u32
            {
                let exec_id_dst = reg_mem_pa + (27 * 4);
                self.cmdbuf_pool
                    .write_u32(slot_base + 4, exec_id_dst as u32);
                self.cmdbuf_pool
                    .write_u32(slot_base + 8, (exec_id_dst >> 32) as u32);
            }
        }
        if cmdbuf_size >= 32 {
            let tail_rreg_off = slot_base + cmdbuf_size - 32;
            let tail_rreg_w = self.cmdbuf_pool.read_u32(tail_rreg_off);
            if (tail_rreg_w & OPCODE_MASK) == OPCODE_RREG && (tail_rreg_w & 0xffff) == 0 {
                self.cmdbuf_pool
                    .write_u32(tail_rreg_off + 4, reg_mem_pa as u32);
                self.cmdbuf_pool
                    .write_u32(tail_rreg_off + 8, (reg_mem_pa >> 32) as u32);
            }
        }

        let last_word_off = slot_base + cmdbuf_size.saturating_sub(16);
        let tail_op = self.cmdbuf_pool.read_u32(last_word_off) & OPCODE_MASK;
        let last2_op = self
            .cmdbuf_pool
            .read_u32(slot_base + cmdbuf_size.saturating_sub(8))
            & OPCODE_MASK;
        let has_end = last2_op == OPCODE_END || tail_op == OPCODE_END;

        // If this cmdbuf terminates in a JMP instruction, ensure IE=1 so we
        // always receive a JMPD/JMPP interrupt on completion.
        if !has_end && tail_op == OPCODE_JMP {
            let jmp_w = self.cmdbuf_pool.read_u32(last_word_off);
            self.cmdbuf_pool.write_u32(last_word_off, jmp_w | JMP_IE_1);
        }
        self.cmdbuf_pool.flush_slot(cmdbuf_id);

        self.slots[idx].cmdbuf_size = cmdbuf_size;
        self.slots[idx].has_end_cmd = has_end;
        self.slots[idx].linked = true;
        self.slots[idx].run_done = false;
        self.slots[idx].waited = false;

        // Chain directly onto either the active queue tail (if it ends in JMP)
        // or `parked_tail` where VCMD is currently parked in PEND state.
        let chain_target = if self.working {
            if let Some(&prev_id) = self.active_queue.back() {
                if !self.slots[prev_id as usize].has_end_cmd
                    && !self.slots[prev_id as usize].run_done
                {
                    Some((prev_id, self.slots[prev_id as usize].cmdbuf_size))
                } else {
                    None
                }
            } else {
                self.parked_tail
            }
        } else {
            None
        };
        let chained = if let Some((prev_id, prev_size)) = chain_target
            && prev_size >= 16
        {
            let prev_base = (prev_id as usize) * CMDBUF_UNIT_SIZE;
            let jmp_off = prev_base + prev_size - 16;
            let next_paddr = (self.cmdbuf_pool.paddr() + slot_base) as u64;
            let next_qwords = ((cmdbuf_size + 7) / 8) as u32;
            let prev_op = self.cmdbuf_pool.read_u32(jmp_off) & 0xffff_0000;
            self.cmdbuf_pool.write_u32(jmp_off + 12, cmdbuf_id as u32);
            self.cmdbuf_pool
                .write_u32(jmp_off + 8, (next_paddr >> 32) as u32);
            self.cmdbuf_pool.write_u32(jmp_off + 4, next_paddr as u32);
            core::sync::atomic::fence(Ordering::SeqCst);
            self.cmdbuf_pool
                .write_u32(jmp_off, prev_op | JMP_RDY_1 | JMP_IE_1 | next_qwords);
            self.cmdbuf_pool.flush_slot(prev_id);
            self.parked_tail = None;
            true
        } else {
            false
        };

        self.active_queue.push_back(cmdbuf_id);
        self.sw_rdy_count = self.sw_rdy_count.wrapping_add(1);

        if chained {
            core::sync::atomic::fence(Ordering::SeqCst);
            self.write_reg(VCMD_REG_RDY_CMDBUF_COUNT, self.sw_rdy_count);
        } else if !self.working {
            self.start_hw_with_head(cmdbuf_id);
        }
        Ok(())
    }

    /// Reads hardware completion state (`INT_STATUS` + `EXE_CMDBUF_COUNT`),
    /// marks finished cmdbufs `run_done`, and restarts the next queued job if
    /// hardware stopped on an `END` command.
    pub(super) fn poll_hw_completion(&mut self, irq_status_latch: &AtomicU32) -> bool {
        let hw_status = self.read_reg(VCMD_REG_INT_STATUS);
        if hw_status != 0 {
            self.write_reg(VCMD_REG_INT_STATUS, hw_status);
        }
        let irq_status = hw_status | irq_status_latch.swap(0, Ordering::AcqRel);
        if irq_status != 0 {
            self.last_irq_status = irq_status;
        }

        let hw_exe = self.read_reg(VCMD_REG_EXE_CMDBUF_COUNT);
        let mut progressed = false;

        // Advance completed slots by `hw_exe - hw_exe_count_prev`
        let delta = hw_exe.wrapping_sub(self.hw_exe_count_prev);
        if delta > 0 {
            self.hw_exe_count_prev = hw_exe;
            for _ in 0..delta {
                if let Some(done_id) = self.active_queue.pop_front() {
                    let s = &mut self.slots[done_id as usize];
                    s.run_done = true;
                    if !s.has_end_cmd {
                        self.parked_tail = Some((done_id, s.cmdbuf_size));
                    } else {
                        self.parked_tail = None;
                    }
                    self.status_pool.flush_slot(done_id);
                    progressed = true;
                }
            }
        }

        if (irq_status & IRQ_ERR_MASK) != 0 {
            ostd::warn!(
                "ASTERINAS_VPU_VCMD_ERR irq_status={:#x} exe_id={} hw_exe={} sw_rdy={}",
                irq_status,
                self.read_reg(VCMD_REG_CMDBUF_EXE_ID),
                hw_exe,
                self.sw_rdy_count,
            );
            // Complete the faulted head slot so waiter wakes with error recovery.
            if let Some(fault_id) = self.active_queue.pop_front() {
                self.slots[fault_id as usize].run_done = true;
            }
            self.hw_reset(irq_status_latch);
            if let Some(&next_id) = self.active_queue.front() {
                self.sw_rdy_count = self.active_queue.len() as u32;
                self.start_hw_with_head(next_id);
            }
            return true;
        }

        if (irq_status & IRQ_ENDCMD) != 0 {
            // END command stopped the hardware fetcher. If the head wasn't popped
            // by hw_exe yet (some revisions lag 1 cycle), pop it now.
            if let Some(head_id) = self.active_queue.front().copied()
                && self.slots[head_id as usize].has_end_cmd
            {
                self.active_queue.pop_front();
                self.slots[head_id as usize].run_done = true;
                self.status_pool.flush_slot(head_id);
                progressed = true;
            }
            self.working = false;
            self.parked_tail = None;
            if let Some(&next_id) = self.active_queue.front() {
                self.start_hw_with_head(next_id);
            }
        } else if self.active_queue.is_empty() && self.parked_tail.is_none() && self.working {
            self.working = false;
        }

        progressed
    }

    pub(super) fn check_ready(
        &mut self,
        owner_id: u64,
        req_id: u16,
        irq_status_latch: &AtomicU32,
    ) -> Option<u16> {
        let _ = self.poll_hw_completion(irq_status_latch);
        if req_id != ANY_CMDBUF_ID {
            let idx = req_id as usize;
            if idx < MAX_CMDBUFS
                && self.slots[idx].in_use
                && self.slots[idx].owner_id == owner_id
                && self.slots[idx].run_done
            {
                self.slots[idx].waited = true;
                return Some(req_id);
            }
            return None;
        }
        for id in 1..MAX_CMDBUFS {
            let s = &mut self.slots[id];
            if s.in_use && s.owner_id == owner_id && s.run_done && !s.waited {
                s.waited = true;
                return Some(id as u16);
            }
        }
        None
    }

    pub(super) fn release_cmdbuf(&mut self, owner_id: u64, cmdbuf_id: u16) {
        let idx = cmdbuf_id as usize;
        if idx == 0 || idx >= MAX_CMDBUFS {
            return;
        }
        if self.slots[idx].in_use && self.slots[idx].owner_id == owner_id {
            self.active_queue.retain(|&id| id != cmdbuf_id);
            self.slots[idx] = CmdbufSlot::default();
        }
    }

    pub(super) fn cleanup_owner(&mut self, owner_id: u64, irq_status_latch: &AtomicU32) {
        let _ = self.poll_hw_completion(irq_status_latch);
        for id in 1..MAX_CMDBUFS {
            if self.slots[id].in_use && self.slots[id].owner_id == owner_id {
                self.active_queue.retain(|&q| q != id as u16);
                self.slots[id] = CmdbufSlot::default();
            }
        }
    }

    pub(super) fn submodule_offsets() -> (u16, u16) {
        (VDEC_OFFSET as u16, AXIFE_OFFSET as u16)
    }
}

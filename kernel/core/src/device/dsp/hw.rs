// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700X Vision DSP hardware subsystem (`0x5228_0400`), PMU/CRG
//! power/clock/reset control, mailbox IPC, SMMU-mapped DMA buffers, and
//! per-core operator/task runtime.

use core::sync::atomic::{Ordering, fence};

use aster_dmabuf::{DmaAccess, DmaBuf, alloc_contiguous, alloc_contiguous_with_cache};
use ostd::{arch::boot::DEVICE_TREE, io::IoMem, mm::VmIoOnce};
use spin::Once;

use super::{
    abi::{
        D2hMsg, DSP_2M_SIZE, DSP_FIRMWARE_IOVA, DSP_FIRMWARE_IOVA_SIZE, DSP_FIRMWARE_PATH,
        DSP_IDDR_IOVA, DSP_IDDR_IOVA_SIZE, DSP_MBOX_E31_IOVA, DSP_MBOX_E31_IOVA_SIZE,
        DSP_MBOX_EACH_IOVA_SIZE, DSP_MBOX_RX_IOVA, DSP_MBOX_TX_IOVA, DSP_OP_LIB_DIR, DSP_PTS_IOVA,
        DSP_PTS_IOVA_SIZE, DSP_UART_IOVA, DSP_UART_IOVA_SIZE, DSP_UART_MUTEX_IOVA,
        DSP_UART_MUTEX_IOVA_SIZE, DspFwState, DspHwPerfInfo, NUM_DSP_CORES, OperatorFuncs,
        pack_h2d_flat1, pack_h2d_invalid_icache,
    },
    firmware::{DspLocalSramIo, load_dsp_firmware_elf, read_firmware_from_vfs},
    mloader::{parse_operator_lib, read_operator_file},
    smmu::{
        SmmuDomain, SmmuMemAttr, WIN2030_SID_DSP_0, smmu0, win2030_dynm_sid_enable,
        win2030_tbu_power_dsp,
    },
};
use crate::prelude::*;

// EIC7700X Die-0 PMU power domains for DSP1..3 (`eswin-win2030-die0-soc.dtsi`).
// DSP0 lives in the always-on domain.
const PMU_BASE: usize = 0x5180_8000;
const PMU_DSP_DOMAIN_OFFS: [usize; 3] = [0x40, 0x200, 0x240]; // DSP1, DSP2, DSP3
const PMU_PD_CTRL: usize = 0x00;
const PMU_PD_SW_COLLAPSE: usize = 0x04;
const PMU_PD_DEBUG: usize = 0x28;
const PMU_PD_STATUS_MASK: u32 = 0x03;

// EIC7700X Die-0 CRG DSP clock & reset registers (`clk_eic7700.h`, `eswin,eic7700-reset.h`).
const CRG_DSP_ACLK_CTRL: usize = 0x5182_8138;
const CRG_DSP_CFG_CTRL: usize = 0x5182_813c;
const CRG_DSP_RST_CTRL: usize = 0x5182_8408;
const CRG_MBOX_RST_CTRL: usize = 0x5182_8430;
// AXI(0) | CFG(1) | DIV4(2) | DIV_0(4) | DIV_1(5) | DIV_2(6) | DIV_3(7)
const DSP_SUBSYS_RST_ALL_MASK: u32 = 0xf7;
// Mailboxes 4, 5 (NPU) + 8..=15 (DSP0..3 TX/RX)
const MBOX_DSP_ALL_MASK: u32 = 0xff00 | (1 << 4) | (1 << 5);

// EIC7700X Die-0 DSP subsystem control registers (`0x5228_0400`, `dsp_platform.c`).
const DSP_SUBSYS_BASE: usize = 0x5228_0400;
const DSP_SUBSYS_SIZE: usize = 0x1000;
const REG_DSP_START: usize = 0x00;
const REG_DSP_STAT: usize = 0x04;
const REG_DSP_PRID: usize = 0x08;
const REG_DSP_RESET: usize = 0x18;
const REG_USR_CONF0: usize = 0x1c;
const REG_DSP_DYARID: usize = 0x504;
const REG_DSP_DYAWID: usize = 0x508;
const DSP_CORE_REG_STRIDE: usize = 0x20;
const DSP_SID_REG_STRIDE: usize = 0x08;

const DSP_STAT_VECTOR_SEL: u32 = 1 << 0;
const DSP_RESET_RUNSTALL: u32 = 1 << 0;
const DSP_RESET_CORE: u32 = 1 << 1;
const DSP_RESET_DEBUG: u32 = 1 << 2;

// Syscon DSP config (`0x5181_0330`, written with `0xF0F0` during `es_dsp_reset`).
const SYSCON_DSP_CFG_ADDR: usize = 0x5181_0330;

// Shared peripheral physical addresses mapped into DSP SMMU IOVA space.
const PTS_PHYS_BASE: usize = 0x5184_0000;
const UART0_PHYS_BASE: usize = 0x5090_0000;
const UART_MUTEX_PHYS_BASE: usize = 0x5182_0000;
const UART_MUTEX_UNIT_OFF: usize = 0x04;
const MBOX_E31_PHYS_BASE: usize = 0x50a4_0000; // Mailbox 4: U84/DSP -> NPU E31
const NPU_SPRAM_PHYS_BASE: usize = 0x5900_0000;
const NPU_SPRAM_SIZE: usize = 0x0040_0000;

// Per-core mailbox physical bases (`eswin-mailbox.h`):
//   TX (U84/E31 -> DSP i): Mailboxes 8, 10, 12, 14
//   RX (DSP i   -> U84  ): Mailboxes 9, 11, 13, 15
const MBOX_U84_TO_DSP_BASES: [usize; NUM_DSP_CORES] =
    [0x50a8_0000, 0x50aa_0000, 0x50ac_0000, 0x50ae_0000];
const MBOX_DSP_TO_U84_BASES: [usize; NUM_DSP_CORES] =
    [0x50a9_0000, 0x50ab_0000, 0x50ad_0000, 0x50af_0000];
const MBOX_APERTURE_SIZE: usize = 0x100;

// Mailbox register offsets (`dsp_mailbox.h`).
const MBOX_WR_DATA0: usize = 0x00;
const MBOX_WR_DATA1: usize = 0x04;
const MBOX_RD_DATA0: usize = 0x08;
const MBOX_RD_DATA1: usize = 0x0c;
const MBOX_FIFO_STATUS: usize = 0x10;
const MBOX_INT_CTRL: usize = 0x18;
const MBOX_WR_LOCK: usize = 0x1c;

const MBOX_FIFO_FULL_BIT: u32 = 1 << 0;
const MBOX_WRITE_FIFO_BIT: u32 = 1 << 31;
const MBOX_LOCK_BIT_U84: u32 = 1 << 0;

// DSP DRAM1 telemetry offsets relative to per-core DRAM1 base (`0x5b12_0000 + core * 0x4_0000`).
// Matches `dsp_platform.c`: `DSP_FW_STATE_ADDR = 0x5b13ffb0`, `DSP_PERF_START_ADDR = 0x5b13ffc0`.
const DSP_DRAM1_FW_STATE_OFF: usize = 0x1_ffb0;
const DSP_DRAM1_PERF_OFF: usize = 0x1_ffc0;

struct DspSubsysHw {
    subsys_io: IoMem,
    syscon_dsp_cfg: IoMem,
    uart_mutex: IoMem,
}

static DSP_SUBSYS: Once<core::result::Result<Mutex<DspSubsysHw>, &'static str>> = Once::new();

fn power_on_dsp_pmu_domains() {
    for &off in &PMU_DSP_DOMAIN_OFFS {
        let base = PMU_BASE + off;
        let Ok(pmu) = IoMem::acquire(base..base + 0x2c) else {
            continue;
        };
        if (pmu.read_once::<u32>(PMU_PD_DEBUG).unwrap_or(0) & PMU_PD_STATUS_MASK) != 0 {
            continue;
        }
        let _ = pmu.write_once(PMU_PD_CTRL, &0u32);
        let _ = pmu.write_once(PMU_PD_SW_COLLAPSE, &0u32);
        for _ in 0..50_000 {
            if (pmu.read_once::<u32>(PMU_PD_DEBUG).unwrap_or(0) & PMU_PD_STATUS_MASK) != 0 {
                break;
            }
            core::hint::spin_loop();
        }
    }
}

fn init_dsp_subsys_once() -> core::result::Result<Mutex<DspSubsysHw>, &'static str> {
    let tree = DEVICE_TREE.get().ok_or("dsp_no_fdt")?;
    if tree
        .find_compatible(&["es-dsp-subsys", "eswin-dsp"])
        .is_none()
        || tree.find_compatible(&["eswin,eic7700-clock"]).is_none()
    {
        return Err("dsp_not_in_fdt");
    }

    // 1. Power on PMU domains for DSP1..3 (DSP0 is always-on).
    power_on_dsp_pmu_domains();

    // 2. Enable DSPT ACLK & CFG clocks and capture live CRG divider state.
    let (mut aclk_val, mut cfg_val) = (0u32, 0u32);
    if let Ok(clk) = IoMem::acquire(CRG_DSP_ACLK_CTRL..CRG_DSP_CFG_CTRL + 4) {
        let aclk = clk.read_once::<u32>(0).unwrap_or(0);
        let cfg = clk.read_once::<u32>(4).unwrap_or(0);
        aclk_val = aclk | (1 << 31);
        cfg_val = cfg | (1 << 31);
        let _ = clk.write_once(0, &aclk_val);
        let _ = clk.write_once(4, &cfg_val);
    }
    for _ in 0..2_000 {
        core::hint::spin_loop();
    }

    // 3. Pulse-deassert DSP subsystem resets (`es_dsp_subsys_probe` -> `dsp_subsys_reset`).
    if let Ok(rst) = IoMem::acquire(CRG_DSP_RST_CTRL..CRG_DSP_RST_CTRL + 4) {
        let cur = rst.read_once::<u32>(0).unwrap_or(0);
        let _ = rst.write_once(0, &(cur & !DSP_SUBSYS_RST_ALL_MASK));
        for _ in 0..2_000 {
            core::hint::spin_loop();
        }
        let _ = rst.write_once(0, &(cur | DSP_SUBSYS_RST_ALL_MASK));
        for _ in 0..10_000 {
            core::hint::spin_loop();
        }
    }

    // 4. Ensure clocks and resets for Mailboxes 4, 5, and 8..=15 are enabled/deasserted.
    let _ = crate::arch::eic7700_clk::enable_lsp_clk_en1(MBOX_DSP_ALL_MASK);
    if let Ok(mrst) = IoMem::acquire(CRG_MBOX_RST_CTRL..CRG_MBOX_RST_CTRL + 4) {
        let cur = mrst.read_once::<u32>(0).unwrap_or(0);
        let _ = mrst.write_once(0, &(cur | MBOX_DSP_ALL_MASK));
    }
    for _ in 0..2_000 {
        core::hint::spin_loop();
    }

    let subsys_io = IoMem::acquire(DSP_SUBSYS_BASE..DSP_SUBSYS_BASE + DSP_SUBSYS_SIZE)
        .map_err(|_| "dsp_subsys_mmio_unavailable")?;
    let syscon_dsp_cfg = IoMem::acquire(SYSCON_DSP_CFG_ADDR..SYSCON_DSP_CFG_ADDR + 4)
        .map_err(|_| "dsp_syscon_cfg_unavailable")?;
    let uart_mutex = IoMem::acquire(UART_MUTEX_PHYS_BASE..UART_MUTEX_PHYS_BASE + 0x10)
        .map_err(|_| "dsp_uart_mutex_unavailable")?;
    let _ = uart_mutex.write_once(UART_MUTEX_UNIT_OFF, &0u32);

    // Ensure SMMU0 is initialized in bypass-preserving mode before any DSP core boots.
    let smmu_lock = smmu0()?;
    let tcu_st = smmu_lock.lock().tcu_node_status();

    ostd::info!(
        "ASTERINAS_DSP_SUBSYS status=ready base={:#x} tcu_status={:#x} aclk_ctrl={:#x} cfg_ctrl={:#x}",
        DSP_SUBSYS_BASE,
        tcu_st,
        aclk_val,
        cfg_val
    );

    Ok(Mutex::new(DspSubsysHw {
        subsys_io,
        syscon_dsp_cfg,
        uart_mutex,
    }))
}

pub(crate) fn ensure_subsys_ready() -> core::result::Result<(), &'static str> {
    DSP_SUBSYS
        .call_once(init_dsp_subsys_once)
        .as_ref()
        .map(|_| ())
        .map_err(|e| *e)
}

/// Loaded Xtensa operator cached in a DSP core's 32-bit IOVA address space.
pub(crate) struct LoadedDspOp {
    pub(crate) funcs: OperatorFuncs,
    _code_buf: Arc<DmaBuf>,
}

/// A contiguous DMA buffer mapped into a specific DSP core's 32-bit IOVA space.
pub(crate) struct DspMappedBuf {
    pub(crate) buf: Arc<DmaBuf>,
    pub(crate) iova: u32,
    core_id: usize,
}

impl DspMappedBuf {
    pub(crate) fn flush(&self) {
        fence(Ordering::SeqCst);
        self.buf.flush_cache();
    }
}

impl Drop for DspMappedBuf {
    fn drop(&mut self) {
        if let Ok(core_lock) = get_booted_core(self.core_id) {
            core_lock
                .lock()
                .unmap_ephemeral_buf(self.iova, self.buf.size());
        }
    }
}

struct DmaMapEntry {
    iova: u32,
    size: usize,
    refcount: usize,
    _buf: Arc<DmaBuf>,
}

struct CachedIoDmaEntry {
    iova: u32,
    size: usize,
    weak: Weak<DmaBuf>,
    last_used: u64,
}

const MAX_CACHED_IO_DMABUFS: usize = 64;

/// Per-core Vision DSP runtime state.
pub(crate) struct DspCoreRuntime {
    core_id: usize,
    domain: SmmuDomain,
    _fw_buf: Arc<DmaBuf>,
    _iddr_buf: Arc<DmaBuf>,
    sram_iova_base: u32,
    mbox_tx: IoMem,
    mbox_rx: IoMem,
    mbox_irq_bit: u32,
    sram_io: DspLocalSramIo,
    loaded_ops: BTreeMap<String, Arc<LoadedDspOp>>,
    mapped_dmabufs: BTreeMap<usize, DmaMapEntry>,
    cached_io_dmabufs: BTreeMap<usize, CachedIoDmaEntry>,
    io_cache_seq: u64,
    pub(crate) perf_enabled: bool,
}

static DSP_CORES: [Once<core::result::Result<Mutex<DspCoreRuntime>, &'static str>>; NUM_DSP_CORES] =
    [const { Once::new() }; NUM_DSP_CORES];

fn boot_dsp_core_once(core_id: usize) -> core::result::Result<Mutex<DspCoreRuntime>, &'static str> {
    if core_id >= NUM_DSP_CORES {
        return Err("dsp_bad_core_id");
    }
    let subsys_lock = DSP_SUBSYS
        .call_once(init_dsp_subsys_once)
        .as_ref()
        .map_err(|e| *e)?;

    // 1. Read Xtensa base firmware ELF from rootfs.
    let fw_elf = read_firmware_from_vfs(DSP_FIRMWARE_PATH)?;

    // 2. Acquire per-core TX/RX mailboxes and drain any stale RX entries.
    let tx_base = MBOX_U84_TO_DSP_BASES[core_id];
    let rx_base = MBOX_DSP_TO_U84_BASES[core_id];
    let mbox_tx = IoMem::acquire(tx_base..tx_base + MBOX_APERTURE_SIZE)
        .map_err(|_| "dsp_mbox_tx_unavailable")?;
    let mbox_rx = IoMem::acquire(rx_base..rx_base + MBOX_APERTURE_SIZE)
        .map_err(|_| "dsp_mbox_rx_unavailable")?;
    let mbox_irq_bit: u32 = 1u32 << (5 + core_id);

    for _ in 0..16 {
        let _ = mbox_rx.read_once::<u32>(MBOX_RD_DATA0);
        if mbox_rx.read_once::<u32>(MBOX_RD_DATA1).unwrap_or(0) == 0 {
            break;
        }
        let _ = mbox_rx.write_once(MBOX_RD_DATA1, &0u32);
    }
    let _ = mbox_rx.write_once(MBOX_INT_CTRL, &0x1u32);

    // 3. Allocate contiguous firmware (4 MiB) and IDDR/SPAD (6 MiB) DRAM buffers.
    let fw_buf = alloc_contiguous(DSP_FIRMWARE_IOVA_SIZE).map_err(|_| "dsp_fw_buf_alloc_failed")?;
    let iddr_buf = alloc_contiguous(DSP_IDDR_IOVA_SIZE).map_err(|_| "dsp_iddr_buf_alloc_failed")?;
    let fw_paddr = fw_buf.contiguous_paddr().ok_or("dsp_fw_buf_noncontig")?;
    let iddr_paddr = iddr_buf
        .contiguous_paddr()
        .ok_or("dsp_iddr_buf_noncontig")?;

    // 4. Enable core clock (`USR_CONF0`) and power up DSP TBU7 slice.
    {
        let subsys = subsys_lock.lock();
        let conf0 = subsys
            .subsys_io
            .read_once::<u32>(REG_USR_CONF0)
            .unwrap_or(0);
        let _ = subsys
            .subsys_io
            .write_once(REG_USR_CONF0, &(conf0 | (3u32 << (core_id * 2))));
    }
    win2030_tbu_power_dsp(core_id, true)?;

    // 5. Create dedicated Stage-1 SMMU domain for `WIN2030_SID_DSP_0 + core_id` and map
    //    all reserved DSP IOVAs (`dsp_main.h` + `dsp_platform.c`).
    let sid = WIN2030_SID_DSP_0 + (core_id as u32);
    let asid = (1 + core_id) as u16;
    let mut domain = SmmuDomain::new(sid, asid)?;
    let _ = domain.cd_paddr();

    domain.map_fixed(
        DSP_FIRMWARE_IOVA,
        fw_paddr,
        DSP_FIRMWARE_IOVA_SIZE,
        SmmuMemAttr::NormalNc,
    )?;
    domain.map_fixed(
        DSP_IDDR_IOVA,
        iddr_paddr,
        DSP_IDDR_IOVA_SIZE,
        SmmuMemAttr::NormalNc,
    )?;
    domain.map_fixed(
        DSP_PTS_IOVA,
        PTS_PHYS_BASE,
        DSP_PTS_IOVA_SIZE,
        SmmuMemAttr::DeviceMmio,
    )?;
    domain.map_fixed(
        DSP_MBOX_E31_IOVA,
        MBOX_E31_PHYS_BASE,
        DSP_MBOX_E31_IOVA_SIZE,
        SmmuMemAttr::DeviceMmio,
    )?;
    domain.map_fixed(
        DSP_MBOX_RX_IOVA,
        tx_base,
        DSP_MBOX_EACH_IOVA_SIZE,
        SmmuMemAttr::DeviceMmio,
    )?;
    domain.map_fixed(
        DSP_MBOX_TX_IOVA,
        rx_base,
        DSP_MBOX_EACH_IOVA_SIZE,
        SmmuMemAttr::DeviceMmio,
    )?;
    domain.map_fixed(
        DSP_UART_IOVA,
        UART0_PHYS_BASE,
        DSP_UART_IOVA_SIZE,
        SmmuMemAttr::DeviceMmio,
    )?;
    domain.map_fixed(
        DSP_UART_MUTEX_IOVA,
        UART_MUTEX_PHYS_BASE,
        DSP_UART_MUTEX_IOVA_SIZE,
        SmmuMemAttr::DeviceMmio,
    )?;

    // Map NPU 4 MiB SPRAM into DSP IOVA space so `DLA_MEM_CV` tensors are zero-copy accessible.
    let sram_iova_base = domain.map_dynamic(
        NPU_SPRAM_PHYS_BASE,
        NPU_SPRAM_SIZE,
        PAGE_SIZE as u32,
        SmmuMemAttr::NormalNc,
    )?;

    // 6. Halt and reset DSP core (`es_dsp_halt` + `es_dsp_reset`), program PRID, reset vector,
    //    and dynamic SMMU StreamID (`DYAWID`/`DYARID` + `win2030_dynm_sid_enable`).
    let rst_off = REG_DSP_RESET + core_id * DSP_CORE_REG_STRIDE;
    let prid_off = REG_DSP_PRID + core_id * DSP_CORE_REG_STRIDE;
    let start_off = REG_DSP_START + core_id * DSP_CORE_REG_STRIDE;
    let stat_off = REG_DSP_STAT + core_id * DSP_CORE_REG_STRIDE;
    let dyarid_off = REG_DSP_DYARID + core_id * DSP_SID_REG_STRIDE;
    let dyawid_off = REG_DSP_DYAWID + core_id * DSP_SID_REG_STRIDE;
    let sid_field = (sid & 0xff) << 16;

    {
        let subsys = subsys_lock.lock();
        let io = &subsys.subsys_io;

        // Halt (RUNSTALL=1) + assert DEBUG_RESET & CORE_RESET.
        let r = io.read_once::<u32>(rst_off).unwrap_or(0);
        let _ = io.write_once(rst_off, &(r | DSP_RESET_RUNSTALL));
        let r = io.read_once::<u32>(rst_off).unwrap_or(0);
        let _ = io.write_once(rst_off, &(r | DSP_RESET_DEBUG | DSP_RESET_CORE));
        for _ in 0..200_000 {
            core::hint::spin_loop();
        }

        // Program PRID, reset vector (`0xfe00_0000`), and STAT_VECTOR_SEL.
        let p = io.read_once::<u32>(prid_off).unwrap_or(0);
        let _ = io.write_once(prid_off, &((p & !0xffff) | (core_id as u32)));
        let _ = io.write_once(start_off, &DSP_FIRMWARE_IOVA);
        let st = io.read_once::<u32>(stat_off).unwrap_or(0);
        let _ = io.write_once(stat_off, &(st | DSP_STAT_VECTOR_SEL));

        // Deassert CORE_RESET.
        let r = io.read_once::<u32>(rst_off).unwrap_or(0);
        let _ = io.write_once(rst_off, &(r & !DSP_RESET_CORE));

        // Program dynamic read/write SMMU StreamIDs and trigger SCU handshake.
        let aw = io.read_once::<u32>(dyawid_off).unwrap_or(0);
        let _ = io.write_once(dyawid_off, &((aw & !0x00ff_0000) | sid_field));
        let ar = io.read_once::<u32>(dyarid_off).unwrap_or(0);
        let _ = io.write_once(dyarid_off, &((ar & !0x00ff_0000) | sid_field));
        win2030_dynm_sid_enable()?;

        let _ = subsys.syscon_dsp_cfg.write_once(0, &0x0000_f0f0u32);

        // Deassert DEBUG_RESET and clear UART mutex before loading firmware.
        let r = io.read_once::<u32>(rst_off).unwrap_or(0);
        let _ = io.write_once(rst_off, &(r & !DSP_RESET_DEBUG));
        let _ = subsys.uart_mutex.write_once(UART_MUTEX_UNIT_OFF, &0u32);
    }

    // 7. Acquire per-core IRAM/DRAM0/DRAM1 once and load `eic7700_dsp_fw` ELF32 segments.
    let sram_io = DspLocalSramIo::acquire(core_id)?;
    let seg_count = load_dsp_firmware_elf(core_id, &fw_elf, &fw_buf, &sram_io)?;

    // 8. Release RUNSTALL (`es_dsp_release`) so Xtensa DSP starts executing at `0xfe00_0000`.
    {
        let subsys = subsys_lock.lock();
        let io = &subsys.subsys_io;
        let r = io.read_once::<u32>(rst_off).unwrap_or(0);
        let _ = io.write_once(rst_off, &(r & !DSP_RESET_RUNSTALL));
    }

    // 9. Wait for `DSP_CMD_READY` (`status == 0 && return_value == 2`) over Mailbox RX.
    let mut ready = false;
    let mut last_msg = None;
    for _ in 0..3_000_000u32 {
        let d0 = mbox_rx.read_once::<u32>(MBOX_RD_DATA0).unwrap_or(0);
        let d1 = mbox_rx.read_once::<u32>(MBOX_RD_DATA1).unwrap_or(0);
        if d1 != 0 {
            let _ = mbox_rx.write_once(MBOX_RD_DATA1, &0u32);
            let msg = D2hMsg::from_words(d0, d1);
            last_msg = Some(msg);
            if msg.is_ready() {
                ready = true;
                break;
            }
        }
        core::hint::spin_loop();
    }

    let fw_st = read_fw_state_from_dram1(&sram_io.dram1);
    if !ready {
        // Halt core on sync failure and dump SMMU EventQ + firmware telemetry.
        let subsys = subsys_lock.lock();
        let r = subsys.subsys_io.read_once::<u32>(rst_off).unwrap_or(0);
        let _ = subsys
            .subsys_io
            .write_once(rst_off, &(r | DSP_RESET_RUNSTALL));
        drop(subsys);

        let smmu_events = smmu0().map(|s| s.lock().drain_eventq()).unwrap_or(0);
        ostd::info!(
            "ASTERINAS_DSP_CORE core={} status=timeout sid={} segs={} sram_iova={:#x} last_msg={:?} fw_state=({},{},{},{}) exc={:#x} ps={:#x} pc={:#x} smmu_evts={}",
            core_id,
            sid,
            seg_count,
            sram_iova_base,
            last_msg,
            fw_st.fw_state,
            fw_st.npu_task_state,
            fw_st.dsp_task_state,
            fw_st.func_state,
            fw_st.exccause,
            fw_st.ps,
            fw_st.pc,
            smmu_events,
        );
        return Err("dsp_core_sync_timeout");
    }

    ostd::info!(
        "ASTERINAS_DSP_CORE core={} status=ready sid={} segs={} fw_len={} sram_iova={:#x} fw_state={}",
        core_id,
        sid,
        seg_count,
        fw_elf.len(),
        sram_iova_base,
        fw_st.fw_state,
    );

    Ok(Mutex::new(DspCoreRuntime {
        core_id,
        domain,
        _fw_buf: fw_buf,
        _iddr_buf: iddr_buf,
        sram_iova_base,
        mbox_tx,
        mbox_rx,
        mbox_irq_bit,
        sram_io,
        loaded_ops: BTreeMap::new(),
        mapped_dmabufs: BTreeMap::new(),
        cached_io_dmabufs: BTreeMap::new(),
        io_cache_seq: 0,
        perf_enabled: false,
    }))
}

fn read_fw_state_from_dram1(dram1: &IoMem) -> DspFwState {
    DspFwState::from_words(
        dram1.read_once::<u32>(DSP_DRAM1_FW_STATE_OFF).unwrap_or(0),
        dram1
            .read_once::<u32>(DSP_DRAM1_FW_STATE_OFF + 4)
            .unwrap_or(0),
        dram1
            .read_once::<u32>(DSP_DRAM1_FW_STATE_OFF + 8)
            .unwrap_or(0),
        dram1
            .read_once::<u32>(DSP_DRAM1_FW_STATE_OFF + 12)
            .unwrap_or(0),
    )
}

/// Ensures DSP core `core_id` (`0..4`) is powered on, SMMU-configured, and booted.
pub(crate) fn ensure_core_booted(
    core_id: usize,
) -> core::result::Result<&'static Mutex<DspCoreRuntime>, &'static str> {
    if core_id >= NUM_DSP_CORES {
        return Err("dsp_bad_core_id");
    }
    DSP_CORES[core_id]
        .call_once(|| boot_dsp_core_once(core_id))
        .as_ref()
        .map_err(|e| *e)
}

/// Returns an already-booted DSP core handle without triggering a new boot.
fn get_booted_core(
    core_id: usize,
) -> core::result::Result<&'static Mutex<DspCoreRuntime>, &'static str> {
    if core_id >= NUM_DSP_CORES {
        return Err("dsp_bad_core_id");
    }
    DSP_CORES[core_id]
        .get()
        .ok_or("dsp_core_not_booted")?
        .as_ref()
        .map_err(|e| *e)
}

impl DspCoreRuntime {
    pub(crate) fn core_id(&self) -> usize {
        self.core_id
    }

    pub(crate) fn sram_iova(&self, spram_offset: usize) -> Result<u32> {
        if spram_offset >= NPU_SPRAM_SIZE {
            return Err(errno!(EINVAL, "SPRAM offset out of range"));
        }
        Ok(self.sram_iova_base.wrapping_add(spram_offset as u32))
    }

    /// Reads the live firmware state struct from DRAM1 (`DSP_FW_STATE_ADDR`).
    pub(crate) fn read_fw_state(&self) -> DspFwState {
        read_fw_state_from_dram1(&self.sram_io.dram1)
    }

    /// Reads the live hardware performance counters from DRAM1 (`DSP_PERF_START_ADDR`).
    pub(crate) fn read_hw_perf(&self) -> DspHwPerfInfo {
        let io = &self.sram_io.dram1;
        let base = DSP_DRAM1_PERF_OFF;
        let lo = io.read_once::<u32>(base + 56).unwrap_or(0) as u64;
        let hi = io.read_once::<u32>(base + 60).unwrap_or(0) as u64;
        DspHwPerfInfo {
            core_id: io.read_once::<u32>(base).unwrap_or(self.core_id as u32),
            op_index: io.read_once::<u32>(base + 4).unwrap_or(0),
            op_type: io.read_once::<u32>(base + 8).unwrap_or(0),
            flat1_start_time: io.read_once::<u32>(base + 12).unwrap_or(0),
            prepare_start_time: io.read_once::<u32>(base + 16).unwrap_or(0),
            prepare_end_time: io.read_once::<u32>(base + 20).unwrap_or(0),
            eval_start_time: io.read_once::<u32>(base + 24).unwrap_or(0),
            eval_end_time: io.read_once::<u32>(base + 28).unwrap_or(0),
            notify_start_time: io.read_once::<u32>(base + 32).unwrap_or(0),
            flat1_end_time: io.read_once::<u32>(base + 36).unwrap_or(0),
            task_cnt: io.read_once::<u32>(base + 40).unwrap_or(0),
            send_prepare_to_npu: io.read_once::<u32>(base + 44).unwrap_or(0),
            send_eval_to_npu: io.read_once::<u32>(base + 48).unwrap_or(0),
            invalid_cmd_cnt: io.read_once::<u32>(base + 52).unwrap_or(0),
            total_ran_time: lo | (hi << 32),
        }
    }

    /// Sends a 64-bit `es_dsp_h2d_msg` word pair `(d0, d1)` to this DSP core via Mailbox TX.
    pub(crate) fn send_h2d_msg(&self, d0: u32, d1: u32) -> core::result::Result<(), &'static str> {
        let mut locked = false;
        for _ in 0..64 {
            let _ = self.mbox_tx.write_once(MBOX_WR_LOCK, &MBOX_LOCK_BIT_U84);
            let cur_lock = self.mbox_tx.read_once::<u32>(MBOX_WR_LOCK).unwrap_or(0);
            let fifo = self
                .mbox_tx
                .read_once::<u32>(MBOX_FIFO_STATUS)
                .unwrap_or(MBOX_FIFO_FULL_BIT);
            if (cur_lock & MBOX_LOCK_BIT_U84) != 0 && (fifo & MBOX_FIFO_FULL_BIT) == 0 {
                locked = true;
                break;
            }
            for _ in 0..1_000 {
                core::hint::spin_loop();
            }
        }
        if !locked {
            return Err("dsp_mbox_tx_busy");
        }

        let _ = self.mbox_tx.write_once(MBOX_WR_DATA0, &d0);
        let _ = self
            .mbox_tx
            .write_once(MBOX_WR_DATA1, &(d1 | MBOX_WRITE_FIFO_BIT));
        let _ = self.mbox_tx.write_once(MBOX_INT_CTRL, &self.mbox_irq_bit);
        let _ = self.mbox_tx.write_once(MBOX_WR_LOCK, &0u32);
        Ok(())
    }

    /// Polls Mailbox RX for a completion message (`es_dsp_d2h_msg`) from this DSP core.
    pub(crate) fn try_recv_d2h_msg(&self) -> Option<D2hMsg> {
        let d0 = self.mbox_rx.read_once::<u32>(MBOX_RD_DATA0).unwrap_or(0);
        let d1 = self.mbox_rx.read_once::<u32>(MBOX_RD_DATA1).unwrap_or(0);
        if d1 == 0 {
            return None;
        }
        let _ = self.mbox_rx.write_once(MBOX_RD_DATA1, &0u32);
        Some(D2hMsg::from_words(d0, d1))
    }

    /// Maps a contiguous [`DmaBuf`] into this DSP core's 32-bit IOVA space (refcounted by `paddr`).
    pub(crate) fn map_dmabuf(&mut self, buf: &Arc<DmaBuf>) -> Result<u32> {
        let pa = buf
            .contiguous_paddr()
            .ok_or_else(|| errno!(EINVAL, "DSP requires physically contiguous DMA-BUF"))?;
        buf.prepare_for_device(
            WIN2030_SID_DSP_0 + self.core_id as u32,
            DmaAccess::ReadWrite,
            false,
        );
        if let Some(entry) = self.mapped_dmabufs.get_mut(&pa) {
            entry.refcount += 1;
            return Ok(entry.iova);
        }
        // Promote an existing live cached IO mapping if one already covers this buffer.
        if let Some(cached) = self.cached_io_dmabufs.remove(&pa) {
            let still_same = cached.size == buf.size()
                && cached
                    .weak
                    .upgrade()
                    .is_some_and(|arc| Arc::ptr_eq(&arc, buf));
            if still_same {
                let iova = cached.iova;
                self.mapped_dmabufs.insert(
                    pa,
                    DmaMapEntry {
                        iova,
                        size: cached.size,
                        refcount: 1,
                        _buf: Arc::clone(buf),
                    },
                );
                return Ok(iova);
            }
            self.domain.unmap_dynamic(cached.iova, cached.size);
        }
        // Reclaim any dead cached runtime IO mappings before allocating fresh IOVA space
        // so consecutive model loads cannot accumulate stale IOVA ranges.
        self.evict_dead_io_dmabufs();
        let iova = self
            .domain
            .map_dynamic(pa, buf.size(), PAGE_SIZE as u32, SmmuMemAttr::NormalNc)
            .map_err(|_| errno!(ENOMEM, "failed to map DMA-BUF into DSP SMMU"))?;
        self.mapped_dmabufs.insert(
            pa,
            DmaMapEntry {
                iova,
                size: buf.size(),
                refcount: 1,
                _buf: Arc::clone(buf),
            },
        );
        Ok(iova)
    }

    /// Reclaims cached runtime IO SMMU mappings whose owning [`DmaBuf`] was dropped.
    pub(crate) fn evict_dead_io_dmabufs(&mut self) {
        let dead: Vec<usize> = self
            .cached_io_dmabufs
            .iter()
            .filter_map(|(&pa, entry)| (entry.weak.strong_count() == 0).then_some(pa))
            .collect();
        for pa in dead {
            if let Some(entry) = self.cached_io_dmabufs.remove(&pa) {
                self.domain.unmap_dynamic(entry.iova, entry.size);
            }
        }
    }

    /// Maps (or reuses a cached SMMU mapping for) a per-frame runtime IO [`DmaBuf`]
    /// without per-frame page-table rebuilds or `TLBI_NH_ASID` churn.
    ///
    /// Safety against physical-address reuse: each cache entry stores a `Weak<DmaBuf>`
    /// and verifies `Arc::ptr_eq` on hit; dropped buffers are unmapped automatically.
    pub(crate) fn map_cached_io_dmabuf(&mut self, buf: &Arc<DmaBuf>) -> Result<u32> {
        let pa = buf
            .contiguous_paddr()
            .ok_or_else(|| errno!(EINVAL, "DSP requires physically contiguous IO DMA-BUF"))?;
        buf.prepare_for_device(
            WIN2030_SID_DSP_0 + self.core_id as u32,
            DmaAccess::ReadWrite,
            false,
        );
        if let Some(entry) = self.mapped_dmabufs.get(&pa) {
            return Ok(entry.iova);
        }
        self.io_cache_seq = self.io_cache_seq.wrapping_add(1);
        let seq = self.io_cache_seq;
        if let Some(entry) = self.cached_io_dmabufs.get_mut(&pa) {
            if entry.size == buf.size()
                && entry
                    .weak
                    .upgrade()
                    .is_some_and(|arc| Arc::ptr_eq(&arc, buf))
            {
                entry.last_used = seq;
                return Ok(entry.iova);
            }
            if let Some(stale) = self.cached_io_dmabufs.remove(&pa) {
                self.domain.unmap_dynamic(stale.iova, stale.size);
            }
        }

        // Sweep any dead entries, and enforce bounded cache size via LRU eviction.
        self.evict_dead_io_dmabufs();
        while self.cached_io_dmabufs.len() >= MAX_CACHED_IO_DMABUFS {
            let Some((&victim_pa, _)) = self
                .cached_io_dmabufs
                .iter()
                .min_by_key(|(_, e)| e.last_used)
            else {
                break;
            };
            if let Some(victim) = self.cached_io_dmabufs.remove(&victim_pa) {
                self.domain.unmap_dynamic(victim.iova, victim.size);
            }
        }
        let iova = self
            .domain
            .map_dynamic(pa, buf.size(), PAGE_SIZE as u32, SmmuMemAttr::NormalNc)
            .map_err(|_| errno!(ENOMEM, "failed to map cached IO DMA-BUF into DSP SMMU"))?;
        self.cached_io_dmabufs.insert(
            pa,
            CachedIoDmaEntry {
                iova,
                size: buf.size(),
                weak: Arc::downgrade(buf),
                last_used: seq,
            },
        );
        Ok(iova)
    }

    /// Decrements refcount and unmaps a previously mapped [`DmaBuf`] when it reaches zero.
    pub(crate) fn unmap_dmabuf(&mut self, paddr: usize) {
        let remove = if let Some(entry) = self.mapped_dmabufs.get_mut(&paddr) {
            entry.refcount = entry.refcount.saturating_sub(1);
            entry.refcount == 0
        } else {
            false
        };
        if remove && let Some(entry) = self.mapped_dmabufs.remove(&paddr) {
            self.domain.unmap_dynamic(entry.iova, entry.size);
        }
    }

    /// Allocates a contiguous uncached DMA buffer and maps it into this DSP core's
    /// 32-bit IOVA space (used for `es_dsp_flat1_desc` staging with zero L3 flush cost).
    pub(crate) fn alloc_mapped_buf(&mut self, size: usize) -> Result<DspMappedBuf> {
        self.evict_dead_io_dmabufs();
        let buf = alloc_contiguous_with_cache(size, true)?;
        let pa = buf
            .contiguous_paddr()
            .ok_or_else(|| errno!(EINVAL, "DSP flat1 buffer is not contiguous"))?;
        let iova = self
            .domain
            .map_dynamic(pa, buf.size(), PAGE_SIZE as u32, SmmuMemAttr::NormalNc)
            .map_err(|_| errno!(ENOMEM, "failed to map DSP flat1 buffer"))?;
        Ok(DspMappedBuf {
            buf,
            iova,
            core_id: self.core_id,
        })
    }

    fn unmap_ephemeral_buf(&mut self, iova: u32, size: usize) {
        self.domain.unmap_dynamic(iova, size);
    }

    /// Loads (or retrieves from per-core cache) an Xtensa operator `.pkg.lib`, maps its
    /// relocated code segment at a 2 MiB-aligned IOVA, and notifies DSP to invalidate I-cache.
    pub(crate) fn load_operator(
        &mut self,
        op_dir: Option<&str>,
        op_name: &str,
    ) -> Result<Arc<LoadedDspOp>> {
        if let Some(cached) = self.loaded_ops.get(op_name) {
            return Ok(Arc::clone(cached));
        }

        let dir = op_dir.unwrap_or(DSP_OP_LIB_DIR);
        let raw = read_operator_file(dir, op_name)
            .map_err(|_| errno!(ENOENT, "DSP operator package not found"))?;
        let parsed = parse_operator_lib(raw)
            .map_err(|_| errno!(EINVAL, "failed to parse Xtensa DSP operator package"))?;

        self.evict_dead_io_dmabufs();
        let seg_size = parsed.shared_seg_size;
        let code_buf = alloc_contiguous(seg_size)?;
        let code_pa = code_buf
            .contiguous_paddr()
            .ok_or_else(|| errno!(EINVAL, "DSP code buffer is not contiguous"))?;
        let iova_base = self
            .domain
            .map_dynamic(
                code_pa,
                code_buf.size(),
                DSP_2M_SIZE as u32,
                SmmuMemAttr::NormalNc,
            )
            .map_err(|_| errno!(ENOMEM, "failed to map DSP operator code segment"))?;

        let relocated = match parsed.relocate_at(iova_base) {
            Ok(rel) => rel,
            Err(reason) => {
                self.domain.unmap_dynamic(iova_base, code_buf.size());
                ostd::info!(
                    "ASTERINAS_DSP_OP_ERR core={} op={} reason={}",
                    self.core_id,
                    op_name,
                    reason
                );
                return Err(errno!(EINVAL, "failed to relocate Xtensa DSP operator"));
            }
        };

        if let Err(err) = code_buf.write_bytes(0, &relocated.code_image) {
            self.domain.unmap_dynamic(iova_base, code_buf.size());
            return Err(err.into());
        }
        code_buf.flush_cache();

        let (d0, d1) = pack_h2d_invalid_icache(iova_base, seg_size);
        let _ = self.send_h2d_msg(d0, d1);

        let loaded = Arc::new(LoadedDspOp {
            funcs: relocated.funcs,
            _code_buf: code_buf,
        });
        self.loaded_ops
            .insert(String::from(op_name), Arc::clone(&loaded));

        ostd::info!(
            "ASTERINAS_DSP_OP_LOADED core={} op={} iova={:#x} size={:#x} prepare={:#x} eval={:#x}",
            self.core_id,
            op_name,
            iova_base,
            seg_size,
            loaded.funcs.prepare_fn,
            loaded.funcs.eval_fn,
        );
        Ok(loaded)
    }

    /// Submits a standalone `FLAT1` operator request directly from host U84 to this DSP core
    /// and waits for its `es_dsp_d2h_msg` completion.
    pub(crate) fn submit_flat1_sync(
        &mut self,
        flat1_iova: u32,
        sync_cache: bool,
        allow_eval: bool,
        poll_mode: bool,
        op_idx: u32,
    ) -> Result<D2hMsg> {
        // Drain any stale RX entries before submitting a host-driven task.
        while self.try_recv_d2h_msg().is_some() {}

        let (d0, d1) = pack_h2d_flat1(flat1_iova, sync_cache, allow_eval, poll_mode, op_idx);
        self.send_h2d_msg(d0, d1)
            .map_err(|_| errno!(EBUSY, "DSP mailbox tx busy"))?;

        for _ in 0..3_000_000u32 {
            if let Some(msg) = self.try_recv_d2h_msg() {
                return Ok(msg);
            }
            core::hint::spin_loop();
        }

        let fw_st = self.read_fw_state();
        let smmu_evts = smmu0().map(|s| s.lock().drain_eventq()).unwrap_or(0);
        ostd::info!(
            "ASTERINAS_DSP_TASK_TIMEOUT core={} flat1={:#x} fw_state=({},{},{},{}) exc={:#x} pc={:#x} smmu_evts={}",
            self.core_id,
            flat1_iova,
            fw_st.fw_state,
            fw_st.npu_task_state,
            fw_st.dsp_task_state,
            fw_st.func_state,
            fw_st.exccause,
            fw_st.pc,
            smmu_evts,
        );
        Err(errno!(ETIMEDOUT, "DSP hardware task timed out"))
    }
}

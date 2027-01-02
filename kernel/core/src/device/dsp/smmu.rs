// SPDX-License-Identifier: MPL-2.0

//! Safe Rust ARM SMMUv3 (`arm,smmu-v3` @ `0x50c0_0000`) & ARMv8 4 KiB Stage-1
//! LPAE page-table manager for ESWIN EIC7700X Vision DSP cores.
//!
//! Design invariant (bypass-safe coexistence):
//! - Every StreamID `0..num_stes` starts as a valid **Bypass STE** (`CFG=4`)
//!   and `GBPA.ABORT=0`, so all pre-existing DMA masters (NVMe, DWMAC, MMC,
//!   USB, PowerVR GPU, NPU) continue performing direct physical DMA untouched.
//! - Only the Vision DSP StreamIDs (`WIN2030_SID_DSP_0..3 = 18..=21`) are
//!   switched to Stage-1 32-bit LPAE translation (`IAS=32`, 3-level 4 KiB
//!   tables: L1=4 entries, L2=512 entries, L3=512 entries).
//! - Active TBUs (`TBU_RSTN_0..6`) are never asserted into reset after boot;
//!   only `TBU_RSTN_7` (DSP) and TCU resets are ensured deasserted.
//! - All SMMU control structures (STRTAB, CMDQ, EVTQ, CD, and LPAE tables) are
//!   allocated as uncached `DmaCoherent` frames so the non-coherent EIC7700X
//!   TCU table walker always observes CPU writes immediately.

use core::sync::atomic::{Ordering, fence};

use ostd::{
    arch::boot::DEVICE_TREE,
    io::IoMem,
    mm::{HasPaddr, VmIo, VmIoOnce, dma::DmaCoherent},
};
use spin::Once;

use crate::prelude::*;

// EIC7700X Die-0 SMMUv3, CRG, and SCU Syscon addresses.
const SMMU0_BASE: usize = 0x50c0_0000;
const SMMU0_PAGE1_BASE: usize = 0x50c1_0000;
const SMMU0_S_BASE: usize = 0x50c0_8000;
const SMMU_REG_SZ: usize = 0x1000;
const SMMU_S_REG_SZ: usize = 0x1800;

const CRG_TCU_ACLK_CTRL: usize = 0x5182_811c;
const CRG_TCU_CFG_CTRL: usize = 0x5182_8120;
const CRG_TCU_RST_CTRL: usize = 0x5182_8414;

const SYSCON_DYMN_CSR_BASE: usize = 0x5181_0000; // +0x00 EN, +0x04 GNT
const SYSCON_TBU7_PWR_REG: usize = 0x5181_03f8;
const SYSCON_SMMU_IRQ_CLR: usize = 0x5181_03fc;

// TCU reset bits (`eswin,eic7700-reset.h`).
const SW_TCU_AXI_RSTN: u32 = 1 << 0;
const SW_TCU_CFG_RSTN: u32 = 1 << 1;
const TBU_RSTN_7: u32 = 1 << 11; // TBU7 = DSP0..3

// Dynamic StreamID configuration handshake (`eswin-win2030-sid.c`).
const MCPU_SP0_DYMN_CSR_EN_BIT: u32 = 1 << 3;
const MCPU_SP0_DYMN_CSR_GNT_BIT: u32 = 1 << 3;

// DSP StreamIDs (`eswin-win2030-sid.h`).
pub(crate) const WIN2030_SID_DSP_0: u32 = 18;

// ARM SMMUv3 MMIO register offsets (`arm-smmu-v3.h`).
const ARM_SMMU_IDR0: usize = 0x00;
const ARM_SMMU_IDR1: usize = 0x04;
const ARM_SMMU_IDR5: usize = 0x14;
const ARM_SMMU_IIDR: usize = 0x18;
const ARM_SMMU_CR0: usize = 0x20;
const ARM_SMMU_CR0ACK: usize = 0x24;
const ARM_SMMU_CR1: usize = 0x28;
const ARM_SMMU_CR2: usize = 0x2c;
const ARM_SMMU_GBPA: usize = 0x44;
const ARM_SMMU_IRQ_CTRL: usize = 0x50;
const ARM_SMMU_IRQ_CTRLACK: usize = 0x54;
const ARM_SMMU_GERROR: usize = 0x60;
const ARM_SMMU_GERRORN: usize = 0x64;
const ARM_SMMU_STRTAB_BASE: usize = 0x80;
const ARM_SMMU_STRTAB_BASE_CFG: usize = 0x88;
const ARM_SMMU_CMDQ_BASE: usize = 0x90;
const ARM_SMMU_CMDQ_PROD: usize = 0x98;
const ARM_SMMU_CMDQ_CONS: usize = 0x9c;
const ARM_SMMU_EVTQ_BASE: usize = 0xa0;
const ARM_SMMU_EVTQ_PROD: usize = 0xa8;
const ARM_SMMU_EVTQ_CONS: usize = 0xac;

// ESWIN TCU microarchitectural register offsets relative to `SMMU0_S_BASE` (`0x50c0_8000`).
const ARM_SMMU_TCU_NODE_STATUS0_OFF: usize = 0x1400; // 0x9400 - 0x8000

// CR0 / CR1 / CR2 / GBPA bits.
const CR0_CMDQEN: u32 = 1 << 3;
const CR0_EVTQEN: u32 = 1 << 2;
const CR0_SMMUEN: u32 = 1 << 0;

const CR1_SH_ISH: u32 = 3;
const CR1_CACHE_WB: u32 = 1;
const CR2_PTM: u32 = 1 << 2;
const CR2_RECINVSID: u32 = 1 << 1;

const GBPA_UPDATE: u32 = 1 << 31;
const GBPA_ABORT: u32 = 1 << 20;

// Stream Table & Queue descriptor bits.
const STRTAB_BASE_RA: u64 = 1u64 << 62;
const STRTAB_BASE_ADDR_MASK: u64 = 0x000f_ffff_ffff_ffc0;
const Q_BASE_RWA: u64 = 1u64 << 62;
const Q_BASE_ADDR_MASK: u64 = 0x000f_ffff_ffff_ffe0;

// STE fields (64 bytes = 8 dwords per StreamID).
const STE_BYTES: usize = 64;
const STE0_V: u64 = 1u64 << 0;
const STE0_CFG_BYPASS: u64 = 4u64 << 1;
const STE0_CFG_S1_TRANS: u64 = 5u64 << 1;
const STE0_S1CTXPTR_MASK: u64 = 0x000f_ffff_ffff_ffc0;
const STE1_S1DSS_SSID0: u64 = 2;
const STE1_S1CIR_WBRA: u64 = 1u64 << 2;
const STE1_S1COR_WBRA: u64 = 1u64 << 4;
const STE1_S1CSH_ISH: u64 = 3u64 << 6;
const STE1_S1STALLD: u64 = 1u64 << 27;
const STE1_SHCFG_INCOMING: u64 = 1u64 << 44;

// Context Descriptor (CD) fields (64 bytes = 8 dwords).
const CD0_TCR_T0SZ_32: u64 = 32; // IAS = 32-bit (4 GiB)
const CD0_TCR_TG0_4K: u64 = 0 << 6;
const CD0_TCR_IRGN0_NC: u64 = 0 << 8;
const CD0_TCR_ORGN0_NC: u64 = 0 << 10;
const CD0_TCR_SH0_OSH: u64 = 2 << 12;
const CD0_TCR_EPD1: u64 = 1u64 << 30;
const CD0_V: u64 = 1u64 << 31;
const CD0_AA64: u64 = 1u64 << 41;
const CD0_R: u64 = 1u64 << 45;
const CD0_A: u64 = 1u64 << 46;
const CD0_ASET: u64 = 1u64 << 47;
const CD1_TTB0_MASK: u64 = 0x000f_ffff_ffff_fff0;

// ARM64 Stage-1 MAIR (matching `io-pgtable-arm.c`):
//   Attr 0: 0x44 Normal Non-Cacheable
//   Attr 1: 0xff Normal Write-Back Read/Write-Allocate
//   Attr 2: 0x04 Device-nGnRE
//   Attr 3: 0xf4 Normal Inner NC, Outer WB-RWA
const ARM_LPAE_MAIR: u64 = 0x0000_0000_f404_ff44;

// ARMv8 4 KiB LPAE PTE bits.
const PTE_TYPE_TABLE: u64 = 0x3;
const PTE_TYPE_PAGE: u64 = 0x3;
const PTE_ADDR_MASK: u64 = 0x0000_ffff_ffff_f000;
const PTE_AP_UNPRIV_RW: u64 = 1u64 << 6;
const PTE_SH_OS: u64 = 2u64 << 8;
const PTE_AF: u64 = 1u64 << 10;
const PTE_NG: u64 = 1u64 << 11;
const PTE_XN: u64 = 3u64 << 53;

// Command queue opcodes (`arm-smmu-v3.h`).
const CMDQ_OP_PREFETCH_CFG: u64 = 0x01;
const CMDQ_OP_CFGI_STE: u64 = 0x03;
const CMDQ_OP_CFGI_ALL: u64 = 0x04;
const CMDQ_OP_CFGI_CD_ALL: u64 = 0x06;
const CMDQ_OP_TLBI_NH_ASID: u64 = 0x11;
const CMDQ_OP_TLBI_NSNH_ALL: u64 = 0x30;
const CMDQ_OP_CMD_SYNC: u64 = 0x46;

// Dynamic 32-bit IOVA arena for DSP buffers, operators, and NPU tensors
// (matches `d0_dsp_subsys` `dma-ranges = <0x0 0x30000000 ... 0xce000000>`,
// stopping well below reserved firmware at `0xfe00_0000`).
const DSP_DYN_IOVA_START: u32 = 0x3000_0000;
const DSP_DYN_IOVA_END: u32 = 0xf800_0000;

/// Memory attribute for a Stage-1 SMMU mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SmmuMemAttr {
    /// Normal non-cacheable DRAM (executable for DSP code/firmware).
    NormalNc,
    /// Device-nGnRE MMIO (execute-never).
    DeviceMmio,
}

impl SmmuMemAttr {
    const fn leaf_flags(self) -> u64 {
        match self {
            Self::NormalNc => PTE_AP_UNPRIV_RW | PTE_SH_OS | PTE_AF | PTE_NG | PTE_TYPE_PAGE,
            Self::DeviceMmio => {
                (2u64 << 2)
                    | PTE_AP_UNPRIV_RW
                    | PTE_SH_OS
                    | PTE_AF
                    | PTE_NG
                    | PTE_XN
                    | PTE_TYPE_PAGE
            }
        }
    }
}

fn alloc_uncached_page() -> core::result::Result<DmaCoherent, &'static str> {
    let dma = DmaCoherent::alloc(1, false)
        .map_err(|_| "smmu_dma_alloc_failed")?
        .into_uncached()
        .map_err(|_| "smmu_dma_uncached_failed")?;
    let _ = dma.sync_to_device();
    Ok(dma)
}

fn write_dma_u64(dma: &DmaCoherent, byte_off: usize, val: u64) {
    let _ = dma.write_bytes(byte_off, &val.to_le_bytes());
}

fn read_dma_u64(dma: &DmaCoherent, byte_off: usize) -> u64 {
    let mut b = [0u8; 8];
    let _ = dma.read_bytes(byte_off, &mut b);
    u64::from_le_bytes(b)
}

fn flush_dma_page(dma: &DmaCoherent) {
    fence(Ordering::SeqCst);
    let _ = dma.sync_to_device();
}

fn write_u64_mmio(io: &IoMem, off: usize, val: u64) {
    let _ = io.write_once(off, &(val as u32));
    let _ = io.write_once(off + 4, &((val >> 32) as u32));
}

fn write_reg_sync(
    io: &IoMem,
    val: u32,
    reg_off: usize,
    ack_off: usize,
) -> core::result::Result<(), &'static str> {
    let _ = io.write_once(reg_off, &val);
    for _ in 0..200_000 {
        if io.read_once::<u32>(ack_off).unwrap_or(!val) == val {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err("smmu_reg_sync_timeout")
}

/// Global EIC7700X Die-0 ARM SMMUv3 controller.
pub(crate) struct SmmuController {
    base: IoMem,
    page1: IoMem,
    s_base: Option<IoMem>,
    irq_clr: Option<IoMem>,
    strtab: DmaCoherent,
    cmdq: DmaCoherent,
    evtq: DmaCoherent,
    num_stes: usize,
    cmdq_log2: u32,
    evtq_log2: u32,
    cmdq_prod: u32,
    evtq_cons: u32,
    oas_code: u64,
    has_stall: bool,
}

static SMMU0: Once<core::result::Result<Mutex<SmmuController>, &'static str>> = Once::new();
static SYSCON_HANDSHAKE_LOCK: Mutex<()> = Mutex::new(());
// `IoMem::acquire` does not recycle physical ranges on drop in OSTD, so shared
// Syscon MMIO apertures used across all 4 DSP cores must be acquired once.
static SYSCON_DYMN_CSR_IO: Once<core::result::Result<IoMem, &'static str>> = Once::new();
static SYSCON_TBU7_PWR_IO: Once<core::result::Result<IoMem, &'static str>> = Once::new();

/// Triggers `win2030_dynm_sid_enable(0)` so newly programmed DSP dynamic
/// StreamIDs take effect on the EIC7700X interconnect.
pub(crate) fn win2030_dynm_sid_enable() -> core::result::Result<(), &'static str> {
    let _guard = SYSCON_HANDSHAKE_LOCK.lock();
    let io = SYSCON_DYMN_CSR_IO
        .call_once(|| {
            IoMem::acquire(SYSCON_DYMN_CSR_BASE..SYSCON_DYMN_CSR_BASE + 8)
                .map_err(|_| "syscon_dymn_csr_unavailable")
        })
        .as_ref()
        .map_err(|e| *e)?;
    let en = io.read_once::<u32>(0).unwrap_or(0);
    let _ = io.write_once(0, &(en | MCPU_SP0_DYMN_CSR_EN_BIT));

    let mut granted = false;
    for _ in 0..500_000 {
        if (io.read_once::<u32>(4).unwrap_or(0) & MCPU_SP0_DYMN_CSR_GNT_BIT) != 0 {
            granted = true;
            break;
        }
        core::hint::spin_loop();
    }

    let en2 = io.read_once::<u32>(0).unwrap_or(0);
    let _ = io.write_once(0, &(en2 & !MCPU_SP0_DYMN_CSR_EN_BIT));
    if !granted {
        return Err("syscon_dymn_sid_gnt_timeout");
    }
    Ok(())
}

/// Powers up or down the dedicated SMMU TBU7 slice for DSP core `0..4`
/// (`eswin-win2030-sid.c`: `SYSCON + 0x3f8`).
pub(crate) fn win2030_tbu_power_dsp(
    core_id: usize,
    power_up: bool,
) -> core::result::Result<(), &'static str> {
    if core_id >= 4 {
        return Err("dsp_tbu_bad_core");
    }
    let qreqn_bit: u32 = 1u32 << (7 + core_id * 8);
    let qacceptn_bit: u32 = 1u32 << (6 + core_id * 8);
    let _guard = SYSCON_HANDSHAKE_LOCK.lock();
    let io = SYSCON_TBU7_PWR_IO
        .call_once(|| {
            IoMem::acquire(SYSCON_TBU7_PWR_REG..SYSCON_TBU7_PWR_REG + 4)
                .map_err(|_| "syscon_tbu7_unavailable")
        })
        .as_ref()
        .map_err(|e| *e)?;
    let cur = io.read_once::<u32>(0).unwrap_or(0);
    if power_up {
        let _ = io.write_once(0, &(cur | qreqn_bit));
    } else {
        let _ = io.write_once(0, &(cur & !qreqn_bit));
        for _ in 0..200_000 {
            if (io.read_once::<u32>(0).unwrap_or(0) & qacceptn_bit) == 0 {
                break;
            }
            core::hint::spin_loop();
        }
    }
    Ok(())
}

fn ensure_tcu_clocks_and_resets() {
    // Enable TCU ACLK and CFG clocks without disturbing existing dividers.
    if let Ok(clk) = IoMem::acquire(CRG_TCU_ACLK_CTRL..CRG_TCU_CFG_CTRL + 4) {
        let aclk = clk.read_once::<u32>(0).unwrap_or(0);
        let cfg = clk.read_once::<u32>(4).unwrap_or(0);
        let _ = clk.write_once(0, &(aclk | (1 << 31)));
        let _ = clk.write_once(4, &(cfg | (1 << 31)));
    }

    // Never assert reset on active TBUs (0..6). Only deassert TCU CFG/AXI and TBU7 (DSP)
    // in the exact EIC7700 order (`CFG -> AXI -> TBU`) if any of them are currently held low.
    if let Ok(rst) = IoMem::acquire(CRG_TCU_RST_CTRL..CRG_TCU_RST_CTRL + 4) {
        let mut cur = rst.read_once::<u32>(0).unwrap_or(0);
        if (cur & SW_TCU_CFG_RSTN) == 0 {
            cur |= SW_TCU_CFG_RSTN;
            let _ = rst.write_once(0, &cur);
            for _ in 0..2_000 {
                core::hint::spin_loop();
            }
        }
        if (cur & SW_TCU_AXI_RSTN) == 0 {
            cur |= SW_TCU_AXI_RSTN;
            let _ = rst.write_once(0, &cur);
            for _ in 0..2_000 {
                core::hint::spin_loop();
            }
        }
        if (cur & TBU_RSTN_7) == 0 {
            cur |= TBU_RSTN_7;
            let _ = rst.write_once(0, &cur);
            for _ in 0..2_000 {
                core::hint::spin_loop();
            }
        }
    }
}

fn init_smmu0_once() -> core::result::Result<Mutex<SmmuController>, &'static str> {
    let tree = DEVICE_TREE.get().ok_or("smmu0_no_fdt")?;
    if tree.find_compatible(&["arm,smmu-v3"]).is_none()
        || tree
            .find_compatible(&["eswin,win2030-scu-sys-con"])
            .is_none()
    {
        return Err("smmu0_not_in_fdt");
    }

    ensure_tcu_clocks_and_resets();

    let base = IoMem::acquire(SMMU0_BASE..SMMU0_BASE + SMMU_REG_SZ)
        .map_err(|_| "smmu0_base_unavailable")?;
    let page1 = IoMem::acquire(SMMU0_PAGE1_BASE..SMMU0_PAGE1_BASE + SMMU_REG_SZ)
        .map_err(|_| "smmu0_page1_unavailable")?;
    let s_base = IoMem::acquire(SMMU0_S_BASE..SMMU0_S_BASE + SMMU_S_REG_SZ).ok();
    let irq_clr = IoMem::acquire(SYSCON_SMMU_IRQ_CLR..SYSCON_SMMU_IRQ_CLR + 4).ok();

    let idr0 = base.read_once::<u32>(ARM_SMMU_IDR0).unwrap_or(0);
    let idr1 = base.read_once::<u32>(ARM_SMMU_IDR1).unwrap_or(0);
    let idr5 = base.read_once::<u32>(ARM_SMMU_IDR5).unwrap_or(0);
    let iidr = base.read_once::<u32>(ARM_SMMU_IIDR).unwrap_or(0);

    // Verify Stage-1 + 4 KiB granule support.
    if (idr0 & (1 << 1)) == 0 || (idr5 & (1 << 4)) == 0 {
        return Err("smmu0_missing_s1_4k");
    }

    let sidsize = (idr1 & 0x3f).clamp(5, 6);
    let num_stes = 1usize << sidsize;
    let cmdq_log2 = ((idr1 >> 21) & 0x1f).min(8); // up to 256 * 16B = 4 KiB
    let evtq_log2 = ((idr1 >> 16) & 0x1f).min(7); // up to 128 * 32B = 4 KiB
    let oas_code = (idr5 & 0x7) as u64;
    let stall_model = (idr0 >> 24) & 0x3;
    let has_stall = stall_model != 1;

    // Ensure GBPA allows bypass (ABORT = 0) before touching CR0.
    let gbpa = base.read_once::<u32>(ARM_SMMU_GBPA).unwrap_or(0);
    let new_gbpa = (gbpa & !GBPA_ABORT) | GBPA_UPDATE;
    let _ = base.write_once(ARM_SMMU_GBPA, &new_gbpa);
    for _ in 0..100_000 {
        if (base.read_once::<u32>(ARM_SMMU_GBPA).unwrap_or(0) & GBPA_UPDATE) == 0 {
            break;
        }
        core::hint::spin_loop();
    }

    // Disable SMMU and queues cleanly before programming bases.
    write_reg_sync(&base, 0, ARM_SMMU_CR0, ARM_SMMU_CR0ACK)?;
    let _ = write_reg_sync(&base, 0, ARM_SMMU_IRQ_CTRL, ARM_SMMU_IRQ_CTRLACK);

    // Allocate 1 uncached 4 KiB page each for linear STRTAB, CMDQ, and EVTQ.
    let strtab = alloc_uncached_page()?;
    let cmdq = alloc_uncached_page()?;
    let evtq = alloc_uncached_page()?;

    // Pre-populate ALL STEs as Valid + Bypass so non-DSP devices stay untouched!
    for sid in 0..num_stes {
        let off = sid * STE_BYTES;
        write_dma_u64(&strtab, off, STE0_V | STE0_CFG_BYPASS);
        write_dma_u64(&strtab, off + 8, STE1_SHCFG_INCOMING);
        for dw in 2..8 {
            write_dma_u64(&strtab, off + dw * 8, 0);
        }
    }
    flush_dma_page(&strtab);

    // Program CR1 (matching `arm_smmu_device_reset`) and CR2.
    let cr1 = (CR1_SH_ISH << 10)
        | (CR1_CACHE_WB << 8)
        | (CR1_CACHE_WB << 6)
        | (CR1_SH_ISH << 4)
        | (CR1_CACHE_WB << 2)
        | CR1_CACHE_WB;
    let _ = base.write_once(ARM_SMMU_CR1, &cr1);
    let _ = base.write_once(ARM_SMMU_CR2, &(CR2_PTM | CR2_RECINVSID));

    // Program linear Stream Table base & config.
    let strtab_base = ((strtab.paddr() as u64) & STRTAB_BASE_ADDR_MASK) | STRTAB_BASE_RA;
    write_u64_mmio(&base, ARM_SMMU_STRTAB_BASE, strtab_base);
    let _ = base.write_once(ARM_SMMU_STRTAB_BASE_CFG, &sidsize);

    // Program Command Queue base & indices, then enable CMDQ.
    let cmdq_base = ((cmdq.paddr() as u64) & Q_BASE_ADDR_MASK) | Q_BASE_RWA | (cmdq_log2 as u64);
    write_u64_mmio(&base, ARM_SMMU_CMDQ_BASE, cmdq_base);
    let _ = base.write_once(ARM_SMMU_CMDQ_PROD, &0u32);
    let _ = base.write_once(ARM_SMMU_CMDQ_CONS, &0u32);

    let mut enables = CR0_CMDQEN;
    write_reg_sync(&base, enables, ARM_SMMU_CR0, ARM_SMMU_CR0ACK)?;

    let mut ctrl = SmmuController {
        base,
        page1,
        s_base,
        irq_clr,
        strtab,
        cmdq,
        evtq,
        num_stes,
        cmdq_log2,
        evtq_log2,
        cmdq_prod: 0,
        evtq_cons: 0,
        oas_code,
        has_stall,
    };

    // Invalidate all cached STEs and TLB entries before turning SMMUEN on.
    ctrl.issue_cmd_sync(CMDQ_OP_CFGI_ALL, 31u64)?;
    ctrl.issue_cmd_sync(CMDQ_OP_TLBI_NSNH_ALL, 0)?;

    // Program Event Queue base & indices, then enable EVTQ.
    let evtq_base =
        ((ctrl.evtq.paddr() as u64) & Q_BASE_ADDR_MASK) | Q_BASE_RWA | (evtq_log2 as u64);
    write_u64_mmio(&ctrl.base, ARM_SMMU_EVTQ_BASE, evtq_base);
    let _ = ctrl.page1.write_once(ARM_SMMU_EVTQ_PROD, &0u32);
    let _ = ctrl.page1.write_once(ARM_SMMU_EVTQ_CONS, &0u32);

    enables |= CR0_EVTQEN;
    write_reg_sync(&ctrl.base, enables, ARM_SMMU_CR0, ARM_SMMU_CR0ACK)?;

    // Enable SMMU translation (all STEs default to Bypass except configured DSP SIDs).
    enables |= CR0_SMMUEN;
    write_reg_sync(&ctrl.base, enables, ARM_SMMU_CR0, ARM_SMMU_CR0ACK)?;

    ostd::info!(
        "ASTERINAS_SMMU0 status=ready iidr={:#x} idr0={:#x} idr1={:#x} idr5={:#x} stes={} cmdq={} evtq={} oas={} cr0={:#x}",
        iidr,
        idr0,
        idr1,
        idr5,
        num_stes,
        1u32 << cmdq_log2,
        1u32 << evtq_log2,
        oas_code,
        ctrl.base.read_once::<u32>(ARM_SMMU_CR0).unwrap_or(0),
    );

    Ok(Mutex::new(ctrl))
}

pub(crate) fn smmu0() -> core::result::Result<&'static Mutex<SmmuController>, &'static str> {
    SMMU0.call_once(init_smmu0_once).as_ref().map_err(|e| *e)
}

impl SmmuController {
    fn queue_wrap_mask(log2: u32) -> u32 {
        (1u32 << (log2 + 1)) - 1
    }

    fn queue_idx_mask(log2: u32) -> u32 {
        (1u32 << log2) - 1
    }

    fn push_cmd(&mut self, cmd0: u64, cmd1: u64) -> core::result::Result<(), &'static str> {
        let wrap_mask = Self::queue_wrap_mask(self.cmdq_log2);
        let idx_mask = Self::queue_idx_mask(self.cmdq_log2);
        let idx = (self.cmdq_prod & idx_mask) as usize;
        let byte_off = idx * 16;
        write_dma_u64(&self.cmdq, byte_off, cmd0);
        write_dma_u64(&self.cmdq, byte_off + 8, cmd1);
        flush_dma_page(&self.cmdq);

        self.cmdq_prod = (self.cmdq_prod.wrapping_add(1)) & wrap_mask;
        let _ = self.base.write_once(ARM_SMMU_CMDQ_PROD, &self.cmdq_prod);
        Ok(())
    }

    /// Enqueues a single SMMU command followed by `CMD_SYNC` (SIG_NONE) and polls
    /// until `CMDQ_CONS` catches up.
    pub(crate) fn issue_cmd_sync(
        &mut self,
        cmd0: u64,
        cmd1: u64,
    ) -> core::result::Result<(), &'static str> {
        self.push_cmd(cmd0, cmd1)?;
        // CMD_SYNC with CS=0 (SIG_NONE): full barrier, advances CONS without IRQ/SEV.
        self.push_cmd(CMDQ_OP_CMD_SYNC, 0)?;

        let wrap_mask = Self::queue_wrap_mask(self.cmdq_log2);
        for _ in 0..500_000 {
            let cons = self.base.read_once::<u32>(ARM_SMMU_CMDQ_CONS).unwrap_or(0);
            let err = (cons >> 24) & 0x7f;
            if err != 0 {
                let gerr = self.base.read_once::<u32>(ARM_SMMU_GERROR).unwrap_or(0);
                let gerrn = self.base.read_once::<u32>(ARM_SMMU_GERRORN).unwrap_or(0);
                ostd::info!(
                    "ASTERINAS_SMMU0_CMDQ_ERR err={} prod={:#x} cons={:#x} gerr={:#x} gerrn={:#x}",
                    err,
                    self.cmdq_prod,
                    cons,
                    gerr,
                    gerrn
                );
                return Err("smmu_cmdq_error");
            }
            if (cons & wrap_mask) == self.cmdq_prod {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        let cons = self.base.read_once::<u32>(ARM_SMMU_CMDQ_CONS).unwrap_or(0);
        ostd::info!(
            "ASTERINAS_SMMU0_CMDQ_TIMEOUT prod={:#x} cons={:#x} tcu_status={:#x}",
            self.cmdq_prod,
            cons,
            self.tcu_node_status(),
        );
        Err("smmu_cmdq_sync_timeout")
    }

    pub(crate) fn oas_code(&self) -> u64 {
        self.oas_code
    }

    /// Reads the 14-bit EIC7700X TCU node status bitmap (`0x50c0_9400`).
    pub(crate) fn tcu_node_status(&self) -> u64 {
        let Some(ref s_base) = self.s_base else {
            return 0;
        };
        let mut mask = 0u64;
        for i in 0..16usize {
            let v = s_base
                .read_once::<u32>(ARM_SMMU_TCU_NODE_STATUS0_OFF + i * 4)
                .unwrap_or(0);
            mask |= ((v & 1) as u64) << i;
        }
        mask
    }

    /// Installs a Stage-1 Context Descriptor table pointer into the STE for `sid`.
    pub(crate) fn install_s1_ste(
        &mut self,
        sid: u32,
        cd_paddr: usize,
    ) -> core::result::Result<(), &'static str> {
        let idx = sid as usize;
        if idx >= self.num_stes {
            return Err("smmu_sid_out_of_range");
        }
        let off = idx * STE_BYTES;

        // First install STE[1] while old STE[0] (Bypass) is still live, then atomically
        // switch STE[0] to S1_TRANS and invalidate STE + CD cache.
        let mut ste1 = STE1_S1DSS_SSID0 | STE1_S1CIR_WBRA | STE1_S1COR_WBRA | STE1_S1CSH_ISH;
        if self.has_stall {
            ste1 |= STE1_S1STALLD;
        }
        write_dma_u64(&self.strtab, off + 8, ste1);
        for dw in 2..8 {
            write_dma_u64(&self.strtab, off + dw * 8, 0);
        }
        flush_dma_page(&self.strtab);

        let cfgi_ste0 = CMDQ_OP_CFGI_STE | ((sid as u64) << 32);
        self.issue_cmd_sync(cfgi_ste0, 1)?;

        let ste0 = STE0_V | STE0_CFG_S1_TRANS | ((cd_paddr as u64) & STE0_S1CTXPTR_MASK);
        write_dma_u64(&self.strtab, off, ste0);
        flush_dma_page(&self.strtab);

        self.issue_cmd_sync(cfgi_ste0, 1)?;
        self.issue_cmd_sync(CMDQ_OP_CFGI_CD_ALL | ((sid as u64) << 32), 0)?;
        let _ = self.push_cmd(CMDQ_OP_PREFETCH_CFG | ((sid as u64) << 32), 0);
        Ok(())
    }

    /// Invalidates all Stage-1 TLB entries tagged with `asid`.
    pub(crate) fn tlbi_asid(&mut self, asid: u16) -> core::result::Result<(), &'static str> {
        let cmd0 = CMDQ_OP_TLBI_NH_ASID | ((asid as u64) << 48);
        self.issue_cmd_sync(cmd0, 0)
    }

    /// Drains and logs any recorded SMMU Event Queue entries (translation/access faults).
    pub(crate) fn drain_eventq(&mut self) -> usize {
        let wrap_mask = Self::queue_wrap_mask(self.evtq_log2);
        let idx_mask = Self::queue_idx_mask(self.evtq_log2);
        let prod = self.page1.read_once::<u32>(ARM_SMMU_EVTQ_PROD).unwrap_or(0) & wrap_mask;
        let mut count = 0usize;

        while self.evtq_cons != prod && count < 32 {
            let idx = (self.evtq_cons & idx_mask) as usize;
            let byte_off = idx * 32;
            let e0 = read_dma_u64(&self.evtq, byte_off);
            let e1 = read_dma_u64(&self.evtq, byte_off + 8);
            let e2 = read_dma_u64(&self.evtq, byte_off + 16);
            let e3 = read_dma_u64(&self.evtq, byte_off + 24);
            let ev_id = (e0 & 0xff) as u8;
            let sid = (e0 >> 32) as u32;
            ostd::info!(
                "ASTERINAS_SMMU0_EVENT id={:#x} sid={} iova={:#x} flags={:#x} ipa={:#x}",
                ev_id,
                sid,
                e2,
                e1,
                e3
            );
            self.evtq_cons = self.evtq_cons.wrapping_add(1) & wrap_mask;
            count += 1;
        }
        if count > 0 {
            let _ = self.page1.write_once(ARM_SMMU_EVTQ_CONS, &self.evtq_cons);
            if let Some(ref clr) = self.irq_clr {
                let v = clr.read_once::<u32>(0).unwrap_or(0);
                let _ = clr.write_once(0, &(v | (1 << 9)));
            }
        }
        count
    }
}

/// Pure 32-bit IOVA free-list allocator with arbitrary power-of-two alignment
/// and automatic adjacent-range coalescing.
struct IovaAllocator {
    free_ranges: Vec<(u32, u32)>,
}

impl IovaAllocator {
    fn new(start: u32, end: u32) -> Self {
        Self {
            free_ranges: vec![(start, end.saturating_sub(start))],
        }
    }

    fn alloc(&mut self, size: u32, align: u32) -> core::result::Result<u32, &'static str> {
        let align = align.max(PAGE_SIZE as u32);
        if !align.is_power_of_two() || size == 0 {
            return Err("smmu_bad_iova_alloc");
        }
        let mask = align - 1;
        for idx in 0..self.free_ranges.len() {
            let (start, len) = self.free_ranges[idx];
            let Some(aligned_start) = start.checked_add(mask).map(|v| v & !mask) else {
                continue;
            };
            let pad = aligned_start.saturating_sub(start);
            if pad >= len || (len - pad) < size {
                continue;
            }
            let end = start + len;
            let alloc_end = aligned_start + size;
            self.free_ranges.remove(idx);
            let mut insert_at = idx;
            if aligned_start > start {
                self.free_ranges
                    .insert(insert_at, (start, aligned_start - start));
                insert_at += 1;
            }
            if alloc_end < end {
                self.free_ranges
                    .insert(insert_at, (alloc_end, end - alloc_end));
            }
            return Ok(aligned_start);
        }
        Err("smmu_iova_oom")
    }

    fn free(&mut self, start: u32, size: u32) {
        if size == 0 {
            return;
        }
        let pos = self.free_ranges.partition_point(|&(s, _)| s < start);
        self.free_ranges.insert(pos, (start, size));
        if pos + 1 < self.free_ranges.len() {
            let (s0, l0) = self.free_ranges[pos];
            let (s1, l1) = self.free_ranges[pos + 1];
            if s0.saturating_add(l0) == s1 {
                self.free_ranges[pos] = (s0, l0 + l1);
                self.free_ranges.remove(pos + 1);
            }
        }
        if pos > 0 {
            let (s0, l0) = self.free_ranges[pos - 1];
            let (s1, l1) = self.free_ranges[pos];
            if s0.saturating_add(l0) == s1 {
                self.free_ranges[pos - 1] = (s0, l0 + l1);
                self.free_ranges.remove(pos);
            }
        }
    }
}

/// Per-DSP-core 32-bit Stage-1 ARMv8 4 KiB LPAE address space (`IAS=32`).
pub(crate) struct SmmuDomain {
    asid: u16,
    cd_page: DmaCoherent,
    l1_table: DmaCoherent,
    l2_tables: BTreeMap<usize, DmaCoherent>,
    l3_tables: BTreeMap<(usize, usize), DmaCoherent>,
    iova_alloc: IovaAllocator,
}

impl SmmuDomain {
    /// Creates a new Stage-1 domain, installs its Context Descriptor and STE on `SMMU0`.
    pub(crate) fn new(sid: u32, asid: u16) -> core::result::Result<Self, &'static str> {
        let smmu_lock = smmu0()?;
        let mut smmu = smmu_lock.lock();

        let cd_page = alloc_uncached_page()?;
        let l1_table = alloc_uncached_page()?;

        let tcr = CD0_TCR_T0SZ_32
            | CD0_TCR_TG0_4K
            | CD0_TCR_IRGN0_NC
            | CD0_TCR_ORGN0_NC
            | CD0_TCR_SH0_OSH
            | CD0_TCR_EPD1
            | ((smmu.oas_code() & 0x7) << 32)
            | CD0_AA64;

        let cd0 = tcr | CD0_R | CD0_A | CD0_ASET | ((asid as u64) << 48) | CD0_V;
        let cd1 = (l1_table.paddr() as u64) & CD1_TTB0_MASK;

        write_dma_u64(&cd_page, 0, cd0);
        write_dma_u64(&cd_page, 8, cd1);
        write_dma_u64(&cd_page, 16, 0);
        write_dma_u64(&cd_page, 24, ARM_LPAE_MAIR);
        flush_dma_page(&cd_page);

        smmu.install_s1_ste(sid, cd_page.paddr())?;
        smmu.tlbi_asid(asid)?;

        Ok(Self {
            asid,
            cd_page,
            l1_table,
            l2_tables: BTreeMap::new(),
            l3_tables: BTreeMap::new(),
            iova_alloc: IovaAllocator::new(DSP_DYN_IOVA_START, DSP_DYN_IOVA_END),
        })
    }

    fn ensure_l2(&mut self, l1_idx: usize) -> core::result::Result<(), &'static str> {
        if self.l2_tables.contains_key(&l1_idx) {
            return Ok(());
        }
        let l2 = alloc_uncached_page()?;
        let desc = ((l2.paddr() as u64) & PTE_ADDR_MASK) | PTE_TYPE_TABLE;
        write_dma_u64(&self.l1_table, l1_idx * 8, desc);
        flush_dma_page(&self.l1_table);
        self.l2_tables.insert(l1_idx, l2);
        Ok(())
    }

    fn ensure_l3(
        &mut self,
        l1_idx: usize,
        l2_idx: usize,
    ) -> core::result::Result<(), &'static str> {
        self.ensure_l2(l1_idx)?;
        if self.l3_tables.contains_key(&(l1_idx, l2_idx)) {
            return Ok(());
        }
        let l3 = alloc_uncached_page()?;
        let desc = ((l3.paddr() as u64) & PTE_ADDR_MASK) | PTE_TYPE_TABLE;
        let l2 = self.l2_tables.get(&l1_idx).ok_or("smmu_missing_l2")?;
        write_dma_u64(l2, l2_idx * 8, desc);
        flush_dma_page(l2);
        self.l3_tables.insert((l1_idx, l2_idx), l3);
        Ok(())
    }

    /// Maps a page-aligned physical range `[paddr..paddr+size)` at fixed 32-bit `iova`.
    pub(crate) fn map_fixed(
        &mut self,
        iova: u32,
        paddr: usize,
        size: usize,
        attr: SmmuMemAttr,
    ) -> core::result::Result<(), &'static str> {
        if (iova as usize) & (PAGE_SIZE - 1) != 0
            || paddr & (PAGE_SIZE - 1) != 0
            || size == 0
            || size & (PAGE_SIZE - 1) != 0
        {
            return Err("smmu_unaligned_map");
        }
        let flags = attr.leaf_flags();
        let num_pages = size / PAGE_SIZE;
        let mut touched_l3: Vec<(usize, usize)> = Vec::new();

        for page_i in 0..num_pages {
            let cur_iova = (iova as u64)
                .checked_add((page_i * PAGE_SIZE) as u64)
                .filter(|&v| v < (1u64 << 32))
                .ok_or("smmu_iova_overflow")?;
            let cur_pa = paddr
                .checked_add(page_i * PAGE_SIZE)
                .ok_or("smmu_paddr_overflow")?;

            let l1_idx = ((cur_iova >> 30) & 0x3) as usize;
            let l2_idx = ((cur_iova >> 21) & 0x1ff) as usize;
            let l3_idx = ((cur_iova >> 12) & 0x1ff) as usize;

            self.ensure_l3(l1_idx, l2_idx)?;
            let l3 = self
                .l3_tables
                .get(&(l1_idx, l2_idx))
                .ok_or("smmu_missing_l3")?;
            let pte = ((cur_pa as u64) & PTE_ADDR_MASK) | flags;
            write_dma_u64(l3, l3_idx * 8, pte);
            if touched_l3.last() != Some(&(l1_idx, l2_idx)) {
                touched_l3.push((l1_idx, l2_idx));
            }
        }

        for key in touched_l3 {
            if let Some(l3) = self.l3_tables.get(&key) {
                flush_dma_page(l3);
            }
        }

        let smmu_lock = smmu0()?;
        smmu_lock.lock().tlbi_asid(self.asid)?;
        Ok(())
    }

    /// Maps an arbitrary slice of 4 KiB [`ostd::mm::UFrame`] pages contiguously
    /// in 32-bit IOVA space starting at `iova`, flushing touched L3 tables and
    /// issuing a single batched `TLBI_NH_ASID`.
    pub(crate) fn map_frames_batch(
        &mut self,
        iova: u32,
        frames: &[ostd::mm::UFrame],
        attr: SmmuMemAttr,
    ) -> core::result::Result<(), &'static str> {
        if (iova as usize) & (PAGE_SIZE - 1) != 0 || frames.is_empty() {
            return Err("smmu_unaligned_map");
        }
        let flags = attr.leaf_flags();
        let mut touched_l3: Vec<(usize, usize)> = Vec::new();

        for (page_i, frame) in frames.iter().enumerate() {
            let cur_iova = (iova as u64)
                .checked_add((page_i * PAGE_SIZE) as u64)
                .filter(|&v| v < (1u64 << 32))
                .ok_or("smmu_iova_overflow")?;
            let cur_pa = frame.paddr();

            let l1_idx = ((cur_iova >> 30) & 0x3) as usize;
            let l2_idx = ((cur_iova >> 21) & 0x1ff) as usize;
            let l3_idx = ((cur_iova >> 12) & 0x1ff) as usize;

            self.ensure_l3(l1_idx, l2_idx)?;
            let l3 = self
                .l3_tables
                .get(&(l1_idx, l2_idx))
                .ok_or("smmu_missing_l3")?;
            let pte = ((cur_pa as u64) & PTE_ADDR_MASK) | flags;
            write_dma_u64(l3, l3_idx * 8, pte);
            if touched_l3.last() != Some(&(l1_idx, l2_idx)) {
                touched_l3.push((l1_idx, l2_idx));
            }
        }

        for key in touched_l3 {
            if let Some(l3) = self.l3_tables.get(&key) {
                flush_dma_page(l3);
            }
        }

        let smmu_lock = smmu0()?;
        smmu_lock.lock().tlbi_asid(self.asid)?;
        Ok(())
    }

    /// Unmaps a page-aligned range `[iova..iova+size)` and invalidates TLBs.
    pub(crate) fn unmap_range(
        &mut self,
        iova: u32,
        size: usize,
    ) -> core::result::Result<(), &'static str> {
        if size == 0 || (iova as usize) & (PAGE_SIZE - 1) != 0 || size & (PAGE_SIZE - 1) != 0 {
            return Err("smmu_unaligned_unmap");
        }
        let num_pages = size / PAGE_SIZE;
        let mut touched_l3: Vec<(usize, usize)> = Vec::new();
        for page_i in 0..num_pages {
            let cur_iova = (iova as u64) + (page_i * PAGE_SIZE) as u64;
            if cur_iova >= (1u64 << 32) {
                break;
            }
            let l1_idx = ((cur_iova >> 30) & 0x3) as usize;
            let l2_idx = ((cur_iova >> 21) & 0x1ff) as usize;
            let l3_idx = ((cur_iova >> 12) & 0x1ff) as usize;
            if let Some(l3) = self.l3_tables.get(&(l1_idx, l2_idx)) {
                write_dma_u64(l3, l3_idx * 8, 0);
                if touched_l3.last() != Some(&(l1_idx, l2_idx)) {
                    touched_l3.push((l1_idx, l2_idx));
                }
            }
        }
        for key in touched_l3 {
            if let Some(l3) = self.l3_tables.get(&key) {
                flush_dma_page(l3);
            }
        }
        let smmu_lock = smmu0()?;
        smmu_lock.lock().tlbi_asid(self.asid)?;
        Ok(())
    }

    /// Dynamically allocates a 32-bit IOVA range and maps `[paddr..paddr+size)`.
    pub(crate) fn map_dynamic(
        &mut self,
        paddr: usize,
        size: usize,
        align: u32,
        attr: SmmuMemAttr,
    ) -> core::result::Result<u32, &'static str> {
        let aligned_size = size.div_ceil(PAGE_SIZE) * PAGE_SIZE;
        let size_u32 = u32::try_from(aligned_size).map_err(|_| "smmu_size_too_large")?;
        let iova = self.iova_alloc.alloc(size_u32, align)?;
        if let Err(err) = self.map_fixed(iova, paddr, aligned_size, attr) {
            self.iova_alloc.free(iova, size_u32);
            return Err(err);
        }
        Ok(iova)
    }

    /// Unmaps and frees a dynamically allocated 32-bit IOVA range.
    pub(crate) fn unmap_dynamic(&mut self, iova: u32, size: usize) {
        let aligned_size = size.div_ceil(PAGE_SIZE) * PAGE_SIZE;
        let _ = self.unmap_range(iova, aligned_size);
        if let Ok(size_u32) = u32::try_from(aligned_size) {
            self.iova_alloc.free(iova, size_u32);
        }
    }

    /// Keeps the CD page alive until the domain is dropped.
    pub(crate) fn cd_paddr(&self) -> usize {
        self.cd_page.paddr()
    }
}

/// [`aster_iommu::DmaDomain`] adapter exposing an EIC7700X ARM SMMUv3
/// Stage-1 domain through the hardware-agnostic multi-domain DMA contract.
pub(crate) struct SmmuV3DomainAdapter {
    id: aster_iommu::DomainId,
    name: &'static str,
    inner: Mutex<SmmuDomain>,
}

impl Debug for SmmuV3DomainAdapter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SmmuV3DomainAdapter")
            .field("id", &self.id)
            .field("name", &self.name)
            .finish()
    }
}

impl SmmuV3DomainAdapter {
    /// Wraps an initialized [`SmmuDomain`] as a unified [`aster_iommu::DmaDomain`].
    pub(crate) fn new(sid: u32, name: &'static str, domain: SmmuDomain) -> Self {
        Self {
            id: aster_iommu::DomainId(sid),
            name,
            inner: Mutex::new(domain),
        }
    }

    /// Maps an aligned contiguous operator code segment (e.g. 2 MiB-aligned
    /// relocated Xtensa `.pkg.lib`) into this SMMUv3 domain.
    pub(crate) fn map_aligned_code(
        &self,
        paddr: usize,
        size: usize,
        align: u32,
    ) -> core::result::Result<u32, &'static str> {
        self.inner
            .lock()
            .map_dynamic(paddr, size, align, SmmuMemAttr::NormalNc)
    }

    /// Unmaps a previously mapped aligned operator code segment.
    pub(crate) fn unmap_aligned_code(&self, iova: u32, size: usize) {
        self.inner.lock().unmap_dynamic(iova, size);
    }
}

impl aster_iommu::DmaDomain for SmmuV3DomainAdapter {
    fn id(&self) -> aster_iommu::DomainId {
        self.id
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn capabilities(&self) -> aster_iommu::DomainCapabilities {
        aster_iommu::DomainCapabilities {
            requires_contiguous: false,
            min_device_addr: 0,
            max_device_addr: u32::MAX as u64,
            is_cache_coherent: false,
            supports_scatter_gather: true,
        }
    }

    fn map_frames(
        &self,
        _buf_id: u64,
        frames: &[ostd::mm::UFrame],
        _access: aster_dmabuf::DmaAccess,
    ) -> core::result::Result<aster_iommu::DeviceAddrRange, aster_iommu::DmaDomainError> {
        let len = frames.len() * PAGE_SIZE;
        let size_u32 = u32::try_from(len).map_err(|_| aster_iommu::DmaDomainError::OutOfIova)?;
        let mut domain = self.inner.lock();
        let iova = domain
            .iova_alloc
            .alloc(size_u32, PAGE_SIZE as u32)
            .map_err(|_| aster_iommu::DmaDomainError::OutOfIova)?;
        if domain
            .map_frames_batch(iova, frames, SmmuMemAttr::NormalNc)
            .is_err()
        {
            let _ = domain.unmap_range(iova, len);
            domain.iova_alloc.free(iova, size_u32);
            return Err(aster_iommu::DmaDomainError::MappingFailed);
        }
        Ok(aster_iommu::DeviceAddrRange {
            iova: iova as u64,
            len,
        })
    }

    fn unmap_and_invalidate(&self, range: aster_iommu::DeviceAddrRange) {
        if let Ok(iova) = u32::try_from(range.iova) {
            self.inner.lock().unmap_dynamic(iova, range.len);
        }
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn iova_allocator_alignment_split_and_coalesce() {
        let mut alloc = IovaAllocator::new(0x3000_0000, 0x3060_0000);

        // Allocate one 4 KiB page at the beginning.
        let a = alloc.alloc(0x1000, 0x1000).unwrap();
        assert_eq!(a, 0x3000_0000);

        // Allocate a 2 MiB-aligned operator code segment; must skip past 0x3000_1000
        // and leave the leading gap [0x3000_1000, 0x3020_0000) intact.
        let b = alloc.alloc(0x20_0000, 0x20_0000).unwrap();
        assert_eq!(b, 0x3020_0000);
        assert_eq!(b & (0x20_0000 - 1), 0);

        // Allocate a 64 KiB buffer that fits inside the leading gap.
        let c = alloc.alloc(0x1_0000, 0x1_0000).unwrap();
        assert_eq!(c, 0x3001_0000);

        // Free in out-of-order sequence and verify full coalescing back to one range.
        alloc.free(b, 0x20_0000);
        alloc.free(a, 0x1000);
        alloc.free(c, 0x1_0000);
        assert_eq!(alloc.free_ranges, vec![(0x3000_0000, 0x60_0000)]);

        // Invalid alignment and OOM checks.
        assert!(alloc.alloc(0x1000, 0x3000).is_err());
        assert!(alloc.alloc(0x80_0000, 0x1000).is_err());
    }

    #[ktest]
    fn smmu_leaf_flags_exec_contract() {
        let dram = SmmuMemAttr::NormalNc.leaf_flags();
        let mmio = SmmuMemAttr::DeviceMmio.leaf_flags();

        // Both must be valid 4 KiB pages with AF and nG set.
        assert_eq!(dram & PTE_TYPE_PAGE, PTE_TYPE_PAGE);
        assert_eq!(dram & PTE_AF, PTE_AF);
        assert_eq!(mmio & PTE_TYPE_PAGE, PTE_TYPE_PAGE);
        assert_eq!(mmio & PTE_AF, PTE_AF);

        // Xtensa fetches firmware and operator instructions from DRAM (must be executable),
        // while MMIO mappings must be execute-never.
        assert_eq!(dram & PTE_XN, 0);
        assert_eq!(mmio & PTE_XN, PTE_XN);
    }
}

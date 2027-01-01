// SPDX-License-Identifier: MPL-2.0

//! EIC7700X SYSCRG clock & reset control for the Video Cluster (VC8000D + JDEC).
//!
//! Register offsets and bitfields are verified against RockOS 6.6
//! `drivers/clk/eswin/clk_eic7700.h`, `clk-eic7700.c`, and
//! `include/dt-bindings/reset/eswin,eic7700-reset.h`.

use ostd::{io::IoMem, mm::VmIoOnce};

const SYSCRG_BASE: usize = 0x5182_8000;

// Clock control window: 0x5182_81c4 .. 0x5182_81e0 (non-overlapping with GPU/NPU/HDMI)
const CLK_WIN_START: usize = SYSCRG_BASE + 0x1c4;
const CLK_WIN_END: usize = SYSCRG_BASE + 0x1e0;

const OFF_VC_ACLK_CTRL: usize = 0x00; // 0x1c4
const OFF_VCDEC_ROOTCLK_CTRL: usize = 0x04; // 0x1c8
const OFF_VC_CLKEN_CTRL: usize = 0x0c; // 0x1d0
const OFF_JD_CLK_CTRL: usize = 0x14; // 0x1d8
const OFF_VD_CLK_CTRL: usize = 0x18; // 0x1dc

// Reset control window: 0x5182_8458 .. 0x5182_8468 (non-overlapping with GPU/NPU)
const RST_WIN_START: usize = SYSCRG_BASE + 0x458;
const RST_WIN_END: usize = SYSCRG_BASE + 0x468;

const OFF_VC_RST_CTRL: usize = 0x00; // 0x458 (VC_RST_CTRL = 0x16)
const OFF_JD_RST_CTRL: usize = 0x04; // 0x45c (JD_RST_CTRL = 0x17)
const OFF_VD_RST_CTRL: usize = 0x0c; // 0x464 (VD_RST_CTRL = 0x19)

const GATE_EN_BIT: u32 = 1 << 31;

// VC_CLKEN_CTRL (0x1d0) gate bits
const VC_CLKEN_CFG: u32 = 1 << 0;
const VC_CLKEN_JD_PCLK: u32 = 1 << 1;
const VC_CLKEN_MON_PCLK: u32 = 1 << 3;
const VC_CLKEN_VD_PCLK: u32 = 1 << 4;
const VC_CLKEN_VDEC_MASK: u32 =
    VC_CLKEN_CFG | VC_CLKEN_JD_PCLK | VC_CLKEN_MON_PCLK | VC_CLKEN_VD_PCLK;

// Reset bits (active-low *_RSTN: 1 = deasserted / running, 0 = held in reset)
const SW_VC_CFG_RSTN: u32 = 1 << 0;
const SW_VC_AXI_RSTN: u32 = 1 << 1;
const SW_VC_MONCFG_RSTN: u32 = 1 << 2;
const VC_RST_DEASSERT_MASK: u32 = SW_VC_CFG_RSTN | SW_VC_AXI_RSTN | SW_VC_MONCFG_RSTN;

const SW_JD_CFG_RSTN: u32 = 1 << 0;
const SW_JD_AXI_RSTN: u32 = 1 << 1;
const JD_RST_MASK: u32 = SW_JD_CFG_RSTN | SW_JD_AXI_RSTN;

const SW_VD_CFG_RSTN: u32 = 1 << 0;
const SW_VD_AXI_RSTN: u32 = 1 << 1;
const VD_RST_MASK: u32 = SW_VD_CFG_RSTN | SW_VD_AXI_RSTN;

#[derive(Clone, Copy, Debug)]
pub(super) struct VpuCrgSnapshot {
    pub(super) vc_aclk: u32,
    pub(super) vcdec_root: u32,
    pub(super) vc_clken: u32,
    pub(super) jd_clk: u32,
    pub(super) vd_clk: u32,
    pub(super) vc_rst: u32,
    pub(super) jd_rst: u32,
    pub(super) vd_rst: u32,
}

pub(super) struct VpuCrg {
    clk_io: IoMem,
    rst_io: IoMem,
}

impl VpuCrg {
    pub(super) fn acquire() -> Result<Self, &'static str> {
        let clk_io = IoMem::acquire(CLK_WIN_START..CLK_WIN_END)
            .map_err(|_| "vpu_crg_clk_iomem_acquire_failed")?;
        let rst_io = IoMem::acquire(RST_WIN_START..RST_WIN_END)
            .map_err(|_| "vpu_crg_rst_iomem_acquire_failed")?;
        Ok(Self { clk_io, rst_io })
    }

    pub(super) fn snapshot(&self) -> Result<VpuCrgSnapshot, &'static str> {
        Ok(VpuCrgSnapshot {
            vc_aclk: self
                .clk_io
                .read_once::<u32>(OFF_VC_ACLK_CTRL)
                .map_err(|_| "vpu_crg_read_failed")?,
            vcdec_root: self
                .clk_io
                .read_once::<u32>(OFF_VCDEC_ROOTCLK_CTRL)
                .map_err(|_| "vpu_crg_read_failed")?,
            vc_clken: self
                .clk_io
                .read_once::<u32>(OFF_VC_CLKEN_CTRL)
                .map_err(|_| "vpu_crg_read_failed")?,
            jd_clk: self
                .clk_io
                .read_once::<u32>(OFF_JD_CLK_CTRL)
                .map_err(|_| "vpu_crg_read_failed")?,
            vd_clk: self
                .clk_io
                .read_once::<u32>(OFF_VD_CLK_CTRL)
                .map_err(|_| "vpu_crg_read_failed")?,
            vc_rst: self
                .rst_io
                .read_once::<u32>(OFF_VC_RST_CTRL)
                .map_err(|_| "vpu_crg_read_failed")?,
            jd_rst: self
                .rst_io
                .read_once::<u32>(OFF_JD_RST_CTRL)
                .map_err(|_| "vpu_crg_read_failed")?,
            vd_rst: self
                .rst_io
                .read_once::<u32>(OFF_VD_RST_CTRL)
                .map_err(|_| "vpu_crg_read_failed")?,
        })
    }

    /// Enables EIC7700X Video Cluster clocks (`VC_ACLK` = 1040 MHz from
    /// `SPLL2_FOUT1 / 2`, `VD_CLK` & `JD_CLK` = 693 MHz from `SPLL2_FOUT1 / 3`,
    /// plus `cfg_clk` / `vd_pclk` / `jd_pclk` / `mon_pclk`) and releases/pulses
    /// the VC, JD, and VD resets following RockOS `vdec_sys_clk_enable` +
    /// `vdec_sys_reset_release`.
    pub(super) fn power_up(&self) -> Result<(VpuCrgSnapshot, VpuCrgSnapshot), &'static str> {
        let before = self.snapshot()?;

        // 1. Select SPLL2_FOUT1 (2080 MHz) for vc_mux (VCDEC_ROOTCLK_CTRL bit 0 = 1).
        let vcdec_root = (before.vcdec_root & !1u32) | 1u32;
        self.clk_io
            .write_once(OFF_VCDEC_ROOTCLK_CTRL, &vcdec_root)
            .map_err(|_| "vpu_crg_write_failed")?;

        // 2. VC_ACLK: SPLL2_FOUT1 (bit 0 = 1), div /2 (bits[7:4] = 2 -> 1040 MHz), gate on.
        let vc_aclk = (before.vc_aclk & !0xf1u32) | (2u32 << 4) | 1u32 | GATE_EN_BIT;
        self.clk_io
            .write_once(OFF_VC_ACLK_CTRL, &vc_aclk)
            .map_err(|_| "vpu_crg_write_failed")?;

        // 3. JD_CLK & VD_CLK: div /3 from 2080 MHz (~693 MHz <= 800 MHz max), gate on.
        let jd_clk = (before.jd_clk & !0xf0u32) | (3u32 << 4) | GATE_EN_BIT;
        let vd_clk = (before.vd_clk & !0xf0u32) | (3u32 << 4) | GATE_EN_BIT;
        self.clk_io
            .write_once(OFF_JD_CLK_CTRL, &jd_clk)
            .map_err(|_| "vpu_crg_write_failed")?;
        self.clk_io
            .write_once(OFF_VD_CLK_CTRL, &vd_clk)
            .map_err(|_| "vpu_crg_write_failed")?;

        // 4. Enable APB / CFG / Monitor PCLKs in VC_CLKEN_CTRL.
        let vc_clken = before.vc_clken | VC_CLKEN_VDEC_MASK;
        self.clk_io
            .write_once(OFF_VC_CLKEN_CTRL, &vc_clken)
            .map_err(|_| "vpu_crg_write_failed")?;

        spin_delay(2000);

        // 5. Deassert VC cluster resets (CFG, AXI, MONCFG).
        let vc_rst = before.vc_rst | VC_RST_DEASSERT_MASK;
        self.rst_io
            .write_once(OFF_VC_RST_CTRL, &vc_rst)
            .map_err(|_| "vpu_crg_write_failed")?;
        spin_delay(2000);

        // 6. Pulse JD and VD CFG+AXI resets (assert low -> delay -> deassert high).
        let jd_rst_low = before.jd_rst & !JD_RST_MASK;
        let vd_rst_low = before.vd_rst & !VD_RST_MASK;
        self.rst_io
            .write_once(OFF_JD_RST_CTRL, &jd_rst_low)
            .map_err(|_| "vpu_crg_write_failed")?;
        self.rst_io
            .write_once(OFF_VD_RST_CTRL, &vd_rst_low)
            .map_err(|_| "vpu_crg_write_failed")?;
        spin_delay(4000);

        let jd_rst_high = before.jd_rst | JD_RST_MASK;
        let vd_rst_high = before.vd_rst | VD_RST_MASK;
        self.rst_io
            .write_once(OFF_JD_RST_CTRL, &jd_rst_high)
            .map_err(|_| "vpu_crg_write_failed")?;
        self.rst_io
            .write_once(OFF_VD_RST_CTRL, &vd_rst_high)
            .map_err(|_| "vpu_crg_write_failed")?;
        spin_delay(4000);

        let after = self.snapshot()?;
        Ok((before, after))
    }
}

#[inline]
fn spin_delay(iters: usize) {
    for _ in 0..iters {
        core::hint::spin_loop();
    }
}

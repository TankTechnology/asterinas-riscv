// SPDX-License-Identifier: MPL-2.0

//! Lock-protected EIC7700 / EIC7700X platform CRG clock/reset and FDT helpers.
//!
//! Only acquires SYSCRG register windows that are NOT owned by other drivers:
//! - `0x5182_81bc` (`VO_MCLK_CTRL`): `GATE_VO_I2S_MCLK` (bit 31)
//! - `0x5182_81ec` (`RTC_CLK_CTRL`): `GATE_CLK_RTC` (bit 1), `GATE_CLK_RTC_CFG` (bit 2)
//! - `0x5182_8200` (`LSP_CLK_EN0`): FAN PCLK (bit 0), PVT PCLK (bit 1), I2C0 PCLK (bit 7), TIMER/PWM PCLK (bit 25)
//! - `0x5182_820c` (`SYSCFG_CLK_CTRL`): live `clk_clk_sys_cfg` mux & divider
//! - `0x5182_8210` (`I2C0_CLK_CTRL`): `GATE_AON_I2C0_PCLK` (bit 31)
//! - `0x5182_8214` (`I2C1_CLK_CTRL`): `GATE_AON_I2C1_PCLK` (bit 31)
//! - `0x5182_8424` (`I2C_RST_CTRL`): `SW_I2C_RST_N_0` (bit 0)
//! - `0x5182_8428` (`FAN_RST_CTRL`): `SW_FAN_RST_N` (bit 0)
//! - `0x5182_842c` (`PVT_RST_CTRL`): `SW_PVT_RST_N_0` (bit 0), `SW_PVT_RST_N_1` (bit 1)
//! - `0x5182_843c` (`TIMER_RST_CTRL`): `SW_TIMER_RST_N` (bit 0)
//! - `0x5182_8488` (`VO_I2SRST_CTRL`): `SW_VO_I2S_RSTN` (bit 0), `SW_VO_I2S_PRSTN` (bit 1)
//! - `0x5182_8494` (`I2C1_RST_CTRL`): `SW_I2C1_PRSTN` (bit 0)
//! - `0x5182_8498` (`I2C0_RST_CTRL`): `SW_I2C0_PRSTN` (bit 0)
//! - `0x5182_84d0` (`RTC_RST_CTRL`): `SW_RTC_RSTN` (bit 0)
//!
//! `LSP_CLK_EN1` (`0x5182_8204`, shared with NPU/DSP mailboxes and PVT0/PVT1
//! sampling clocks) is delegated to `aster_core::eic7700_clk::enable_lsp_clk_en1`.

use core::hint::spin_loop;

use ostd::{
    arch::{boot::DEVICE_TREE, irq::InterruptSourceInFdt, read_tsc, tsc_freq},
    io::IoMem,
    mm::VmIoOnce,
    sync::Mutex,
};
use spin::Once;

const SYSCRG_BASE: usize = 0x5182_8000;
const REG_VO_MCLK_CTRL: usize = SYSCRG_BASE + 0x1bc;
const REG_RTC_CLK_CTRL: usize = SYSCRG_BASE + 0x1ec;
const REG_LSP_CLK_EN0: usize = SYSCRG_BASE + 0x200;
const REG_SYSCFG_CLK_CTRL: usize = SYSCRG_BASE + 0x20c;
const REG_AON_I2C0_CLK_CTRL: usize = SYSCRG_BASE + 0x210;
const REG_AON_I2C1_CLK_CTRL: usize = SYSCRG_BASE + 0x214;
const REG_I2C_RST_CTRL: usize = SYSCRG_BASE + 0x424;
const REG_FAN_RST_CTRL: usize = SYSCRG_BASE + 0x428;
const REG_PVT_RST_CTRL: usize = SYSCRG_BASE + 0x42c;
const REG_TIMER_RST_CTRL: usize = SYSCRG_BASE + 0x43c;
const REG_VO_I2SRST_CTRL: usize = SYSCRG_BASE + 0x488;
const REG_AON_I2C1_RST_CTRL: usize = SYSCRG_BASE + 0x494;
const REG_AON_I2C0_RST_CTRL: usize = SYSCRG_BASE + 0x498;
const REG_RTC_RST_CTRL: usize = SYSCRG_BASE + 0x4d0;

// `LSP_CLK_EN0` (`0x5182_8200`) gate bits (`clk-eic7700.c`)
pub(crate) const LSP_CLK_EN0_FAN_PCLK: u32 = 1 << 0;
pub(crate) const LSP_CLK_EN0_PVT_PCLK: u32 = 1 << 1;
pub(crate) const LSP_CLK_EN0_I2C0_PCLK: u32 = 1 << 7;
pub(crate) const LSP_CLK_EN0_I2C1_PCLK: u32 = 1 << 8;
pub(crate) const LSP_CLK_EN0_TIMER_PCLK: u32 = 1 << 25;

// `LSP_CLK_EN1` (`0x5182_8204`) gate bits (`clk-eic7700.c`)
pub(crate) const LSP_CLK_EN1_PVT0_CLK: u32 = 1 << 16;
pub(crate) const LSP_CLK_EN1_PVT1_CLK: u32 = 1 << 17;

// AON / RTC / VO gate bits (`clk-eic7700.c`)
const GATE_AON_I2C_PCLK: u32 = 1 << 31;
const GATE_RTC_CLKS: u32 = (1 << 1) | (1 << 2);
const GATE_VO_I2S_MCLK: u32 = 1 << 31;

// Active-low software reset bits (`eswin,eic7700-reset.h` & `reset-eswin.c`:
// 0 = assert reset, 1 = deassert reset).
pub(crate) const SW_I2C_RST_N_0: u32 = 1 << 0;
pub(crate) const SW_I2C_RST_N_1: u32 = 1 << 1;
pub(crate) const SW_FAN_RST_N: u32 = 1 << 0;
pub(crate) const SW_PVT_RST_N_0: u32 = 1 << 0;
pub(crate) const SW_PVT_RST_N_1: u32 = 1 << 1;
pub(crate) const SW_TIMER_RST_N: u32 = 1 << 0;
const SW_AON_I2C_PRSTN: u32 = 1 << 0;
const SW_RTC_RSTN: u32 = 1 << 0;
const SW_VO_I2S_ALL_RSTN: u32 = (1 << 0) | (1 << 1);

const SPLL0_FOUT3_HZ: u64 = 400_000_000;
const XTAL_24M_HZ: u64 = 24_000_000;
const DEFAULT_SYSCFG_CLK_HZ: u64 = 200_000_000;

/// Shared, lock-protected EIC7700X LSP/AON/VO clock and reset manager.
pub(crate) struct Eic7700Platform {
    vo_mclk_ctrl: Mutex<Option<IoMem>>,
    rtc_clk_ctrl: Mutex<Option<IoMem>>,
    lsp_clk_en0: Mutex<Option<IoMem>>,
    syscfg_clk_ctrl: Option<IoMem>,
    aon_i2c0_clk: Mutex<Option<IoMem>>,
    aon_i2c1_clk: Mutex<Option<IoMem>>,
    i2c_rst: Mutex<Option<IoMem>>,
    fan_rst: Mutex<Option<IoMem>>,
    pvt_rst: Mutex<Option<IoMem>>,
    timer_rst: Mutex<Option<IoMem>>,
    vo_i2s_rst: Mutex<Option<IoMem>>,
    aon_i2c0_rst: Mutex<Option<IoMem>>,
    aon_i2c1_rst: Mutex<Option<IoMem>>,
    rtc_rst: Mutex<Option<IoMem>>,
}

static PLATFORM: Once<Eic7700Platform> = Once::new();

/// Initializes and returns the singleton [`Eic7700Platform`] resource manager.
pub(crate) fn platform() -> &'static Eic7700Platform {
    PLATFORM.call_once(|| Eic7700Platform {
        vo_mclk_ctrl: Mutex::new(IoMem::acquire(REG_VO_MCLK_CTRL..REG_VO_MCLK_CTRL + 4).ok()),
        rtc_clk_ctrl: Mutex::new(IoMem::acquire(REG_RTC_CLK_CTRL..REG_RTC_CLK_CTRL + 4).ok()),
        lsp_clk_en0: Mutex::new(IoMem::acquire(REG_LSP_CLK_EN0..REG_LSP_CLK_EN0 + 4).ok()),
        syscfg_clk_ctrl: IoMem::acquire(REG_SYSCFG_CLK_CTRL..REG_SYSCFG_CLK_CTRL + 4).ok(),
        aon_i2c0_clk: Mutex::new(
            IoMem::acquire(REG_AON_I2C0_CLK_CTRL..REG_AON_I2C0_CLK_CTRL + 4).ok(),
        ),
        aon_i2c1_clk: Mutex::new(
            IoMem::acquire(REG_AON_I2C1_CLK_CTRL..REG_AON_I2C1_CLK_CTRL + 4).ok(),
        ),
        i2c_rst: Mutex::new(IoMem::acquire(REG_I2C_RST_CTRL..REG_I2C_RST_CTRL + 4).ok()),
        fan_rst: Mutex::new(IoMem::acquire(REG_FAN_RST_CTRL..REG_FAN_RST_CTRL + 4).ok()),
        pvt_rst: Mutex::new(IoMem::acquire(REG_PVT_RST_CTRL..REG_PVT_RST_CTRL + 4).ok()),
        timer_rst: Mutex::new(IoMem::acquire(REG_TIMER_RST_CTRL..REG_TIMER_RST_CTRL + 4).ok()),
        vo_i2s_rst: Mutex::new(IoMem::acquire(REG_VO_I2SRST_CTRL..REG_VO_I2SRST_CTRL + 4).ok()),
        aon_i2c0_rst: Mutex::new(
            IoMem::acquire(REG_AON_I2C0_RST_CTRL..REG_AON_I2C0_RST_CTRL + 4).ok(),
        ),
        aon_i2c1_rst: Mutex::new(
            IoMem::acquire(REG_AON_I2C1_RST_CTRL..REG_AON_I2C1_RST_CTRL + 4).ok(),
        ),
        rtc_rst: Mutex::new(IoMem::acquire(REG_RTC_RST_CTRL..REG_RTC_RST_CTRL + 4).ok()),
    })
}

impl Eic7700Platform {
    /// Sets clock-enable bits in `LSP_CLK_EN0` (`0x5182_8200`).
    pub(crate) fn enable_lsp_clk_en0(&self, mask: u32) -> bool {
        set_reg_bits(&self.lsp_clk_en0, mask)
    }

    /// Sets clock-enable bits in `LSP_CLK_EN1` (`0x5182_8204`) via the shared
    /// `clk` lock.
    pub(crate) fn enable_lsp_clk_en1(&self, mask: u32) -> bool {
        crate::clk::enable_lsp_clk_en1(mask)
    }

    /// Enables clock & deasserts reset for LSP `d0_i2c0` (`0x5095_0000`).
    pub(crate) fn enable_lsp_i2c0(&self) -> bool {
        let c = self.enable_lsp_clk_en0(LSP_CLK_EN0_I2C0_PCLK);
        let r = set_reg_bits(&self.i2c_rst, SW_I2C_RST_N_0);
        delay_us(10);
        c && r
    }

    /// Enables clock & deasserts reset for LSP `d0_i2c1` (`0x5096_0000`).
    pub(crate) fn enable_lsp_i2c1(&self) -> bool {
        let c = self.enable_lsp_clk_en0(LSP_CLK_EN0_I2C1_PCLK);
        let r = set_reg_bits(&self.i2c_rst, SW_I2C_RST_N_1);
        delay_us(10);
        c && r
    }

    /// Enables clock & deasserts reset for AON `d0_aon_i2c0` (`0x5183_0000`).
    pub(crate) fn enable_aon_i2c0(&self) -> bool {
        let c = set_reg_bits(&self.aon_i2c0_clk, GATE_AON_I2C_PCLK);
        let r = set_reg_bits(&self.aon_i2c0_rst, SW_AON_I2C_PRSTN);
        delay_us(10);
        c && r
    }

    /// Enables clock & deasserts reset for AON `d0_aon_i2c1` (`0x5183_8000`).
    pub(crate) fn enable_aon_i2c1(&self) -> bool {
        let c = set_reg_bits(&self.aon_i2c1_clk, GATE_AON_I2C_PCLK);
        let r = set_reg_bits(&self.aon_i2c1_rst, SW_AON_I2C_PRSTN);
        delay_us(10);
        c && r
    }

    /// Enables on-chip `die0_rtc` clocks and deasserts reset (never pulses reset
    /// so warm reboots preserve the counter).
    pub(crate) fn enable_die0_rtc(&self) -> bool {
        let c = set_reg_bits(&self.rtc_clk_ctrl, GATE_RTC_CLKS);
        let r = set_reg_bits(&self.rtc_rst, SW_RTC_RSTN);
        delay_us(10);
        c && r
    }

    /// Ensures `VO_I2S_MCLK` gate is enabled and `VO_I2S` resets are deasserted
    /// without disturbing running `i2s0` HDMI audio.
    pub(crate) fn enable_vo_i2s_clocks(&self) -> bool {
        let c = set_reg_bits(&self.vo_mclk_ctrl, GATE_VO_I2S_MCLK);
        let r = set_reg_bits(&self.vo_i2s_rst, SW_VO_I2S_ALL_RSTN);
        delay_us(10);
        c && r
    }

    /// Reads the live `clk_clk_sys_cfg` frequency in Hz from `SYSCFG_CLK_CTRL`
    /// (`0x5182_820c`), matching RockOS `clk-eic7700.c`.
    pub(crate) fn syscfg_clk_hz(&self) -> u64 {
        let Some(io) = self.syscfg_clk_ctrl.as_ref() else {
            return DEFAULT_SYSCFG_CLK_HZ;
        };
        let Ok(reg) = io.read_once::<u32>(0) else {
            return DEFAULT_SYSCFG_CLK_HZ;
        };
        if reg & 0x1 != 0 {
            return XTAL_24M_HZ;
        }
        let raw_div = (reg >> 4) & 0x7;
        let div = if raw_div <= 2 { 2 } else { u64::from(raw_div) };
        SPLL0_FOUT3_HZ / div
    }

    /// Pulses an active-low reset bit in `PVT_RST_CTRL` (`0x5182_842c`).
    pub(crate) fn pulse_pvt_reset(&self, mask: u32) -> bool {
        pulse_reset_reg(&self.pvt_rst, mask)
    }

    /// Pulses an active-low reset bit in `FAN_RST_CTRL` (`0x5182_8428`).
    pub(crate) fn pulse_fan_reset(&self, mask: u32) -> bool {
        pulse_reset_reg(&self.fan_rst, mask)
    }

    /// Deasserts (without pulsing) an active-low reset bit in `TIMER_RST_CTRL`
    /// (`0x5182_843c`), matching `pwm-dwc-eswin.c::dwc_pwm_probe`.
    pub(crate) fn deassert_timer_reset(&self, mask: u32) -> bool {
        set_reg_bits(&self.timer_rst, mask)
    }
}

fn set_reg_bits(lock: &Mutex<Option<IoMem>>, mask: u32) -> bool {
    let guard = lock.lock();
    let Some(io) = guard.as_ref() else {
        return false;
    };
    let cur = io.read_once::<u32>(0).unwrap_or(0);
    io.write_once(0, &(cur | mask)).is_ok()
}

fn pulse_reset_reg(lock: &Mutex<Option<IoMem>>, mask: u32) -> bool {
    let guard = lock.lock();
    let Some(io) = guard.as_ref() else {
        return false;
    };
    let cur = io.read_once::<u32>(0).unwrap_or(0);
    if io.write_once(0, &(cur & !mask)).is_err() {
        return false;
    }
    delay_us(20);
    let cur = io.read_once::<u32>(0).unwrap_or(0);
    if io.write_once(0, &(cur | mask)).is_err() {
        return false;
    }
    delay_us(20);
    true
}

/// Busy-waits for `micros` microseconds using the RISC-V timebase (`rdtime`).
pub(crate) fn delay_us(micros: u64) {
    let freq = tsc_freq();
    if freq == 0 {
        for _ in 0..(micros.saturating_mul(64)) {
            spin_loop();
        }
        return;
    }
    let ticks = (freq.saturating_mul(micros)).div_ceil(1_000_000).max(1);
    let start = read_tsc();
    while read_tsc().wrapping_sub(start) < ticks {
        spin_loop();
    }
}

/// Converts milliseconds into RISC-V timebase ticks for bounded timeout loops.
pub(crate) fn ms_to_tsc_ticks(millis: u64) -> u64 {
    let freq = tsc_freq();
    if freq == 0 {
        millis.saturating_mul(10_000)
    } else {
        (freq.saturating_mul(millis)).div_ceil(1_000).max(1)
    }
}

/// Returns `true` if a device-tree node has no `status` property or its status
/// is `"okay"` / `"ok"`.
pub(crate) fn fdt_node_is_okay(node: &fdt::node::FdtNode<'_, '_>) -> bool {
    match node.property("status").and_then(|p| p.as_str()) {
        None | Some("okay" | "ok") => true,
        Some(_) => false,
    }
}

/// Extracts a single-cell PLIC [`InterruptSourceInFdt`] from a device-tree node.
pub(crate) fn fdt_irq_source(
    tree: &fdt::Fdt<'_>,
    node: &fdt::node::FdtNode<'_, '_>,
) -> Option<InterruptSourceInFdt> {
    let intr = node.property("interrupts")?;
    let parent = node
        .property("interrupt-parent")
        .or_else(|| {
            tree.find_node("/soc")
                .and_then(|n| n.property("interrupt-parent"))
        })
        .or_else(|| {
            tree.find_node("/")
                .and_then(|n| n.property("interrupt-parent"))
        })?;
    if intr.value.len() < 4 || parent.value.len() < 4 {
        return None;
    }
    let pin = u32::from_be_bytes(intr.value[0..4].try_into().ok()?);
    let interrupt_parent = u32::from_be_bytes(parent.value[0..4].try_into().ok()?);
    Some(InterruptSourceInFdt {
        interrupt_parent,
        arguments: [pin],
    })
}

const HDMI_REG_START: usize = 0x502a_0000;
const HDMI_REG_SIZE: usize = 0x20000;

static SHARED_HDMI_MMIO: Once<Option<Mutex<IoMem>>> = Once::new();

/// Returns the shared Synopsys DW-HDMI (`0x502a_0000`) register aperture if
/// enabled in the device tree. Shared safely between `aster-soc-eic7700`'s
/// I2S0 HDMI audio backend and `aster-display-eic7700`'s DW-HDMI modesetter.
pub(crate) fn shared_hdmi_regs() -> Option<&'static Mutex<IoMem>> {
    SHARED_HDMI_MMIO.call_once(probe_hdmi_mmio).as_ref()
}

fn probe_hdmi_mmio() -> Option<Mutex<IoMem>> {
    let fdt = DEVICE_TREE.get()?;
    let found = fdt.all_nodes().any(|node| {
        if !node.name.starts_with("hdmi@") {
            return false;
        }
        let is_dw_hdmi = node
            .compatible()
            .map(|c| c.all().any(|s| s.contains("dw-hdmi")))
            .unwrap_or(false);
        let enabled = node
            .property("status")
            .and_then(|p| p.as_str())
            .map(|s| s != "disabled")
            .unwrap_or(true);
        is_dw_hdmi && enabled
    });
    if !found {
        return None;
    }
    match IoMem::acquire(HDMI_REG_START..HDMI_REG_START + HDMI_REG_SIZE) {
        Ok(io) => Some(Mutex::new(io)),
        Err(err) => {
            ostd::warn!(
                "eic7700-hdmi: failed to acquire MMIO {:#x}: {:?}",
                HDMI_REG_START,
                err
            );
            None
        }
    }
}

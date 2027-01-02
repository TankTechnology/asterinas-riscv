// SPDX-License-Identifier: MPL-2.0

//! Lock-protected EIC7700 / EIC7700X platform CRG clock/reset and FDT helpers.
//!
//! Only acquires SYSCRG register windows that are NOT owned by other drivers:
//! - `0x5182_8200` (`LSP_CLK_EN0`): FAN PCLK (bit 0), PVT PCLK (bit 1), TIMER/PWM PCLK (bit 25)
//! - `0x5182_820c` (`SYSCFG_CLK_CTRL`): live `clk_clk_sys_cfg` mux & divider
//! - `0x5182_8428` (`FAN_RST_CTRL`): `SW_FAN_RST_N` (bit 0)
//! - `0x5182_842c` (`PVT_RST_CTRL`): `SW_PVT_RST_N_0` (bit 0), `SW_PVT_RST_N_1` (bit 1)
//! - `0x5182_843c` (`TIMER_RST_CTRL`): `SW_TIMER_RST_N` (bit 0)
//!
//! `LSP_CLK_EN1` (`0x5182_8204`, shared with NPU/DSP mailboxes and PVT0/PVT1
//! sampling clocks) is delegated to `aster_core::eic7700_clk::enable_lsp_clk_en1`.

use core::hint::spin_loop;

use ostd::{
    arch::{irq::InterruptSourceInFdt, read_tsc, tsc_freq},
    io::IoMem,
    mm::VmIoOnce,
    sync::Mutex,
};
use spin::Once;

const SYSCRG_BASE: usize = 0x5182_8000;
const REG_LSP_CLK_EN0: usize = SYSCRG_BASE + 0x200;
const REG_SYSCFG_CLK_CTRL: usize = SYSCRG_BASE + 0x20c;
const REG_FAN_RST_CTRL: usize = SYSCRG_BASE + 0x428;
const REG_PVT_RST_CTRL: usize = SYSCRG_BASE + 0x42c;
const REG_TIMER_RST_CTRL: usize = SYSCRG_BASE + 0x43c;

// `LSP_CLK_EN0` (`0x5182_8200`) gate bits (`clk-eic7700.c`)
pub(crate) const LSP_CLK_EN0_FAN_PCLK: u32 = 1 << 0;
pub(crate) const LSP_CLK_EN0_PVT_PCLK: u32 = 1 << 1;
pub(crate) const LSP_CLK_EN0_TIMER_PCLK: u32 = 1 << 25;

// `LSP_CLK_EN1` (`0x5182_8204`) gate bits (`clk-eic7700.c`)
pub(crate) const LSP_CLK_EN1_PVT0_CLK: u32 = 1 << 16;
pub(crate) const LSP_CLK_EN1_PVT1_CLK: u32 = 1 << 17;

// Active-low software reset bits (`eswin,eic7700-reset.h` & `reset-eswin.c`:
// 0 = assert reset, 1 = deassert reset).
pub(crate) const SW_FAN_RST_N: u32 = 1 << 0;
pub(crate) const SW_PVT_RST_N_0: u32 = 1 << 0;
pub(crate) const SW_PVT_RST_N_1: u32 = 1 << 1;
pub(crate) const SW_TIMER_RST_N: u32 = 1 << 0;

const SPLL0_FOUT3_HZ: u64 = 400_000_000;
const XTAL_24M_HZ: u64 = 24_000_000;
const DEFAULT_SYSCFG_CLK_HZ: u64 = 200_000_000;

/// Shared, lock-protected EIC7700X LSP clock/reset manager.
pub(crate) struct Eic7700Platform {
    lsp_clk_en0: Mutex<Option<IoMem>>,
    syscfg_clk_ctrl: Option<IoMem>,
    fan_rst: Mutex<Option<IoMem>>,
    pvt_rst: Mutex<Option<IoMem>>,
    timer_rst: Mutex<Option<IoMem>>,
}

static PLATFORM: Once<Eic7700Platform> = Once::new();

/// Initializes and returns the singleton [`Eic7700Platform`] resource manager.
pub(crate) fn platform() -> &'static Eic7700Platform {
    PLATFORM.call_once(|| Eic7700Platform {
        lsp_clk_en0: Mutex::new(IoMem::acquire(REG_LSP_CLK_EN0..REG_LSP_CLK_EN0 + 4).ok()),
        syscfg_clk_ctrl: IoMem::acquire(REG_SYSCFG_CLK_CTRL..REG_SYSCFG_CLK_CTRL + 4).ok(),
        fan_rst: Mutex::new(IoMem::acquire(REG_FAN_RST_CTRL..REG_FAN_RST_CTRL + 4).ok()),
        pvt_rst: Mutex::new(IoMem::acquire(REG_PVT_RST_CTRL..REG_PVT_RST_CTRL + 4).ok()),
        timer_rst: Mutex::new(IoMem::acquire(REG_TIMER_RST_CTRL..REG_TIMER_RST_CTRL + 4).ok()),
    })
}

impl Eic7700Platform {
    /// Sets clock-enable bits in `LSP_CLK_EN0` (`0x5182_8200`).
    pub(crate) fn enable_lsp_clk_en0(&self, mask: u32) -> bool {
        let guard = self.lsp_clk_en0.lock();
        let Some(io) = guard.as_ref() else {
            return false;
        };
        let cur = io.read_once::<u32>(0).unwrap_or(0);
        io.write_once(0, &(cur | mask)).is_ok()
    }

    /// Sets clock-enable bits in `LSP_CLK_EN1` (`0x5182_8204`) via the shared
    /// `aster_core::eic7700_clk` lock.
    pub(crate) fn enable_lsp_clk_en1(&self, mask: u32) -> bool {
        aster_core::eic7700_clk::enable_lsp_clk_en1(mask)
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
        // Bit 0: `mux_u_syscfg_clk_root_2mux1_gfree` (0 = spll0_fout3/div, 1 = xtal 24M).
        if reg & 0x1 != 0 {
            return XTAL_24M_HZ;
        }
        // Bits [6:4]: `u_3_bit_special_div_table` where raw 0, 1, 2 all divide by 2.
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
        let guard = self.timer_rst.lock();
        let Some(io) = guard.as_ref() else {
            return false;
        };
        let cur = io.read_once::<u32>(0).unwrap_or(0);
        io.write_once(0, &(cur | mask)).is_ok()
    }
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

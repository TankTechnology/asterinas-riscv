// SPDX-License-Identifier: MPL-2.0

//! EIC7700 / EIC7700X CPU PLL (`clk_pll_cpu`) boost, dynamic OPP switching,
//! and shared `LSP_CLK_EN1` (`0x5182_8204`) clock-gate arbitration.
//!
//! On boards such as the Milk-V Megrez whose device tree sets `force-1_8ghz` on
//! the `eswin,eic7700-clock` node under `sys-crg@51828000` (meaning the board
//! supplies the 0.9 V CPU rail permanently), U-Boot hands off the SiFive P550
//! cluster at 1.4 GHz (`fbdiv = 233`, `frac = 0x555555`). Reprogramming
//! `clk_pll_cpu` across the 0.9 V OPP table (`1.5 / 1.6 / 1.7 / 1.8 GHz`)
//! follows the vendor `clk-eic7700.c` glitch-free mux sequence.

use core::hint::spin_loop;

use ostd::{
    arch::{boot::DEVICE_TREE, read_tsc, tsc_freq},
    boot::boot_info,
    io::IoMem,
    mm::VmIoOnce,
    sync::SpinLock,
};
use spin::Once;

const SYSCRG_BASE: usize = 0x5182_8000;
const SYSCRG_SIZE: usize = 0x8_0000;

const CPU_PLL_CTRL0_OFFSET: usize = 0x64;
const CPU_PLL_WINDOW_SIZE: usize = 0x0c; // 0x64 (ctrl0), 0x68 (ctrl1), 0x6c (ctrl2)
const PLL_CTRL0_REL: usize = 0x00;
const PLL_CTRL1_REL: usize = 0x04;
const PLL_CTRL2_REL: usize = 0x08;

const PLL_STATUS_OFFSET: usize = 0xa4;
const LSP_CLK_EN1_OFFSET: usize = 0x204;
const CPU_ROOT_MUX_OFFSET: usize = 0x208;
const REG_U32_SIZE: usize = size_of::<u32>();

const PLL_ENABLE_BIT: u32 = 1 << 0;
const PLL_REFDIV_SHIFT: u32 = 12;
const PLL_REFDIV_MASK: u32 = 0x3f << PLL_REFDIV_SHIFT;
const PLL_FBDIV_SHIFT: u32 = 20;
const PLL_FBDIV_MASK: u32 = 0x0fff << PLL_FBDIV_SHIFT;
const PLL_FRAC_SHIFT: u32 = 4;
const PLL_FRAC_MASK: u32 = 0x00ff_ffff << PLL_FRAC_SHIFT;
const PLL_POSTDIV1_SHIFT: u32 = 1;
const PLL_POSTDIV1_MASK: u32 = 0x7 << PLL_POSTDIV1_SHIFT;
const CPU_PLL_LOCK_BIT: u32 = 1 << 5;

const CPU_MUX_MASK: u32 = 0x3;
const CPU_MUX_PLL_CPU: u32 = 0;
const CPU_MUX_XTAL_24M: u32 = 2;

const XTAL_FREQ_KHZ: u32 = 24_000;

const MIN_LOCK_SETTLE_US: u64 = 80;
const MAX_LOCK_WAIT_US: u64 = 5_000;

/// Verified RockOS `drivers/clk/eswin/clk.c::eswin_calc_pll` parameters for
/// EIC7700X fixed-0.9V CPU OPPs (Milk-V Megrez `d0_cpu_opp_table`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CpuPllEntry {
    freq_khz: u32,
    refdiv: u32,
    fbdiv: u32,
    frac: u32,
    postdiv1: u32,
}

const MEGREZ_0V9_OPP_TABLE: &[CpuPllEntry] = &[
    CpuPllEntry {
        freq_khz: 1_500_000,
        refdiv: 1,
        fbdiv: 250,
        frac: 0,
        postdiv1: 0,
    },
    CpuPllEntry {
        freq_khz: 1_600_000,
        refdiv: 1,
        fbdiv: 266,
        frac: 11_184_810, // 0x00aa_aaaa
        postdiv1: 0,
    },
    CpuPllEntry {
        freq_khz: 1_700_000,
        refdiv: 1,
        fbdiv: 283,
        frac: 5_592_405, // 0x0055_5555
        postdiv1: 0,
    },
    CpuPllEntry {
        freq_khz: 1_800_000,
        refdiv: 1,
        fbdiv: 300,
        frac: 0,
        postdiv1: 0,
    },
];

/// Supported fixed-0.9V CPU OPP frequencies in kHz (ascending).
pub(crate) const MEGREZ_0V9_FREQS_KHZ: &[u32] = &[1_500_000, 1_600_000, 1_700_000, 1_800_000];

struct CpuPllHw {
    pll_io: IoMem,
    status_io: IoMem,
    mux_io: IoMem,
    force_1_8ghz: bool,
}

static CPU_PLL_HW: Once<SpinLock<CpuPllHw>> = Once::new();
static LSP_CLK_EN1_IO: Once<SpinLock<Option<IoMem>>> = Once::new();

fn lookup_opp_entry(freq_khz: u32) -> Option<CpuPllEntry> {
    MEGREZ_0V9_OPP_TABLE
        .iter()
        .copied()
        .find(|entry| entry.freq_khz == freq_khz)
}

const fn encode_pll_ctrl0(ctrl0: u32, entry: CpuPllEntry) -> u32 {
    let cleared = ctrl0 & !(PLL_REFDIV_MASK | PLL_FBDIV_MASK | PLL_ENABLE_BIT);
    cleared | (entry.refdiv << PLL_REFDIV_SHIFT) | (entry.fbdiv << PLL_FBDIV_SHIFT)
}

const fn encode_pll_ctrl1(ctrl1: u32, entry: CpuPllEntry) -> u32 {
    (ctrl1 & !PLL_FRAC_MASK) | ((entry.frac << PLL_FRAC_SHIFT) & PLL_FRAC_MASK)
}

const fn encode_pll_ctrl2(ctrl2: u32, entry: CpuPllEntry) -> u32 {
    (ctrl2 & !PLL_POSTDIV1_MASK) | ((entry.postdiv1 << PLL_POSTDIV1_SHIFT) & PLL_POSTDIV1_MASK)
}

const fn encode_cpu_root_mux(mux_reg: u32, parent_sel: u32) -> u32 {
    (mux_reg & !CPU_MUX_MASK) | (parent_sel & CPU_MUX_MASK)
}

const fn decode_cpu_freq_khz(ctrl0: u32, ctrl1: u32, ctrl2: u32, mux: u32) -> Option<u32> {
    match mux & CPU_MUX_MASK {
        CPU_MUX_XTAL_24M => Some(XTAL_FREQ_KHZ),
        CPU_MUX_PLL_CPU => {
            if ctrl0 & PLL_ENABLE_BIT == 0 {
                return None;
            }
            let refdiv = ((ctrl0 & PLL_REFDIV_MASK) >> PLL_REFDIV_SHIFT) as u128;
            let fbdiv = ((ctrl0 & PLL_FBDIV_MASK) >> PLL_FBDIV_SHIFT) as u128;
            let frac = ((ctrl1 & PLL_FRAC_MASK) >> PLL_FRAC_SHIFT) as u128;
            let postdiv1 = ((ctrl2 & PLL_POSTDIV1_MASK) >> PLL_POSTDIV1_SHIFT) as u128;
            if refdiv == 0 || fbdiv == 0 {
                return None;
            }
            // Vendor ESWIN PLL formula: Fout = 24 MHz * (fbdiv + frac / 2^24) / (refdiv * 4 * (postdiv1 + 1)).
            let denom = (refdiv * 4 * (postdiv1 + 1)) << 24;
            let numer = (XTAL_FREQ_KHZ as u128) * ((fbdiv << 24) + frac);
            let rounded = (numer + (denom / 2)) / denom;
            Some(rounded as u32)
        }
        _ => None,
    }
}

const fn matches_entry(ctrl0: u32, ctrl1: u32, ctrl2: u32, mux: u32, entry: CpuPllEntry) -> bool {
    let enabled = ctrl0 & PLL_ENABLE_BIT != 0;
    let refdiv = (ctrl0 & PLL_REFDIV_MASK) >> PLL_REFDIV_SHIFT;
    let fbdiv = (ctrl0 & PLL_FBDIV_MASK) >> PLL_FBDIV_SHIFT;
    let frac = (ctrl1 & PLL_FRAC_MASK) >> PLL_FRAC_SHIFT;
    let postdiv1 = (ctrl2 & PLL_POSTDIV1_MASK) >> PLL_POSTDIV1_SHIFT;
    enabled
        && refdiv == entry.refdiv
        && fbdiv == entry.fbdiv
        && frac == entry.frac
        && postdiv1 == entry.postdiv1
        && (mux & CPU_MUX_MASK) == CPU_MUX_PLL_CPU
}

fn cpu_boost_disabled_by_cmdline(cmdline: &str) -> bool {
    cmdline
        .split_whitespace()
        .take_while(|arg| *arg != "--")
        .any(|arg| matches!(arg, "asterinas.cpu_boost=0" | "asterinas.cpu_boost=false"))
}

struct Eic7700ClockCaps {
    force_1_8ghz: bool,
}

fn dt_eic7700_clock_caps() -> Option<Eic7700ClockCaps> {
    let fdt = DEVICE_TREE.get()?;
    let crg = fdt.all_nodes().find(|node| {
        node.name.starts_with("sys-crg@")
            && node.reg().is_some_and(|mut regs| {
                regs.next().is_some_and(|reg| {
                    reg.starting_address as usize == SYSCRG_BASE && reg.size == Some(SYSCRG_SIZE)
                })
            })
    })?;

    for child in crg.children() {
        let compat_ok = child
            .compatible()
            .is_some_and(|c| c.all().any(|s| s == "eswin,eic7700-clock"));
        let status_ok = match child.property("status").and_then(|p| p.as_str()) {
            None | Some("okay" | "ok") => true,
            Some(_) => false,
        };
        if compat_ok && status_ok {
            return Some(Eic7700ClockCaps {
                force_1_8ghz: child.property("force-1_8ghz").is_some(),
            });
        }
    }
    None
}

fn delay_us(micros: u64) {
    let freq = tsc_freq();
    if freq == 0 {
        for _ in 0..(micros * 64) {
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

fn wait_pll_lock(status_io: &IoMem) -> bool {
    delay_us(MIN_LOCK_SETTLE_US);
    let freq = tsc_freq();
    let timeout_ticks = if freq > 0 {
        (freq.saturating_mul(MAX_LOCK_WAIT_US))
            .div_ceil(1_000_000)
            .max(1)
    } else {
        500_000
    };
    let start = read_tsc();
    loop {
        if status_io
            .read_once::<u32>(0)
            .is_ok_and(|status| status & CPU_PLL_LOCK_BIT != 0)
        {
            return true;
        }
        if freq > 0 && read_tsc().wrapping_sub(start) >= timeout_ticks {
            return false;
        }
        spin_loop();
    }
}

impl CpuPllHw {
    fn read_freq_khz(&self) -> Option<u32> {
        let ctrl0 = self.pll_io.read_once::<u32>(PLL_CTRL0_REL).ok()?;
        let ctrl1 = self.pll_io.read_once::<u32>(PLL_CTRL1_REL).ok()?;
        let ctrl2 = self.pll_io.read_once::<u32>(PLL_CTRL2_REL).ok()?;
        let mux = self.mux_io.read_once::<u32>(0).ok()?;
        decode_cpu_freq_khz(ctrl0, ctrl1, ctrl2, mux)
    }

    fn apply_entry(&self, entry: CpuPllEntry) -> Result<bool, &'static str> {
        let orig_ctrl0 = self
            .pll_io
            .read_once::<u32>(PLL_CTRL0_REL)
            .map_err(|_| "pll_read_failed")?;
        let orig_ctrl1 = self
            .pll_io
            .read_once::<u32>(PLL_CTRL1_REL)
            .map_err(|_| "pll_read_failed")?;
        let orig_ctrl2 = self
            .pll_io
            .read_once::<u32>(PLL_CTRL2_REL)
            .map_err(|_| "pll_read_failed")?;
        let orig_mux = self
            .mux_io
            .read_once::<u32>(0)
            .map_err(|_| "mux_read_failed")?;

        if matches_entry(orig_ctrl0, orig_ctrl1, orig_ctrl2, orig_mux, entry) {
            return Ok(false);
        }

        let _irq_guard = ostd::irq::disable_local();

        let parked_mux = encode_cpu_root_mux(orig_mux, CPU_MUX_XTAL_24M);
        self.mux_io
            .write_once(0, &parked_mux)
            .map_err(|_| "mux_park_failed")?;
        delay_us(2);

        let disabled_ctrl0 = orig_ctrl0 & !PLL_ENABLE_BIT;
        let _ = self.pll_io.write_once(PLL_CTRL0_REL, &disabled_ctrl0);

        let next_ctrl0 = encode_pll_ctrl0(disabled_ctrl0, entry);
        let next_ctrl1 = encode_pll_ctrl1(orig_ctrl1, entry);
        let next_ctrl2 = encode_pll_ctrl2(orig_ctrl2, entry);

        let _ = self.pll_io.write_once(PLL_CTRL0_REL, &next_ctrl0);
        let _ = self.pll_io.write_once(PLL_CTRL1_REL, &next_ctrl1);
        let _ = self.pll_io.write_once(PLL_CTRL2_REL, &next_ctrl2);

        let enabled_ctrl0 = next_ctrl0 | PLL_ENABLE_BIT;
        let _ = self.pll_io.write_once(PLL_CTRL0_REL, &enabled_ctrl0);

        if !wait_pll_lock(&self.status_io) {
            let restore_disabled = orig_ctrl0 & !PLL_ENABLE_BIT;
            let _ = self.pll_io.write_once(PLL_CTRL0_REL, &restore_disabled);
            let _ = self.pll_io.write_once(PLL_CTRL1_REL, &orig_ctrl1);
            let _ = self.pll_io.write_once(PLL_CTRL2_REL, &orig_ctrl2);
            let _ = self.pll_io.write_once(PLL_CTRL0_REL, &orig_ctrl0);
            if wait_pll_lock(&self.status_io) {
                let _ = self.mux_io.write_once(0, &orig_mux);
            }
            return Err("pll_lock_timeout");
        }

        let active_mux = encode_cpu_root_mux(parked_mux, CPU_MUX_PLL_CPU);
        let _ = self.mux_io.write_once(0, &active_mux);
        Ok(true)
    }
}

/// Initializes EIC7700 CPU PLL access and boosts the P550 cluster clock to
/// 1.8 GHz when the platform DTB advertises `force-1_8ghz` on `eswin,eic7700-clock`.
pub(super) fn init_if_supported() {
    let Some(caps) = dt_eic7700_clock_caps() else {
        return;
    };

    let Ok(pll_io) = IoMem::acquire(
        (SYSCRG_BASE + CPU_PLL_CTRL0_OFFSET)
            ..(SYSCRG_BASE + CPU_PLL_CTRL0_OFFSET + CPU_PLL_WINDOW_SIZE),
    ) else {
        ostd::warn!("eic7700-clk: failed to acquire CPU PLL MMIO window");
        return;
    };
    let Ok(status_io) = IoMem::acquire(
        (SYSCRG_BASE + PLL_STATUS_OFFSET)..(SYSCRG_BASE + PLL_STATUS_OFFSET + REG_U32_SIZE),
    ) else {
        ostd::warn!("eic7700-clk: failed to acquire PLL status MMIO window");
        return;
    };
    let Ok(mux_io) = IoMem::acquire(
        (SYSCRG_BASE + CPU_ROOT_MUX_OFFSET)..(SYSCRG_BASE + CPU_ROOT_MUX_OFFSET + REG_U32_SIZE),
    ) else {
        ostd::warn!("eic7700-clk: failed to acquire CPU root mux MMIO window");
        return;
    };

    let hw = CpuPllHw {
        pll_io,
        status_io,
        mux_io,
        force_1_8ghz: caps.force_1_8ghz,
    };

    let boost_disabled = cpu_boost_disabled_by_cmdline(&boot_info().kernel_cmdline);
    if boost_disabled {
        ostd::info!("eic7700-clk: CPU 1.8 GHz boost disabled by kernel command line");
    } else if hw.force_1_8ghz {
        let entry_1800 = lookup_opp_entry(1_800_000).unwrap();
        match hw.apply_entry(entry_1800) {
            Ok(false) => {
                ostd::info!("eic7700-clk: CPU PLL already running at 1800 MHz");
            }
            Ok(true) => {
                ostd::info!("eic7700-clk: boosted CPU PLL to 1800 MHz");
            }
            Err(err) => {
                ostd::warn!(
                    "eic7700-clk: CPU PLL failed to lock at 1800 MHz ({}); rolled back",
                    err
                );
            }
        }
    }

    CPU_PLL_HW.call_once(|| SpinLock::new(hw));
}

/// Returns the live EIC7700 CPU cluster frequency in kilohertz (`kHz`),
/// decoded directly from the hardware `clk_pll_cpu` registers.
pub(crate) fn current_cpu_freq_khz() -> Option<u32> {
    let lock = CPU_PLL_HW.get()?;
    let hw = lock.lock();
    hw.read_freq_khz()
}

/// Returns `true` when the board has the fixed-0.9V `force-1_8ghz` rail, so
/// live OPP switching across [`MEGREZ_0V9_FREQS_KHZ`] requires no voltage
/// scaling and is safe.
pub(crate) fn supports_dynamic_0v9_opp() -> bool {
    CPU_PLL_HW
        .get()
        .is_some_and(|lock| lock.lock().force_1_8ghz)
}

/// Switches `clk_pll_cpu` glitch-free to a frequency in [`MEGREZ_0V9_FREQS_KHZ`].
pub(crate) fn set_cpu_freq_khz(freq_khz: u32) -> Result<(), &'static str> {
    let entry = lookup_opp_entry(freq_khz).ok_or("unsupported_opp_freq")?;
    let lock = CPU_PLL_HW.get().ok_or("cpu_pll_unavailable")?;
    let hw = lock.lock();
    if !hw.force_1_8ghz {
        return Err("fixed_0v9_rail_not_confirmed");
    }
    let changed = hw.apply_entry(entry)?;
    if changed {
        ostd::info!("eic7700-clk: switched CPU PLL to {} kHz", freq_khz);
    }
    Ok(())
}

/// Sets clock-enable bits in `SYSCRG + 0x204` (`LSP_CLK_EN1`) under a single
/// shared lock so NPU mailboxes, Vision DSP mailboxes, and PVT0/PVT1 sensors
/// never collide on `IoMem::acquire`.
pub(crate) fn enable_lsp_clk_en1(mask: u32) -> bool {
    let lock = LSP_CLK_EN1_IO.call_once(|| {
        let io = IoMem::acquire(
            (SYSCRG_BASE + LSP_CLK_EN1_OFFSET)..(SYSCRG_BASE + LSP_CLK_EN1_OFFSET + REG_U32_SIZE),
        )
        .ok();
        SpinLock::new(io)
    });
    let guard = lock.lock();
    let Some(io) = guard.as_ref() else {
        return false;
    };
    let cur = io.read_once::<u32>(0).unwrap_or(0);
    io.write_once(0, &(cur | mask)).is_ok()
}

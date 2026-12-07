// SPDX-License-Identifier: MPL-2.0

//! EIC7700 / EIC7700X CPU PLL (`clk_pll_cpu`) 1.8 GHz boost initialization.
//!
//! On boards such as the Milk-V Megrez whose device tree sets `force-1_8ghz` on
//! the `eswin,eic7700-clock` node under `sys-crg@51828000` (meaning the board
//! supplies the 0.9 V CPU rail permanently), U-Boot hands off the SiFive P550
//! cluster at 1.4 GHz (`fbdiv = 233`, `frac = 0x555555`). Reprogramming
//! `clk_pll_cpu` to 1.8 GHz (`fbdiv = 300`, `frac = 0`, `refdiv = 1`,
//! `postdiv1 = 0`) follows the vendor `clk-eic7700.c` glitch-free mux sequence:
//!
//! 1. Switch `mux_u_cpu_root_3mux1_gfree` (`0x5182_8208` bits `[1:0]`) from
//!    `0` (`clk_pll_cpu`) to `2` (`fixed_rate_clk_xtal_24m`).
//! 2. Clear `pllen` (bit 0 of `0x5182_8064`).
//! 3. Program `refdiv = 1` (bits `[17:12]`) and `fbdiv = 300` (bits `[31:20]`)
//!    in `0x5182_8064`, clear `frac` (bits `[27:4]`) in `0x5182_8068`, and
//!    clear `postdiv1` (bits `[3:1]`) in `0x5182_806c`.
//! 4. Re-enable `pllen` (bit 0 of `0x5182_8064`) and wait at least 80 us before
//!    polling `reg_status` (`0x5182_80a4` bit 5) for PLL lock.
//! 5. Switch `mux_u_cpu_root_3mux1_gfree` back to `0` (`clk_pll_cpu`).

use core::hint::spin_loop;

use ostd::{
    arch::{boot::DEVICE_TREE, read_tsc, tsc_freq},
    boot::boot_info,
    io::IoMem,
    mm::VmIoOnce,
};

const SYSCRG_BASE: usize = 0x5182_8000;
const SYSCRG_SIZE: usize = 0x8_0000;

const CPU_PLL_CTRL0_OFFSET: usize = 0x64;
const CPU_PLL_WINDOW_SIZE: usize = 0x0c; // 0x64 (ctrl0), 0x68 (ctrl1), 0x6c (ctrl2)
const PLL_CTRL0_REL: usize = 0x00;
const PLL_CTRL1_REL: usize = 0x04;
const PLL_CTRL2_REL: usize = 0x08;

const PLL_STATUS_OFFSET: usize = 0xa4;
const CPU_ROOT_MUX_OFFSET: usize = 0x208;
const REG_U32_SIZE: usize = size_of::<u32>();

const PLL_ENABLE_BIT: u32 = 1 << 0;
const PLL_REFDIV_SHIFT: u32 = 12;
const PLL_REFDIV_MASK: u32 = 0x3f << PLL_REFDIV_SHIFT;
const PLL_FBDIV_SHIFT: u32 = 20;
const PLL_FBDIV_MASK: u32 = 0x0fff << PLL_FBDIV_SHIFT;
const PLL_FRAC_MASK: u32 = 0x00ff_ffff << 4;
const PLL_POSTDIV1_MASK: u32 = 0x7 << 1;
const CPU_PLL_LOCK_BIT: u32 = 1 << 5;

const CPU_MUX_MASK: u32 = 0x3;
const CPU_MUX_PLL_CPU: u32 = 0;
const CPU_MUX_XTAL_24M: u32 = 2;

const TARGET_1800MHZ_REFDIV: u32 = 1;
const TARGET_1800MHZ_FBDIV: u32 = 300;
const MIN_LOCK_SETTLE_US: u64 = 80;
const MAX_LOCK_WAIT_US: u64 = 5_000;

const fn encode_pll_ctrl0_1800mhz(ctrl0: u32) -> u32 {
    let cleared = ctrl0 & !(PLL_REFDIV_MASK | PLL_FBDIV_MASK | PLL_ENABLE_BIT);
    cleared
        | (TARGET_1800MHZ_REFDIV << PLL_REFDIV_SHIFT)
        | (TARGET_1800MHZ_FBDIV << PLL_FBDIV_SHIFT)
}

const fn encode_pll_ctrl1_1800mhz(ctrl1: u32) -> u32 {
    ctrl1 & !PLL_FRAC_MASK
}

const fn encode_pll_ctrl2_1800mhz(ctrl2: u32) -> u32 {
    ctrl2 & !PLL_POSTDIV1_MASK
}

const fn encode_cpu_root_mux(mux_reg: u32, parent_sel: u32) -> u32 {
    (mux_reg & !CPU_MUX_MASK) | (parent_sel & CPU_MUX_MASK)
}

const fn is_already_1800mhz(ctrl0: u32, ctrl1: u32, ctrl2: u32, mux: u32) -> bool {
    let enabled = ctrl0 & PLL_ENABLE_BIT != 0;
    let refdiv = (ctrl0 & PLL_REFDIV_MASK) >> PLL_REFDIV_SHIFT;
    let fbdiv = (ctrl0 & PLL_FBDIV_MASK) >> PLL_FBDIV_SHIFT;
    let frac = ctrl1 & PLL_FRAC_MASK;
    let postdiv1 = ctrl2 & PLL_POSTDIV1_MASK;
    enabled
        && refdiv == TARGET_1800MHZ_REFDIV
        && fbdiv == TARGET_1800MHZ_FBDIV
        && frac == 0
        && postdiv1 == 0
        && (mux & CPU_MUX_MASK) == CPU_MUX_PLL_CPU
}

fn cpu_boost_disabled_by_cmdline(cmdline: &str) -> bool {
    cmdline
        .split_whitespace()
        .take_while(|arg| *arg != "--")
        .any(|arg| matches!(arg, "asterinas.cpu_boost=0" | "asterinas.cpu_boost=false"))
}

fn dt_requests_force_1_8ghz() -> bool {
    let Some(fdt) = DEVICE_TREE.get() else {
        return false;
    };
    let Some(crg) = fdt.all_nodes().find(|node| {
        node.name.starts_with("sys-crg@")
            && node.reg().is_some_and(|mut regs| {
                regs.next().is_some_and(|reg| {
                    reg.starting_address as usize == SYSCRG_BASE && reg.size == Some(SYSCRG_SIZE)
                })
            })
    }) else {
        return false;
    };

    crg.children().any(|child| {
        let compat_ok = child
            .compatible()
            .is_some_and(|c| c.all().any(|s| s == "eswin,eic7700-clock"));
        let status_ok = match child.property("status").and_then(|p| p.as_str()) {
            None | Some("okay" | "ok") => true,
            Some(_) => false,
        };
        let force_1_8ghz = child.property("force-1_8ghz").is_some();
        compat_ok && status_ok && force_1_8ghz
    })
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

/// Boosts the EIC7700 P550 cluster clock to 1.8 GHz when the platform DTB
/// advertises `force-1_8ghz` on `eswin,eic7700-clock`.
pub(super) fn init_if_supported() {
    if cpu_boost_disabled_by_cmdline(&boot_info().kernel_cmdline) {
        ostd::info!("eic7700-clk: CPU 1.8 GHz boost disabled by kernel command line");
        return;
    }
    if !dt_requests_force_1_8ghz() {
        return;
    }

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

    let (Ok(orig_ctrl0), Ok(orig_ctrl1), Ok(orig_ctrl2), Ok(orig_mux)) = (
        pll_io.read_once::<u32>(PLL_CTRL0_REL),
        pll_io.read_once::<u32>(PLL_CTRL1_REL),
        pll_io.read_once::<u32>(PLL_CTRL2_REL),
        mux_io.read_once::<u32>(0),
    ) else {
        return;
    };

    if is_already_1800mhz(orig_ctrl0, orig_ctrl1, orig_ctrl2, orig_mux) {
        ostd::info!("eic7700-clk: CPU PLL already running at 1800 MHz");
        return;
    }

    let _irq_guard = ostd::irq::disable_local();

    // 1. Park the glitch-free CPU root mux on the always-on 24 MHz crystal
    //    while reprogramming `clk_pll_cpu`.
    let parked_mux = encode_cpu_root_mux(orig_mux, CPU_MUX_XTAL_24M);
    if mux_io.write_once(0, &parked_mux).is_err() {
        return;
    }
    delay_us(2);

    // 2. Disable `clk_pll_cpu`, program 1.8 GHz parameters, and re-enable.
    let disabled_ctrl0 = orig_ctrl0 & !PLL_ENABLE_BIT;
    let _ = pll_io.write_once(PLL_CTRL0_REL, &disabled_ctrl0);

    let next_ctrl0 = encode_pll_ctrl0_1800mhz(disabled_ctrl0);
    let next_ctrl1 = encode_pll_ctrl1_1800mhz(orig_ctrl1);
    let next_ctrl2 = encode_pll_ctrl2_1800mhz(orig_ctrl2);

    let _ = pll_io.write_once(PLL_CTRL0_REL, &next_ctrl0);
    let _ = pll_io.write_once(PLL_CTRL1_REL, &next_ctrl1);
    let _ = pll_io.write_once(PLL_CTRL2_REL, &next_ctrl2);

    let enabled_ctrl0 = next_ctrl0 | PLL_ENABLE_BIT;
    let _ = pll_io.write_once(PLL_CTRL0_REL, &enabled_ctrl0);

    // 3. Wait for `clk_pll_cpu` lock; roll back cleanly if lock times out.
    if !wait_pll_lock(&status_io) {
        let restore_disabled = orig_ctrl0 & !PLL_ENABLE_BIT;
        let _ = pll_io.write_once(PLL_CTRL0_REL, &restore_disabled);
        let _ = pll_io.write_once(PLL_CTRL1_REL, &orig_ctrl1);
        let _ = pll_io.write_once(PLL_CTRL2_REL, &orig_ctrl2);
        let _ = pll_io.write_once(PLL_CTRL0_REL, &orig_ctrl0);
        if wait_pll_lock(&status_io) {
            let _ = mux_io.write_once(0, &orig_mux);
        }
        ostd::warn!("eic7700-clk: CPU PLL failed to lock at 1800 MHz; rolled back");
        return;
    }

    // 4. Switch the glitch-free CPU root mux back to `clk_pll_cpu`.
    let active_mux = encode_cpu_root_mux(parked_mux, CPU_MUX_PLL_CPU);
    let _ = mux_io.write_once(0, &active_mux);

    ostd::info!(
        "eic7700-clk: boosted CPU PLL to 1800 MHz (ctrl0={:#010x}->{:#010x}, ctrl1={:#010x}->{:#010x})",
        orig_ctrl0,
        enabled_ctrl0,
        orig_ctrl1,
        next_ctrl1,
    );
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn encodes_eic7700_1800mhz_pll_registers_preserving_unrelated_bits() {
        // Boot defaults for 1.4 GHz: fbdiv=233 (0x0e9), refdiv=1, pllen=1, frac=0x555555.
        let boot_ctrl0 = (233 << 20) | (1 << 12) | (0xa << 4) | 1;
        let boot_ctrl1 = (0x55_5555 << 4) | 0x3;
        let boot_ctrl2 = (1 << 16) | (2 << 1) | 1;

        assert!(!is_already_1800mhz(boot_ctrl0, boot_ctrl1, boot_ctrl2, 0));

        let next_ctrl0 = encode_pll_ctrl0_1800mhz(boot_ctrl0) | PLL_ENABLE_BIT;
        let next_ctrl1 = encode_pll_ctrl1_1800mhz(boot_ctrl1);
        let next_ctrl2 = encode_pll_ctrl2_1800mhz(boot_ctrl2);

        assert_eq!(next_ctrl0, (300 << 20) | (1 << 12) | (0xa << 4) | 1);
        assert_eq!(next_ctrl1, 0x3);
        assert_eq!(next_ctrl2, (1 << 16) | 1);
        assert!(is_already_1800mhz(next_ctrl0, next_ctrl1, next_ctrl2, 0));
    }

    #[ktest]
    fn switches_cpu_root_mux_without_clobbering_upper_bits() {
        let orig = 0xdead_be00;
        let parked = encode_cpu_root_mux(orig, CPU_MUX_XTAL_24M);
        assert_eq!(parked, 0xdead_be02);
        let active = encode_cpu_root_mux(parked, CPU_MUX_PLL_CPU);
        assert_eq!(active, 0xdead_be00);
    }

    #[ktest]
    fn parses_cpu_boost_cmdline_opt_out() {
        assert!(!cpu_boost_disabled_by_cmdline(
            "console=ttyS0 loglevel=info"
        ));
        assert!(cpu_boost_disabled_by_cmdline(
            "console=ttyS0 asterinas.cpu_boost=0 -- --root-init=systemd"
        ));
        assert!(!cpu_boost_disabled_by_cmdline(
            "console=ttyS0 -- asterinas.cpu_boost=0"
        ));
    }
}

// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700 / EIC7700X DesignWare PWM (`pwm0 @ 0x5081_8000`) and Fan
//! Control tachometer (`fan_control @ 0x50b5_0000`, IRQ 354) cooling driver.
//!
//! Register layouts and duty/RPM math match RockOS Linux:
//! - `drivers/pwm/pwm-dwc-eswin.c`
//! - `drivers/hwmon/eswin-fan-control.c`

use alloc::sync::Arc;
use core::{
    fmt,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use aster_thermal::{CoolingDevice, ThermalError};
use ostd::{
    arch::{
        boot::DEVICE_TREE,
        irq::{IRQ_CHIP, MappedIrqLine},
        read_tsc,
    },
    io::IoMem,
    irq::IrqLine,
    mm::VmIoOnce,
    sync::Mutex,
    task::Task,
};

use crate::platform::{
    LSP_CLK_EN0_FAN_PCLK, LSP_CLK_EN0_TIMER_PCLK, SW_FAN_RST_N, SW_TIMER_RST_N, delay_us,
    fdt_irq_source, fdt_node_is_okay, ms_to_tsc_ticks, platform,
};

// DesignWare Timers PWM (`pwm-dwc-eswin.c`, `pwm0 @ 0x5081_8000`)
const PWM0_DEFAULT_BASE: usize = 0x5081_8000;
const PWM_MMIO_WINDOW: usize = 0x100;
const DWC_CLK_PERIOD_NS: u64 = 10; // RockOS `DWC_CLK_PERIOD_NS = 10` (100 MHz effective tick)
const DWC_TIM_CTRL_EN: u32 = 1 << 0;
const DWC_TIM_CTRL_MODE_USER: u32 = 1 << 1;
const DWC_TIM_CTRL_INT_MASK: u32 = 1 << 2;
const DWC_TIM_CTRL_PWM: u32 = 1 << 3;

const fn dwc_tim_ld_cnt(ch: usize) -> usize {
    ch * 0x14
}

const fn dwc_tim_ctrl(ch: usize) -> usize {
    ch * 0x14 + 0x08
}

const fn dwc_tim_ld_cnt2(ch: usize) -> usize {
    ch * 4 + 0xb0
}

// ESWIN Fan Control (`eswin-fan-control.c`, `fan_control @ 0x50b5_0000`)
const FAN_DEFAULT_BASE: usize = 0x50b5_0000;
const FAN_MMIO_WINDOW: usize = 0x100;
const REG_FAN_INT: usize = 0x00;
const REG_FAN_RPM: usize = 0x04;

const FAN_INT_EN: u32 = 1 << 0;
const FAN_INT_PENDING_MASK: u32 = 0x3;
const FAN_INT_CLR: u32 = 1 << 2;
const FAN_INT_NO_TACH: u32 = 1 << 3;

const DEFAULT_PWM_PERIOD_NS: u64 = 100_000; // DTS `pwms = <&pwm0 0 100000 0>`
const DEFAULT_PPR: u32 = 2; // DTS `pulses-per-revolution = <2>`
const FAN_RPM_MAX_VALID: u32 = 100_000;
const FAN_RPM_SAMPLE_COUNT: usize = 3;
const FAN_RPM_TIMEOUT_MS: u64 = 350;

/// Discrete cooling states `0..=4` mapped onto safe PWM speed percentages
/// within RockOS's validated `[10..=99]` hardware range.
///
/// Empirically calibrated on Milk-V Megrez 4-pin fan:
/// - state 0 (15%): ~1560 RPM (quiet idle)
/// - state 1 (38%): ~2150 RPM (light load)
/// - state 2 (58%): ~2800 RPM (moderate load)
/// - state 3 (78%): ~3300 RPM (heavy load)
/// - state 4 (98%): ~3900+ RPM (maximum cooling)
const STATE_DUTY_PCT: &[u32] = &[15, 38, 58, 78, 98];

struct FanTachIrqState {
    seq: AtomicU64,
    last_raw_ticks: AtomicU32,
    no_tach: AtomicBool,
}

/// Hardware cooling device combining EIC7700X `pwm0` speed control with
/// `fan_control` tachometer RPM readout.
pub(crate) struct Eic7700FanCooling {
    pwm_io: IoMem,
    pwm_channel: usize,
    pwm_period_ns: u64,
    pwm_inverted: bool,
    fan_io: Option<IoMem>,
    ppr: u32,
    syscfg_clk_hz: u64,
    tach_irq_state: Arc<FanTachIrqState>,
    has_tach_irq: bool,
    _tach_irq_line: Option<MappedIrqLine>,
    cur_state: AtomicU32,
    hw_lock: Mutex<()>,
}

impl fmt::Debug for Eic7700FanCooling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Eic7700FanCooling")
            .field("pwm_channel", &self.pwm_channel)
            .field("pwm_period_ns", &self.pwm_period_ns)
            .field("pwm_inverted", &self.pwm_inverted)
            .field("ppr", &self.ppr)
            .field("has_tach_irq", &self.has_tach_irq)
            .field("cur_state", &self.cur_state.load(Ordering::Relaxed))
            .finish()
    }
}

/// Probes EIC7700X `pwm0` + `fan_control` from the device tree and returns a
/// ready [`Eic7700FanCooling`] cooling device if enabled on this board.
pub(crate) fn probe() -> Option<Arc<Eic7700FanCooling>> {
    let tree = DEVICE_TREE.get()?;
    let pwm_node = tree.find_compatible(&["eswin,pwm-eswin"])?;
    let fan_node = tree.find_compatible(&["eswin-fan-control"])?;
    if !fdt_node_is_okay(&pwm_node) || !fdt_node_is_okay(&fan_node) {
        return None;
    }

    let pwm_base = pwm_node
        .reg()
        .and_then(|mut regs| regs.next())
        .map(|r| r.starting_address as usize)
        .unwrap_or(PWM0_DEFAULT_BASE);
    let fan_base = fan_node
        .reg()
        .and_then(|mut regs| regs.next())
        .map(|r| r.starting_address as usize)
        .unwrap_or(FAN_DEFAULT_BASE);

    let ppr = fan_node
        .property("pulses-per-revolution")
        .and_then(|p| p.as_usize())
        .map(|v| v as u32)
        .filter(|&v| v == 1 || v == 2 || v == 4)
        .unwrap_or(DEFAULT_PPR);

    // `pwms = <&pwm0 channel period_ns flags>` (4 u32 cells).
    let (pwm_channel, pwm_period_ns) = fan_node
        .property("pwms")
        .filter(|p| p.value.len() >= 12)
        .map(|p| {
            let ch = u32::from_be_bytes(p.value[4..8].try_into().unwrap()) as usize;
            let period = u32::from_be_bytes(p.value[8..12].try_into().unwrap()) as u64;
            (
                ch.min(7),
                if period >= 1_000 {
                    period
                } else {
                    DEFAULT_PWM_PERIOD_NS
                },
            )
        })
        .unwrap_or((0, DEFAULT_PWM_PERIOD_NS));

    let pwm_inverted = fan_node.property("eswin,pwm_inverted").is_some();
    let tach_irq_source = fdt_irq_source(tree, &fan_node);

    let plat = platform();
    let _ = plat.enable_lsp_clk_en0(LSP_CLK_EN0_TIMER_PCLK | LSP_CLK_EN0_FAN_PCLK);
    let _ = plat.deassert_timer_reset(SW_TIMER_RST_N);
    let _ = plat.pulse_fan_reset(SW_FAN_RST_N);
    let syscfg_clk_hz = plat.syscfg_clk_hz();

    let Ok(pwm_io) = IoMem::acquire(pwm_base..pwm_base + PWM_MMIO_WINDOW) else {
        ostd::warn!("fan: failed to acquire pwm0 MMIO @ {:#x}", pwm_base);
        return None;
    };

    // Snapshot U-Boot's initial PWM0 channel registers for boot diagnostics.
    let init_ld1 = pwm_io
        .read_once::<u32>(dwc_tim_ld_cnt(pwm_channel))
        .unwrap_or(0);
    let init_ld2 = pwm_io
        .read_once::<u32>(dwc_tim_ld_cnt2(pwm_channel))
        .unwrap_or(0);
    let init_ctrl = pwm_io
        .read_once::<u32>(dwc_tim_ctrl(pwm_channel))
        .unwrap_or(0);

    let fan_io = IoMem::acquire(fan_base..fan_base + FAN_MMIO_WINDOW).ok();
    let tach_irq_state = Arc::new(FanTachIrqState {
        seq: AtomicU64::new(0),
        last_raw_ticks: AtomicU32::new(0),
        no_tach: AtomicBool::new(false),
    });

    let mut mapped_irq = None;
    if let Some(ref io) = fan_io {
        // Ensure tachometer IRQ starts disarmed and cleared.
        let _ = io.write_once(REG_FAN_INT, &FAN_INT_CLR);

        if let Some(source) = tach_irq_source
            && let Some(irq_chip) = IRQ_CHIP.get()
            && let Ok(irq_line) = IrqLine::alloc()
            && let Ok(mut mapped) = irq_chip.map_fdt_pin_to(source, irq_line)
        {
            let isr_io = io.clone();
            let isr_state = Arc::clone(&tach_irq_state);
            mapped.on_active(move |_| {
                let status = isr_io.read_once::<u32>(REG_FAN_INT).unwrap_or(0);
                if (status & FAN_INT_PENDING_MASK) == FAN_INT_PENDING_MASK {
                    let raw = isr_io.read_once::<u32>(REG_FAN_RPM).unwrap_or(0);
                    // Clear interrupt AND disarm bit 0 so no idle IRQ storm occurs.
                    let _ = isr_io.write_once(REG_FAN_INT, &FAN_INT_CLR);
                    let unsupported = (status & FAN_INT_NO_TACH) != 0;
                    isr_state.no_tach.store(unsupported, Ordering::Release);
                    if !unsupported {
                        isr_state.last_raw_ticks.store(raw, Ordering::Release);
                    }
                    isr_state.seq.fetch_add(1, Ordering::AcqRel);
                } else {
                    let _ = isr_io.write_once(REG_FAN_INT, &FAN_INT_CLR);
                }
            });
            mapped_irq = Some(mapped);
        }
    }

    let fan = Arc::new(Eic7700FanCooling {
        pwm_io,
        pwm_channel,
        pwm_period_ns,
        pwm_inverted,
        fan_io,
        ppr,
        syscfg_clk_hz,
        tach_irq_state,
        has_tach_irq: mapped_irq.is_some(),
        _tach_irq_line: mapped_irq,
        cur_state: AtomicU32::new(1),
        hw_lock: Mutex::new(()),
    });

    // Apply safe baseline cooling state 1 (45%) before handing off to governor.
    let _ = fan.set_state(1);

    ostd::info!(
        "fan: probed pwm0@{:#x}(ch={}, period={}ns, inv={}, boot_ld1={}, boot_ld2={}, boot_ctrl={:#x}) + tach@{:#x}(irq={}, ppr={}, syscfg={}MHz)",
        pwm_base,
        pwm_channel,
        pwm_period_ns,
        pwm_inverted,
        init_ld1,
        init_ld2,
        init_ctrl,
        fan_base,
        fan.has_tach_irq,
        ppr,
        syscfg_clk_hz / 1_000_000,
    );

    Some(fan)
}

/// Computes `(low_ticks, high_ticks)` for `DWC_TIM_LD_CNT` (LOW width) and
/// `DWC_TIM_LD_CNT2` (HIGH width).
///
/// DesignWare Timers PWM emits LOW for `(LD_CNT + 1) * 10 ns` and HIGH for
/// `(LD_CNT2 + 1) * 10 ns`:
/// - Direct non-inverting fan header (`pwm_inverted == false`): fan speed
///   tracks HIGH duty on the SoC pin (`LD_CNT2` = `speed_pct`, `LD_CNT` = `100 - speed_pct`).
/// - Inverting PCB transistor (`pwm_inverted == true`, Milk-V Megrez): the
///   board transistor inverts the SoC pin, so fan speed tracks LOW duty on
///   the SoC pin (`LD_CNT` = `speed_pct`, `LD_CNT2` = `100 - speed_pct`).
const fn compute_dwc_pwm_ticks(period_ns: u64, speed_pct: u32, pwm_inverted: bool) -> (u32, u32) {
    let clamped_pct = if speed_pct < 10 {
        10
    } else if speed_pct > 99 {
        99
    } else {
        speed_pct
    };
    let low_pct = if pwm_inverted {
        clamped_pct
    } else {
        100 - clamped_pct
    };
    let low_ns = (period_ns * low_pct as u64) / 100;
    let high_ns = period_ns.saturating_sub(low_ns);

    let low_cnt = (low_ns + (DWC_CLK_PERIOD_NS / 2)) / DWC_CLK_PERIOD_NS;
    let high_cnt = (high_ns + (DWC_CLK_PERIOD_NS / 2)) / DWC_CLK_PERIOD_NS;
    let low_ticks = if low_cnt < 1 {
        0
    } else if low_cnt > u32::MAX as u64 {
        u32::MAX - 1
    } else {
        (low_cnt - 1) as u32
    };
    let high_ticks = if high_cnt < 1 {
        0
    } else if high_cnt > u32::MAX as u64 {
        u32::MAX - 1
    } else {
        (high_cnt - 1) as u32
    };
    (low_ticks, high_ticks)
}

impl Eic7700FanCooling {
    fn program_pwm_pct(&self, speed_pct: u32) -> Result<(), ThermalError> {
        let (low_ticks, high_ticks) =
            compute_dwc_pwm_ticks(self.pwm_period_ns, speed_pct, self.pwm_inverted);

        let ctrl_off = dwc_tim_ctrl(self.pwm_channel);
        let ld1_off = dwc_tim_ld_cnt(self.pwm_channel);
        let ld2_off = dwc_tim_ld_cnt2(self.pwm_channel);

        // Spec sequence: disable timer -> write LD_CNT & LD_CNT2 -> enable user+PWM mode.
        let cur_ctrl = self
            .pwm_io
            .read_once::<u32>(ctrl_off)
            .map_err(|_| ThermalError::IoError)?;
        self.pwm_io
            .write_once(ctrl_off, &(cur_ctrl & !DWC_TIM_CTRL_EN))
            .map_err(|_| ThermalError::IoError)?;
        self.pwm_io
            .write_once(ld1_off, &low_ticks)
            .map_err(|_| ThermalError::IoError)?;
        self.pwm_io
            .write_once(ld2_off, &high_ticks)
            .map_err(|_| ThermalError::IoError)?;

        let next_ctrl =
            DWC_TIM_CTRL_MODE_USER | DWC_TIM_CTRL_INT_MASK | DWC_TIM_CTRL_PWM | DWC_TIM_CTRL_EN;
        self.pwm_io
            .write_once(ctrl_off, &next_ctrl)
            .map_err(|_| ThermalError::IoError)?;

        Ok(())
    }

    fn measure_single_rpm_locked(&self, fan_io: &IoMem) -> Option<u32> {
        let before_seq = self.tach_irq_state.seq.load(Ordering::Acquire);
        let _ = fan_io.write_once(REG_FAN_INT, &FAN_INT_EN);

        let raw_ticks = if self.has_tach_irq {
            let start = read_tsc();
            let timeout = ms_to_tsc_ticks(FAN_RPM_TIMEOUT_MS);
            let mut completed = false;
            while read_tsc().wrapping_sub(start) < timeout {
                if self.tach_irq_state.seq.load(Ordering::Acquire) != before_seq {
                    completed = true;
                    break;
                }
                Task::yield_now();
            }
            if !completed {
                let _ = fan_io.write_once(REG_FAN_INT, &FAN_INT_CLR);
                return Some(0);
            }
            if self.tach_irq_state.no_tach.load(Ordering::Acquire) {
                return Some(0);
            }
            self.tach_irq_state.last_raw_ticks.load(Ordering::Acquire)
        } else {
            let start = read_tsc();
            let timeout = ms_to_tsc_ticks(FAN_RPM_TIMEOUT_MS);
            let mut raw = 0u32;
            let mut completed = false;
            while read_tsc().wrapping_sub(start) < timeout {
                let st = fan_io.read_once::<u32>(REG_FAN_INT).unwrap_or(0);
                if (st & FAN_INT_PENDING_MASK) == FAN_INT_PENDING_MASK {
                    raw = fan_io.read_once::<u32>(REG_FAN_RPM).unwrap_or(0);
                    let _ = fan_io.write_once(REG_FAN_INT, &FAN_INT_CLR);
                    if (st & FAN_INT_NO_TACH) != 0 {
                        return Some(0);
                    }
                    completed = true;
                    break;
                }
                Task::yield_now();
            }
            if !completed {
                let _ = fan_io.write_once(REG_FAN_INT, &FAN_INT_CLR);
                return Some(0);
            }
            raw
        };

        if raw_ticks == 0 {
            return Some(0);
        }
        let denom = u64::from(self.ppr).saturating_mul(u64::from(raw_ticks));
        if denom == 0 {
            return Some(0);
        }
        let numer = 60u64.saturating_mul(self.syscfg_clk_hz);
        let rpm = (numer.saturating_add(denom / 2)) / denom;
        if rpm > u64::from(FAN_RPM_MAX_VALID) {
            return None;
        }
        Some(rpm as u32)
    }
}

impl CoolingDevice for Eic7700FanCooling {
    fn name(&self) -> &str {
        "fan_control"
    }

    fn cooling_type(&self) -> &str {
        "pwm-fan"
    }

    fn max_state(&self) -> u32 {
        (STATE_DUTY_PCT.len() - 1) as u32
    }

    fn cur_state(&self) -> u32 {
        self.cur_state.load(Ordering::Acquire)
    }

    fn set_state(&self, state: u32) -> Result<(), ThermalError> {
        let Some(&pct) = STATE_DUTY_PCT.get(state as usize) else {
            return Err(ThermalError::InvalidArgument);
        };
        let _guard = self.hw_lock.lock();
        self.program_pwm_pct(pct)?;
        self.cur_state.store(state, Ordering::Release);
        Ok(())
    }

    fn read_rpm(&self) -> Option<u32> {
        let fan_io = self.fan_io.as_ref()?;
        let _guard = self.hw_lock.lock();

        let mut samples = [0u32; FAN_RPM_SAMPLE_COUNT];
        let mut count = 0usize;
        for _ in 0..FAN_RPM_SAMPLE_COUNT {
            if let Some(rpm) = self.measure_single_rpm_locked(fan_io) {
                if rpm == 0 {
                    return Some(0);
                }
                samples[count] = rpm;
                count += 1;
            }
            delay_us(5_000);
        }
        if count == 0 {
            return Some(0);
        }
        // Sort small sample array and take median to reject single-pulse glitches.
        samples[..count].sort_unstable();
        Some(samples[count / 2])
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::{DEFAULT_PWM_PERIOD_NS, compute_dwc_pwm_ticks};

    #[ktest]
    fn dwc_pwm_polarity_monotonicity() {
        // Milk-V Megrez (`pwm_inverted == true`): higher speed -> larger LOW ticks (`LD_CNT`).
        let (low_idle, high_idle) = compute_dwc_pwm_ticks(DEFAULT_PWM_PERIOD_NS, 15, true);
        let (low_full, high_full) = compute_dwc_pwm_ticks(DEFAULT_PWM_PERIOD_NS, 98, true);
        assert_eq!((low_idle, high_idle), (1_499, 8_499));
        assert_eq!((low_full, high_full), (9_799, 199));
        assert!(low_full > low_idle);

        // Non-inverting board (`pwm_inverted == false`): higher speed -> larger HIGH ticks (`LD_CNT2`).
        let (low_idle_n, high_idle_n) = compute_dwc_pwm_ticks(DEFAULT_PWM_PERIOD_NS, 15, false);
        let (low_full_n, high_full_n) = compute_dwc_pwm_ticks(DEFAULT_PWM_PERIOD_NS, 98, false);
        assert_eq!((low_idle_n, high_idle_n), (8_499, 1_499));
        assert_eq!((low_full_n, high_full_n), (199, 9_799));
        assert!(high_full_n > high_idle_n);
    }
}

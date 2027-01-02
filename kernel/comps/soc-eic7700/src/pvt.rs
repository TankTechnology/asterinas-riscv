// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700 / EIC7700X PVT (Process-Voltage-Temperature) sensor driver.
//!
//! Register map, initialization sequence, and integer polynomial formulas match
//! RockOS Linux `drivers/hwmon/eswin_pvt.{c,h}`:
//! - `pvt0 @ 0x50b0_0000` (`eswin,eswin-pvt-cpu`, IRQ 349): SoC CPU cluster die
//! - `pvt1 @ 0x5236_0000` (`eswin,eswin-pvt-ddr`, IRQ 350): SoC DDR die

use alloc::{sync::Arc, vec::Vec};
use core::{
    fmt,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
};

use aster_thermal::{ThermalError, ThermalSensor};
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
    LSP_CLK_EN0_PVT_PCLK, LSP_CLK_EN1_PVT0_CLK, LSP_CLK_EN1_PVT1_CLK, SW_PVT_RST_N_0,
    SW_PVT_RST_N_1, delay_us, fdt_irq_source, fdt_node_is_okay, ms_to_tsc_ticks, platform,
};

// ESWIN PVT register offsets (`eswin_pvt.h`)
const PVT_MMIO_WINDOW: usize = 0x100;
const PVT_MODE: usize = 0x08;
const PVT_ENA: usize = 0x0c;
const PVT_INT: usize = 0x10;
const PVT_DATA: usize = 0x14;

const PVT_MODE_MASK: u32 = 0x7;
const PVT_CTRL_MODE_TEMP: u32 = 0x0;
const PVT_CTRL_MODE_VOLT: u32 = 0x4;

const PVT_ENA_EN: u32 = 1 << 0;
const PVT_INT_CLR: u32 = 1 << 1;
const PVT_DATA_OUT_MASK: u32 = 0x3ff;

const PVT_TEMP_MIN_MC: i32 = -40_000;
const PVT_TEMP_MAX_MC: i32 = 125_000;
const PVT_CONVERSION_TIMEOUT_MS: u64 = 50;

struct PvtIrqState {
    completed_seq: AtomicU64,
    last_raw: AtomicU32,
}

/// Hardware driver for a single EIC7700X PVT sensor (`pvt0` CPU or `pvt1` DDR).
pub(crate) struct Eic7700PvtSensor {
    name: &'static str,
    sensor_type: &'static str,
    io: IoMem,
    irq_state: Arc<PvtIrqState>,
    has_irq: bool,
    _irq_line: Option<MappedIrqLine>,
    iface_lock: Mutex<()>,
}

impl fmt::Debug for Eic7700PvtSensor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Eic7700PvtSensor")
            .field("name", &self.name)
            .field("sensor_type", &self.sensor_type)
            .field("has_irq", &self.has_irq)
            .finish()
    }
}

struct PvtSpec {
    compatible: &'static str,
    name: &'static str,
    sensor_type: &'static str,
    default_base: usize,
    clk_en1_bit: u32,
    rst_bit: u32,
}

const PVT_SPECS: &[PvtSpec] = &[
    PvtSpec {
        compatible: "eswin,eswin-pvt-cpu",
        name: "pvt0",
        sensor_type: "cpu-thermal",
        default_base: 0x50b0_0000,
        clk_en1_bit: LSP_CLK_EN1_PVT0_CLK,
        rst_bit: SW_PVT_RST_N_0,
    },
    PvtSpec {
        compatible: "eswin,eswin-pvt-ddr",
        name: "pvt1",
        sensor_type: "ddr-thermal",
        default_base: 0x5236_0000,
        clk_en1_bit: LSP_CLK_EN1_PVT1_CLK,
        rst_bit: SW_PVT_RST_N_1,
    },
];

/// Probes all enabled EIC7700X PVT sensors advertised in the boot device tree.
pub(crate) fn probe_all() -> Vec<Arc<Eic7700PvtSensor>> {
    let Some(tree) = DEVICE_TREE.get() else {
        return Vec::new();
    };

    let mut sensors = Vec::new();
    for spec in PVT_SPECS {
        let Some(node) = tree.find_compatible(&[spec.compatible]) else {
            continue;
        };
        if !fdt_node_is_okay(&node) {
            continue;
        }
        let base = node
            .reg()
            .and_then(|mut regs| regs.next())
            .map(|r| r.starting_address as usize)
            .unwrap_or(spec.default_base);
        let irq_source = fdt_irq_source(tree, &node);

        match Eic7700PvtSensor::init(spec, base, irq_source) {
            Ok(sensor) => {
                let sample_info = sensor.read_temp_mc();
                let volt_info = sensor.read_voltage_mv();
                ostd::info!(
                    "pvt: probed {} ({}) @ {:#x} irq={} temp={:?}mC volt={:?}mV",
                    sensor.name,
                    sensor.sensor_type,
                    base,
                    sensor.has_irq,
                    sample_info,
                    volt_info
                );
                sensors.push(sensor);
            }
            Err(err) => {
                ostd::warn!(
                    "pvt: failed to initialize {} @ {:#x}: {:?}",
                    spec.name,
                    base,
                    err
                );
            }
        }
    }
    sensors
}

fn pvt_update(io: &IoMem, offset: usize, mask: u32, data: u32) -> Result<u32, ThermalError> {
    let old = io
        .read_once::<u32>(offset)
        .map_err(|_| ThermalError::IoError)?;
    let next = (old & !mask) | (data & mask);
    io.write_once(offset, &next)
        .map_err(|_| ThermalError::IoError)?;
    Ok(old & mask)
}

impl Eic7700PvtSensor {
    fn init(
        spec: &PvtSpec,
        base: usize,
        irq_source: Option<ostd::arch::irq::InterruptSourceInFdt>,
    ) -> Result<Arc<Self>, ThermalError> {
        let plat = platform();
        if !plat.enable_lsp_clk_en0(LSP_CLK_EN0_PVT_PCLK) {
            ostd::warn!("pvt: LSP_CLK_EN0 unavailable for {}", spec.name);
        }
        if !plat.enable_lsp_clk_en1(spec.clk_en1_bit) {
            ostd::warn!("pvt: LSP_CLK_EN1 unavailable for {}", spec.name);
        }
        if !plat.pulse_pvt_reset(spec.rst_bit) {
            ostd::warn!("pvt: PVT_RST_CTRL unavailable for {}", spec.name);
        }

        let io = IoMem::acquire(base..base + PVT_MMIO_WINDOW).map_err(|_| ThermalError::IoError)?;

        // Match `eswin_pvt_init_iface`: disable conversion, clear pending IRQ,
        // flush stale data register, select temperature mode as default.
        let _ = pvt_update(&io, PVT_ENA, PVT_ENA_EN, 0)?;
        let _ = pvt_update(&io, PVT_INT, PVT_INT_CLR, PVT_INT_CLR)?;
        let _ = io.read_once::<u32>(PVT_DATA);
        let _ = pvt_update(&io, PVT_MODE, PVT_MODE_MASK, PVT_CTRL_MODE_TEMP)?;

        // One-shot power check matching `eswin_pvt_check_pwr` (PVT_TOUT_MIN = 333 us).
        let _ = pvt_update(&io, PVT_ENA, PVT_ENA_EN, PVT_ENA_EN)?;
        let _ = io.read_once::<u32>(PVT_DATA);
        delay_us(700);
        let _ = io.read_once::<u32>(PVT_DATA);
        let _ = pvt_update(&io, PVT_ENA, PVT_ENA_EN, 0)?;
        let _ = pvt_update(&io, PVT_INT, PVT_INT_CLR, PVT_INT_CLR)?;

        let irq_state = Arc::new(PvtIrqState {
            completed_seq: AtomicU64::new(0),
            last_raw: AtomicU32::new(0),
        });

        let mut mapped_irq = None;
        if let Some(source) = irq_source
            && let Some(irq_chip) = IRQ_CHIP.get()
            && let Ok(irq_line) = IrqLine::alloc()
            && let Ok(mut mapped) = irq_chip.map_fdt_pin_to(source, irq_line)
        {
            let isr_io = io.clone();
            let isr_state = Arc::clone(&irq_state);
            mapped.on_active(move |_| {
                // Disable conversion and clear level-triggered IRQ immediately
                // so a single conversion cannot re-trigger while the caller wakes.
                if let Ok(ena) = isr_io.read_once::<u32>(PVT_ENA) {
                    let _ = isr_io.write_once(PVT_ENA, &(ena & !PVT_ENA_EN));
                }
                if let Ok(intr) = isr_io.read_once::<u32>(PVT_INT) {
                    let _ = isr_io.write_once(PVT_INT, &(intr | PVT_INT_CLR));
                }
                let raw = isr_io.read_once::<u32>(PVT_DATA).unwrap_or(0) & PVT_DATA_OUT_MASK;
                isr_state.last_raw.store(raw, Ordering::Release);
                isr_state.completed_seq.fetch_add(1, Ordering::AcqRel);
            });
            mapped_irq = Some(mapped);
        }

        let has_irq = mapped_irq.is_some();
        Ok(Arc::new(Self {
            name: spec.name,
            sensor_type: spec.sensor_type,
            io,
            irq_state,
            has_irq,
            _irq_line: mapped_irq,
            iface_lock: Mutex::new(()),
        }))
    }

    fn sample_raw(&self, mode: u32) -> Result<u32, ThermalError> {
        let _guard = self.iface_lock.lock();

        // Ensure conversion is stopped and mode is configured before arming.
        let _ = pvt_update(&self.io, PVT_ENA, PVT_ENA_EN, 0)?;
        let _ = pvt_update(&self.io, PVT_MODE, PVT_MODE_MASK, mode)?;
        let _ = pvt_update(&self.io, PVT_INT, PVT_INT_CLR, PVT_INT_CLR)?;

        let before_seq = self.irq_state.completed_seq.load(Ordering::Acquire);
        let _ = pvt_update(&self.io, PVT_ENA, PVT_ENA_EN, PVT_ENA_EN)?;

        let raw = if self.has_irq {
            let start = read_tsc();
            let timeout_ticks = ms_to_tsc_ticks(PVT_CONVERSION_TIMEOUT_MS);
            let mut got_irq = false;
            while read_tsc().wrapping_sub(start) < timeout_ticks {
                if self.irq_state.completed_seq.load(Ordering::Acquire) != before_seq {
                    got_irq = true;
                    break;
                }
                Task::yield_now();
            }
            if got_irq {
                self.irq_state.last_raw.load(Ordering::Acquire)
            } else {
                // Fallback read in case IRQ was masked; fail if register is zero.
                let fallback = self
                    .io
                    .read_once::<u32>(PVT_DATA)
                    .map_err(|_| ThermalError::IoError)?
                    & PVT_DATA_OUT_MASK;
                let _ = pvt_update(&self.io, PVT_ENA, PVT_ENA_EN, 0);
                let _ = pvt_update(&self.io, PVT_INT, PVT_INT_CLR, PVT_INT_CLR);
                if fallback == 0 {
                    return Err(ThermalError::Timeout);
                }
                fallback
            }
        } else {
            // Polling mode (when PLIC mapping is unavailable): wait 2 ms (> 6 * PVT_TOUT_MIN).
            delay_us(2_000);
            self.io
                .read_once::<u32>(PVT_DATA)
                .map_err(|_| ThermalError::IoError)?
                & PVT_DATA_OUT_MASK
        };

        let _ = pvt_update(&self.io, PVT_ENA, PVT_ENA_EN, 0);
        let _ = pvt_update(&self.io, PVT_INT, PVT_INT_CLR, PVT_INT_CLR);

        if raw == 0 {
            return Err(ThermalError::Timeout);
        }
        Ok(raw)
    }
}

impl ThermalSensor for Eic7700PvtSensor {
    fn name(&self) -> &str {
        self.name
    }

    fn sensor_type(&self) -> &str {
        self.sensor_type
    }

    fn read_temp_mc(&self) -> Result<i32, ThermalError> {
        let raw = self.sample_raw(PVT_CTRL_MODE_TEMP)?;
        let temp_mc = pvt_raw_to_temp_mc(raw);
        if !(PVT_TEMP_MIN_MC..=PVT_TEMP_MAX_MC).contains(&temp_mc) {
            return Err(ThermalError::IoError);
        }
        Ok(temp_mc)
    }

    fn read_voltage_mv(&self) -> Option<u32> {
        let raw = self.sample_raw(PVT_CTRL_MODE_VOLT).ok()?;
        let mv = pvt_raw_to_volt_mv(raw);
        (400..=1_500).contains(&mv).then_some(mv)
    }
}

/// Linux `mult_frac(x, numer, denom)` integer helper.
const fn mult_frac(x: i64, numer: i64, denom: i64) -> i64 {
    let quot = x / denom;
    let rem = x % denom;
    quot * numer + (rem * numer) / denom
}

/// Converts a 10-bit ESWIN PVT temperature reading `N` into millidegrees
/// Celsius (`mC`), matching RockOS `drivers/hwmon/eswin_pvt.c::poly_N_to_temp`.
pub(crate) const fn pvt_raw_to_temp_mc(raw: u32) -> i32 {
    const TERMS: &[(u32, i64, i64, i64)] = &[
        (4, -18_439, 1_000, 1),
        (3, 80_705, 1_000, 1),
        (2, -185_010, 1_000, 1),
        (1, 328_430, 1_000, 1),
        (0, -48_690, 1, 1),
    ];
    let n = raw as i64;
    let mut sum = 0i64;
    let mut idx = 0;
    while idx < TERMS.len() {
        let (deg, coef, div, leftover) = TERMS[idx];
        let mut tmp = coef;
        let mut d = 0;
        while d < deg {
            tmp = mult_frac(tmp, n, div);
            d += 1;
        }
        sum += tmp / leftover;
        idx += 1;
    }
    sum as i32
}

/// Converts a 10-bit ESWIN PVT voltage reading `N` into millivolts (`mV`),
/// matching RockOS `drivers/hwmon/eswin_pvt.c::poly_N_to_volt`.
pub(crate) const fn pvt_raw_to_volt_mv(raw: u32) -> u32 {
    let n = raw as i64;
    let term1 = mult_frac(100_000, n, 13_905);
    let term0 = 57_685_000 / 13_905;
    let mv = (term1 + term0) / 10;
    if mv < 0 { 0 } else { mv as u32 }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::{pvt_raw_to_temp_mc, pvt_raw_to_volt_mv};

    #[ktest]
    fn pvt_polynomial_calibration_anchors() {
        // RockOS `eswin_pvt.c` documented domain:
        //   N in [27, 771]  -> T in [-40000, 125000] mC
        //   N in [424, 646] -> V in [720, 880] mV
        let t_low = pvt_raw_to_temp_mc(27);
        let t_mid = pvt_raw_to_temp_mc(350);
        let t_high = pvt_raw_to_temp_mc(771);
        assert!((-41_000..=-39_000).contains(&t_low), "t_low={t_low}");
        assert!((46_000..=47_500).contains(&t_mid), "t_mid={t_mid}");
        assert!((124_000..=126_000).contains(&t_high), "t_high={t_high}");
        assert!(t_low < t_mid && t_mid < t_high);

        let v_low = pvt_raw_to_volt_mv(424);
        let v_mid = pvt_raw_to_volt_mv(580);
        let v_high = pvt_raw_to_volt_mv(646);
        assert!((718..=722).contains(&v_low), "v_low={v_low}");
        assert!((828..=834).contains(&v_mid), "v_mid={v_mid}");
        assert!((878..=882).contains(&v_high), "v_high={v_high}");
    }
}

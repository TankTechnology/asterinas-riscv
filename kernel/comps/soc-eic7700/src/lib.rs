// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700 / EIC7700X SoC platform support component (Milk-V Megrez).
//!
//! Lives outside `aster-core` in Asterinas Layer 2 (`kernel/comps/`) and is
//! linked only when selected by the assembler crate (`kernel/Cargo.toml`).
//! Registers:
//! - SoC-specific DMA cache/uncached-alias hooks, boot-reserved MMZ pools, and
//!   `/dev/dma_heap/mmz_*` + `/dev/mmz_vb` devices into `aster-dmabuf`.
//! - EIC7700X PVT temperature/voltage sensors (`pvt0` CPU, `pvt1` DDR), DWC
//!   PWM0 + fan tachometer cooling device, and SiFive P550 CPU OPP controller
//!   into the hardware-agnostic `aster-thermal` subsystem.
//! - Synopsys DesignWare APB I2C masters (`d0_i2c0`, `d0_aon_i2c0`, `d0_aon_i2c1`)
//!   into `aster-i2c`, powering the battery-backed `PCF8563` + on-chip `die0_rtc`
//!   (`/dev/rtc*`), 4x TI `INA226` board rail power monitors (`/sys/class/hwmon/`),
//!   and the `ES8388` + `I2S1` 3.5mm analog audio jack.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

#[macro_use]
extern crate ostd_pod;

macro_rules! __log_prefix {
    () => {
        "soc-eic7700: "
    };
}

#[cfg(target_arch = "riscv64")]
mod clk;
mod dma;
#[cfg(target_arch = "riscv64")]
mod dw_i2c;
#[cfg(target_arch = "riscv64")]
mod es8388;
#[cfg(target_arch = "riscv64")]
mod fan;
#[cfg(target_arch = "riscv64")]
mod i2s0;
#[cfg(target_arch = "riscv64")]
mod ina226;
#[cfg(target_arch = "riscv64")]
mod opp;
#[cfg(target_arch = "riscv64")]
mod platform;
#[cfg(target_arch = "riscv64")]
mod pvt;
#[cfg(target_arch = "riscv64")]
mod rtc;

use component::{ComponentInitError, init_component};

/// Sets clock-enable bits in `LSP_CLK_EN1` (`0x5182_8204`) on EIC7700 SoCs.
///
/// Exposed for sibling Layer 2 EIC7700 peripheral drivers (such as mailbox
/// clocks for `aster-dsp-eic7700` and `aster-npu-eic7700`).
#[cfg(target_arch = "riscv64")]
pub fn enable_lsp_clk_en1(mask: u32) -> bool {
    clk::enable_lsp_clk_en1(mask)
}

/// Returns the shared Synopsys DW-HDMI (`0x502a_0000`) MMIO register window
/// when enabled in the device tree. Shared safely between `aster-soc-eic7700`'s
/// I2S0 HDMI audio backend and `aster-display-eic7700`'s DW-HDMI modesetter.
#[cfg(target_arch = "riscv64")]
pub fn shared_hdmi_regs() -> Option<&'static ostd::sync::Mutex<ostd::io::IoMem>> {
    platform::shared_hdmi_regs()
}

/// Returns `true` when running on an EIC7700 / Win2030 SoC according to the
/// boot device tree. On QEMU or non-EIC7700 boards this returns `false` so no
/// SoC memory pools, sensors, I2C buses, or device nodes are created.
pub fn is_eic7700_soc() -> bool {
    #[cfg(target_arch = "riscv64")]
    {
        let Some(fdt) = ostd::arch::boot::DEVICE_TREE.get() else {
            return false;
        };
        const EIC7700_COMPATIBLES: &[&str] = &[
            "eswin,eic7700-clock",
            "eswin,npu",
            "eswin,video-decoder0",
            "eswin-dsp",
        ];
        fdt.find_compatible(EIC7700_COMPATIBLES).is_some()
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        false
    }
}

#[cfg(target_arch = "riscv64")]
fn init_thermal_and_opp() {
    use alloc::{sync::Arc, vec};

    use aster_thermal::{
        CoolingBinding, ThermalTrip, ThermalTripType, bind_zone_cooling, register_cooling_device,
        register_opp_controller, register_thermal_zone,
    };

    let sensors = pvt::probe_all();
    let fan_entry = fan::probe().map(|fan_dev| register_cooling_device(fan_dev));

    for sensor in sensors {
        let trips = vec![
            ThermalTrip::new(ThermalTripType::Active, 45_000, 3_000),
            ThermalTrip::new(ThermalTripType::Active, 55_000, 3_000),
            ThermalTrip::new(ThermalTripType::Active, 65_000, 3_000),
            ThermalTrip::new(ThermalTripType::Active, 75_000, 3_000),
            ThermalTrip::new(ThermalTripType::Critical, 95_000, 0),
        ];
        let zone = register_thermal_zone(Arc::clone(&sensor) as _, trips);
        if let Some(ref cooler) = fan_entry {
            for (trip_index, target_state) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
                let _ = bind_zone_cooling(CoolingBinding {
                    zone_id: zone.id(),
                    cooling_id: cooler.id(),
                    trip_index,
                    target_state,
                });
            }
        }
    }

    if let Some(cpu_opp) = opp::Eic7700CpuOpp::probe() {
        register_opp_controller(cpu_opp);
    }
}

#[cfg(target_arch = "riscv64")]
fn init_i2c_peripherals() {
    dw_i2c::probe_all();
    rtc::probe_all();
    ina226::probe_all();
    es8388::probe_and_register();
}

#[init_component(kthread)]
fn init_kthread() -> Result<(), ComponentInitError> {
    if !is_eic7700_soc() {
        return Ok(());
    }
    #[cfg(target_arch = "riscv64")]
    clk::init_if_supported();
    dma::init_platform_dma_and_pools();
    #[cfg(target_arch = "riscv64")]
    i2s0::probe_and_register();
    Ok(())
}

#[init_component(process)]
fn init_process() -> Result<(), ComponentInitError> {
    if !is_eic7700_soc() {
        return Ok(());
    }
    dma::register_eic7700_heap_devices();
    #[cfg(target_arch = "riscv64")]
    {
        init_thermal_and_opp();
        init_i2c_peripherals();
    }
    Ok(())
}

// SPDX-License-Identifier: MPL-2.0

//! TI `INA226` precision voltage/current/power monitor driver on `d0_aon_i2c1`
//! (`0x5183_8000`), matching RockOS Linux `drivers/hwmon/ina2xx.c`.
//!
//! Milk-V Megrez board rails (`eic7700-milkv-megrez.dts`, `shunt-resistor = 1000 uOhm`):
//! - `0x45`: `cpu_vdd`
//! - `0x44`: `soc_vdd`
//! - `0x41`: `lpddr_vdd`
//! - `0x48`: `dc_vdd` (main 12 V DC board power input)

use alloc::sync::Arc;
use core::fmt;

use aster_i2c::{I2cBus, find_bus};
use aster_thermal::{PowerSensor, ThermalError, register_power_sensor};
use ostd::sync::Mutex;

use crate::dw_i2c::{BUS_ID_AON_I2C1, BUS_ID_LSP_I2C1};

// Einno ES5340 PMBus/I2C NPU VDD PMIC on `d0_i2c1` (`0x0f`, RockOS `es5340.c`)
const ES5340_ADDR: u16 = 0x0f;
const ES5340_CMD_READ_VIN: u8 = 0x88;
const ES5340_CMD_READ_VOUT: u8 = 0x8b;
const ES5340_CMD_READ_IOUT: u8 = 0x8c;
const ES5340_CMD_READ_TEMP: u8 = 0x8d;
const ES5340_VIN_LSB_MV: u32 = 8;
const ES5340_IOUT_MASK: u16 = 0x03ff;
const ES5340_IOUT_LSB_MA: i32 = 31;
const ES5340_TEMP_MASK: u16 = 0x01ff;

// TI INA226 register addresses (`ina2xx.c`)
const INA226_REG_CONFIG: u8 = 0x00;
const INA226_REG_BUS_VOLTAGE: u8 = 0x02;
const INA226_REG_POWER: u8 = 0x03;
const INA226_REG_CURRENT: u8 = 0x04;
const INA226_REG_CALIBRATION: u8 = 0x05;
const INA226_REG_MFG_ID: u8 = 0xfe;
const INA226_REG_DIE_ID: u8 = 0xff;

const INA226_CONFIG_DEFAULT: u16 = 0x4527; // 16-sample averaging, continuous shunt+bus
const INA226_CALIBRATION_VALUE: u16 = 2048;
const INA226_MFG_ID_TI: u16 = 0x5449; // "TI"
const INA226_DIE_ID_MASK: u16 = 0xfff0;
const INA226_DIE_ID_226: u16 = 0x2260;

// Exact RockOS `ina2xx_config[ina226]` constants
const INA226_SHUNT_DIV: u64 = 400;
const INA226_BUS_VOLTAGE_LSB_UV: u64 = 1_250;
const INA226_POWER_LSB_FACTOR: u64 = 25;

struct RailSpec {
    addr: u16,
    label: &'static str,
    shunt_uohm: u32,
}

const MEGREZ_INA226_RAILS: &[RailSpec] = &[
    RailSpec {
        addr: 0x48,
        label: "dc_vdd",
        shunt_uohm: 1_000,
    },
    RailSpec {
        addr: 0x45,
        label: "cpu_vdd",
        shunt_uohm: 1_000,
    },
    RailSpec {
        addr: 0x44,
        label: "soc_vdd",
        shunt_uohm: 1_000,
    },
    RailSpec {
        addr: 0x41,
        label: "lpddr_vdd",
        shunt_uohm: 1_000,
    },
];

/// Converts `(shunt_uohm)` into `(current_lsb_uA, power_lsb_uW)` using RockOS
/// `ina2xx_set_shunt` integer rounding.
pub(crate) const fn ina226_lsb_from_shunt(shunt_uohm: u32) -> (u64, u64) {
    let dividend = 1_000_000_000u64 / INA226_SHUNT_DIV; // 2_500_000
    let shunt = if shunt_uohm == 0 {
        1_000
    } else {
        shunt_uohm as u64
    };
    let current_lsb_ua = (dividend + shunt / 2) / shunt;
    let power_lsb_uw = INA226_POWER_LSB_FACTOR * current_lsb_ua;
    (current_lsb_ua, power_lsb_uw)
}

pub(crate) const fn ina226_raw_to_bus_mv(raw: u16) -> u32 {
    let uv = (raw as u64) * INA226_BUS_VOLTAGE_LSB_UV;
    ((uv + 500) / 1_000) as u32
}

pub(crate) const fn ina226_raw_to_current_ma(raw: u16, current_lsb_ua: u64) -> i32 {
    let signed = raw as i16 as i64;
    let ua = signed * (current_lsb_ua as i64);
    let rounded = if ua >= 0 {
        (ua + 500) / 1_000
    } else {
        (ua - 500) / 1_000
    };
    rounded as i32
}

pub(crate) const fn ina226_raw_to_power_uw(raw: u16, power_lsb_uw: u64) -> u64 {
    (raw as u64) * power_lsb_uw
}

/// Hardware driver for a single TI INA226 rail monitor.
pub(crate) struct Ina226Sensor {
    bus: Arc<dyn I2cBus>,
    addr: u16,
    label: &'static str,
    shunt_uohm: u32,
    current_lsb_ua: u64,
    power_lsb_uw: u64,
    lock: Mutex<()>,
}

impl fmt::Debug for Ina226Sensor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ina226Sensor")
            .field("label", &self.label)
            .field("addr", &self.addr)
            .field("shunt_uohm", &self.shunt_uohm)
            .finish()
    }
}

impl Ina226Sensor {
    fn ensure_calibrated_locked(&self) -> Result<(), ThermalError> {
        let cal = self
            .bus
            .read_reg_be16(self.addr, INA226_REG_CALIBRATION)
            .map_err(|_| ThermalError::IoError)?;
        if cal == 0 {
            self.bus
                .write_reg_be16(self.addr, INA226_REG_CONFIG, INA226_CONFIG_DEFAULT)
                .map_err(|_| ThermalError::IoError)?;
            self.bus
                .write_reg_be16(self.addr, INA226_REG_CALIBRATION, INA226_CALIBRATION_VALUE)
                .map_err(|_| ThermalError::IoError)?;
        }
        Ok(())
    }
}

impl PowerSensor for Ina226Sensor {
    fn name(&self) -> &str {
        "ina226"
    }

    fn label(&self) -> &str {
        self.label
    }

    fn read_bus_mv(&self) -> Result<u32, ThermalError> {
        let _guard = self.lock.lock();
        let raw = self
            .bus
            .read_reg_be16(self.addr, INA226_REG_BUS_VOLTAGE)
            .map_err(|_| ThermalError::IoError)?;
        Ok(ina226_raw_to_bus_mv(raw))
    }

    fn read_current_ma(&self) -> Result<i32, ThermalError> {
        let _guard = self.lock.lock();
        self.ensure_calibrated_locked()?;
        let raw = self
            .bus
            .read_reg_be16(self.addr, INA226_REG_CURRENT)
            .map_err(|_| ThermalError::IoError)?;
        Ok(ina226_raw_to_current_ma(raw, self.current_lsb_ua))
    }

    fn read_power_uw(&self) -> Result<u64, ThermalError> {
        let _guard = self.lock.lock();
        self.ensure_calibrated_locked()?;
        let raw = self
            .bus
            .read_reg_be16(self.addr, INA226_REG_POWER)
            .map_err(|_| ThermalError::IoError)?;
        Ok(ina226_raw_to_power_uw(raw, self.power_lsb_uw))
    }

    fn shunt_resistor_uohm(&self) -> Option<u32> {
        Some(self.shunt_uohm)
    }
}

/// Einno ES5340 PMIC rail monitor on `d0_i2c1:0x0f` (`npu_vdd` + `supply_vdd`).
pub(crate) struct Es5340Sensor {
    bus: Arc<dyn I2cBus>,
    addr: u16,
    lock: Mutex<()>,
}

impl fmt::Debug for Es5340Sensor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Es5340Sensor")
            .field("addr", &self.addr)
            .finish()
    }
}

impl Es5340Sensor {
    fn read_le16(&self, cmd: u8) -> Result<u16, ThermalError> {
        let mut buf = [0u8; 2];
        self.bus
            .read_regs(self.addr, cmd, &mut buf)
            .map_err(|_| ThermalError::IoError)?;
        Ok(u16::from_le_bytes(buf))
    }

    fn read_vout_mv(&self) -> Result<u32, ThermalError> {
        Ok(u32::from(self.read_le16(ES5340_CMD_READ_VOUT)?))
    }

    fn read_vin_mv(&self) -> Result<u32, ThermalError> {
        Ok(u32::from(self.read_le16(ES5340_CMD_READ_VIN)?) * ES5340_VIN_LSB_MV)
    }

    fn read_iout_ma(&self) -> Result<i32, ThermalError> {
        let raw = self.read_le16(ES5340_CMD_READ_IOUT)? & ES5340_IOUT_MASK;
        Ok(i32::from(raw) * ES5340_IOUT_LSB_MA)
    }

    fn read_temp_c(&self) -> Result<u32, ThermalError> {
        Ok(u32::from(
            self.read_le16(ES5340_CMD_READ_TEMP)? & ES5340_TEMP_MASK,
        ))
    }
}

impl PowerSensor for Es5340Sensor {
    fn name(&self) -> &str {
        "es5340"
    }

    fn label(&self) -> &str {
        "npu_vdd"
    }

    fn read_bus_mv(&self) -> Result<u32, ThermalError> {
        let _guard = self.lock.lock();
        self.read_vout_mv()
    }

    fn read_current_ma(&self) -> Result<i32, ThermalError> {
        let _guard = self.lock.lock();
        self.read_iout_ma()
    }

    fn read_power_uw(&self) -> Result<u64, ThermalError> {
        let _guard = self.lock.lock();
        let mv = u64::from(self.read_vout_mv()?);
        let ma = self.read_iout_ma()?.max(0) as u64;
        // mV * mA = uW
        Ok(mv * ma)
    }
}

/// Probes onboard EIC7700 / Megrez power monitors (`ES5340` on `d0_i2c1` and
/// optional `INA226` rails on `d0_aon_i2c1`) and publishes them under
/// `/sys/class/hwmon/hwmon*`.
pub(crate) fn probe_all() {
    // 1. Einno ES5340 NPU VDD PMIC on `d0_i2c1:0x0f`.
    if let Some(bus) = find_bus(BUS_ID_LSP_I2C1) {
        let probe = Es5340Sensor {
            bus: Arc::clone(&bus),
            addr: ES5340_ADDR,
            lock: Mutex::new(()),
        };
        if let (Ok(vout), Ok(vin), Ok(iout), Ok(temp_c)) = (
            probe.read_vout_mv(),
            probe.read_vin_mv(),
            probe.read_iout_ma(),
            probe.read_temp_c(),
        ) {
            let uw = u64::from(vout) * (iout.max(0) as u64);
            let id = register_power_sensor(Arc::new(probe));
            ostd::info!(
                "hwmon: probed hwmon{} (es5340 npu_vdd @ d0_i2c1:0x0f) vin={}mV vout={}mV iout={}mA {}.{:03}W vrm_temp={}C",
                id,
                vin,
                vout,
                iout,
                uw / 1_000_000,
                (uw % 1_000_000) / 1_000,
                temp_c
            );
        }
    }

    // 2. Optional 4x TI INA226 rails on `d0_aon_i2c1` (populated on EVB/P550).
    let Some(bus) = find_bus(BUS_ID_AON_I2C1) else {
        return;
    };

    for rail in MEGREZ_INA226_RAILS {
        let Ok(cfg_before) = bus.read_reg_be16(rail.addr, INA226_REG_CONFIG) else {
            continue;
        };
        let mfg = bus.read_reg_be16(rail.addr, INA226_REG_MFG_ID).unwrap_or(0);
        let die = bus.read_reg_be16(rail.addr, INA226_REG_DIE_ID).unwrap_or(0);
        let is_ti = mfg == INA226_MFG_ID_TI && (die & INA226_DIE_ID_MASK) == INA226_DIE_ID_226;
        if !is_ti {
            ostd::info!(
                "ina226: {} @ aon_i2c1:{:#x} non-TI/compat IDs (cfg={:#x}, mfg={:#x}, die={:#x}), probing via config/cal",
                rail.label,
                rail.addr,
                cfg_before,
                mfg,
                die
            );
        }

        // Program standard 16-avg continuous mode and calibration = 2048.
        if let Err(err) = bus.write_reg_be16(rail.addr, INA226_REG_CONFIG, INA226_CONFIG_DEFAULT) {
            ostd::warn!(
                "ina226: {} @ aon_i2c1:{:#x} config write failed: {:?}",
                rail.label,
                rail.addr,
                err
            );
            continue;
        }
        let _ = bus.write_reg_be16(rail.addr, INA226_REG_CALIBRATION, INA226_CALIBRATION_VALUE);

        let (current_lsb_ua, power_lsb_uw) = ina226_lsb_from_shunt(rail.shunt_uohm);
        let sensor = Arc::new(Ina226Sensor {
            bus: Arc::clone(&bus),
            addr: rail.addr,
            label: rail.label,
            shunt_uohm: rail.shunt_uohm,
            current_lsb_ua,
            power_lsb_uw,
            lock: Mutex::new(()),
        });

        let mv = sensor.read_bus_mv().unwrap_or(0);
        let ma = sensor.read_current_ma().unwrap_or(0);
        let uw = sensor.read_power_uw().unwrap_or(0);
        let id = register_power_sensor(sensor);
        ostd::info!(
            "ina226: probed hwmon{} ({} @ aon_i2c1:{:#x}, mfg={:#x}, die={:#x}) {}mV {}mA {}.{:03}W",
            id,
            rail.label,
            rail.addr,
            mfg,
            die,
            mv,
            ma,
            uw / 1_000_000,
            (uw % 1_000_000) / 1_000
        );
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::{
        ina226_lsb_from_shunt, ina226_raw_to_bus_mv, ina226_raw_to_current_ma,
        ina226_raw_to_power_uw,
    };

    #[ktest]
    fn ina226_megrez_1mohm_math() {
        let (curr_lsb_ua, pwr_lsb_uw) = ina226_lsb_from_shunt(1_000);
        assert_eq!(curr_lsb_ua, 2_500);
        assert_eq!(pwr_lsb_uw, 62_500);

        // 12.000 V bus = 9600 * 1.25 mV
        assert_eq!(ina226_raw_to_bus_mv(9600), 12_000);
        // 1.000 A current = 400 * 2.5 mA
        assert_eq!(ina226_raw_to_current_ma(400, curr_lsb_ua), 1_000);
        // -0.250 A signed current
        assert_eq!(
            ina226_raw_to_current_ma((-100i16) as u16, curr_lsb_ua),
            -250
        );
        // 12.000 W power = 192 * 62.5 mW = 12_000_000 uW
        assert_eq!(ina226_raw_to_power_uw(192, pwr_lsb_uw), 12_000_000);
    }
}

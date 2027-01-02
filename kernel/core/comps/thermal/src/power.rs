// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic power-rail telemetry trait (`PowerSensor`) for hwmon.

use core::fmt;

use crate::ThermalError;

/// Hardware-agnostic voltage, current, and power telemetry sensor
/// (e.g., TI INA226 power monitors exposed under `/sys/class/hwmon/`).
pub trait PowerSensor: Send + Sync + fmt::Debug + 'static {
    /// Driver/device name exposed in `/sys/class/hwmon/hwmonN/name`
    /// (e.g., `"ina226"`).
    fn name(&self) -> &str;

    /// Human-readable power rail label exposed in `in1_label` / `power1_label`
    /// (e.g., `"cpu_vdd"`, `"soc_vdd"`, `"lpddr_vdd"`, `"dc_vdd"`).
    fn label(&self) -> &str;

    /// Reads bus voltage in millivolts (`mV`, Linux hwmon `in1_input`).
    fn read_bus_mv(&self) -> Result<u32, ThermalError>;

    /// Reads signed current in milliamps (`mA`, Linux hwmon `curr1_input`).
    fn read_current_ma(&self) -> Result<i32, ThermalError>;

    /// Reads instantaneous power in microwatts (`uW`, Linux hwmon `power1_input`).
    fn read_power_uw(&self) -> Result<u64, ThermalError>;

    /// Optional shunt resistance in micro-ohms (`uOhm`, Linux hwmon `shunt_resistor`).
    fn shunt_resistor_uohm(&self) -> Option<u32> {
        None
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic thermal management, cooling arbitration, and OPP framework.
//!
//! This crate lives in Asterinas Layer 4 (`kernel/core/comps/`) and contains
//! zero SoC- or architecture-specific code. Concrete platform crates in
//! Layer 2 (such as `aster-soc-eic7700`) implement [`ThermalSensor`],
//! [`CoolingDevice`], and [`OppController`] and register them here; Layer 3
//! (`aster-core`) exposes the registered instances via sysfs
//! (`/sys/class/thermal/` and `/sys/devices/system/cpu/cpufreq/`) and runs the
//! periodic step-wise governor loop when bindings exist.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

mod governor;
mod power;
mod registry;
#[cfg(ktest)]
mod tests;

use alloc::{sync::Arc, vec::Vec};
use core::{
    fmt,
    sync::atomic::{AtomicI32, AtomicU8, Ordering},
};

pub use self::{
    governor::{CoolingBinding, GovernorReport, StateTransition, StepWiseGovernor},
    power::PowerSensor,
    registry::{
        bind_zone_cooling, cooling_devices, evaluate_all, has_active_bindings, opp_controllers,
        power_sensors, register_cooling_device, register_opp_controller, register_power_sensor,
        register_thermal_zone, thermal_zones,
    },
};

/// Sentinel value stored in a zone's cached temperature before the first
/// successful reading.
pub const TEMP_UNAVAILABLE_MC: i32 = i32::MIN;

/// Error returned by thermal sensors, cooling devices, or OPP controllers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThermalError {
    /// Hardware conversion or measurement timed out.
    Timeout,
    /// MMIO or bus access failed.
    IoError,
    /// Caller supplied an out-of-range state, trip index, or frequency.
    InvalidArgument,
    /// The device does not support this operation.
    Unsupported,
    /// Hardware is busy or temporarily unavailable.
    Busy,
}

/// Hardware-agnostic temperature (and optional rail-voltage) sensor trait.
pub trait ThermalSensor: Send + Sync + fmt::Debug + 'static {
    /// Human-readable sensor instance name (e.g., `"pvt0"`).
    fn name(&self) -> &str;

    /// Linux-style thermal zone type string exposed as `type` in sysfs
    /// (e.g., `"cpu-thermal"`, `"ddr-thermal"`).
    fn sensor_type(&self) -> &str;

    /// Samples the current temperature in millidegrees Celsius (`mC`).
    fn read_temp_mc(&self) -> Result<i32, ThermalError>;

    /// Optionally samples the sensor's associated supply rail in millivolts (`mV`).
    fn read_voltage_mv(&self) -> Option<u32> {
        None
    }
}

/// Hardware-agnostic cooling device trait (PWM fan, passive CPU throttle, etc.).
pub trait CoolingDevice: Send + Sync + fmt::Debug + 'static {
    /// Human-readable cooling device name (e.g., `"fan_control"`).
    fn name(&self) -> &str;

    /// Linux-style cooling device type exposed as `type` in sysfs
    /// (e.g., `"pwm-fan"`).
    fn cooling_type(&self) -> &str;

    /// Maximum supported discrete cooling state (`0..=max_state()`).
    fn max_state(&self) -> u32;

    /// Currently applied discrete cooling state.
    fn cur_state(&self) -> u32;

    /// Applies a new discrete cooling state in `0..=max_state()`.
    fn set_state(&self, state: u32) -> Result<(), ThermalError>;

    /// Optionally reads the live fan speed in revolutions per minute (`RPM`).
    fn read_rpm(&self) -> Option<u32> {
        None
    }
}

/// Hardware-agnostic Operating Performance Point (OPP / DVFS) controller trait.
pub trait OppController: Send + Sync + fmt::Debug + 'static {
    /// Human-readable OPP domain name (e.g., `"cpu-cluster0"`).
    fn name(&self) -> &str;

    /// Supported operating frequencies in kilohertz (`kHz`), sorted ascending.
    fn available_freqs_khz(&self) -> &[u32];

    /// Currently active operating frequency in kilohertz (`kHz`).
    fn cur_freq_khz(&self) -> Option<u32>;

    /// Switches the domain to `freq_khz` (must be listed in
    /// [`Self::available_freqs_khz`]).
    fn set_freq_khz(&self, freq_khz: u32) -> Result<(), ThermalError>;

    /// Returns whether frequency writes via [`Self::set_freq_khz`] are enabled.
    fn supports_set_freq(&self) -> bool {
        false
    }
}

/// Category of a thermal zone trip point (mirrors Linux `thermal_trip_type`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThermalTripType {
    /// Active cooling (e.g., fan speed step).
    Active,
    /// Passive cooling (e.g., CPU/accelerator frequency cap).
    Passive,
    /// High-temperature warning threshold.
    Hot,
    /// Emergency critical temperature threshold.
    Critical,
}

impl ThermalTripType {
    /// Returns the Linux sysfs string for `trip_point_N_type`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Passive => "passive",
            Self::Hot => "hot",
            Self::Critical => "critical",
        }
    }
}

/// A single temperature threshold on a [`ThermalZone`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ThermalTrip {
    /// Trip classification.
    pub trip_type: ThermalTripType,
    /// Activation temperature in millidegrees Celsius (`mC`).
    pub temp_mc: i32,
    /// Hysteresis band in millidegrees Celsius (`mC`) required below
    /// `temp_mc` before de-asserting this trip.
    pub hysteresis_mc: i32,
}

impl ThermalTrip {
    /// Creates a new trip point.
    pub const fn new(trip_type: ThermalTripType, temp_mc: i32, hysteresis_mc: i32) -> Self {
        Self {
            trip_type,
            temp_mc,
            hysteresis_mc,
        }
    }
}

/// Operating mode of a [`ThermalZone`] (mirrors Linux `thermal_zoneN/mode`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ThermalMode {
    /// Automatic closed-loop governance is active for this zone.
    Enabled = 1,
    /// Closed-loop governance skips this zone (allows manual cooling overrides).
    Disabled = 0,
}

impl ThermalMode {
    /// Returns the Linux sysfs string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
        }
    }

    /// Parses `"enabled"` or `"disabled"` (ignoring surrounding whitespace).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "enabled" => Some(Self::Enabled),
            "disabled" => Some(Self::Disabled),
            _ => None,
        }
    }
}

/// A registered thermal zone backed by a [`ThermalSensor`] and trip points.
#[derive(Debug)]
pub struct ThermalZone {
    id: usize,
    sensor: Arc<dyn ThermalSensor>,
    trips: Vec<ThermalTrip>,
    mode: AtomicU8,
    last_temp_mc: AtomicI32,
}

impl ThermalZone {
    /// Creates a standalone thermal zone (also used by unit tests).
    pub fn new(id: usize, sensor: Arc<dyn ThermalSensor>, trips: Vec<ThermalTrip>) -> Self {
        Self {
            id,
            sensor,
            trips,
            mode: AtomicU8::new(ThermalMode::Enabled as u8),
            last_temp_mc: AtomicI32::new(TEMP_UNAVAILABLE_MC),
        }
    }

    /// Returns the zero-based thermal zone index (`thermal_zone{id}`).
    pub fn id(&self) -> usize {
        self.id
    }

    /// Returns the underlying sensor handle.
    pub fn sensor(&self) -> &Arc<dyn ThermalSensor> {
        &self.sensor
    }

    /// Returns the zone's sysfs `type` string.
    pub fn sensor_type(&self) -> &str {
        self.sensor.sensor_type()
    }

    /// Returns the configured trip points for this zone.
    pub fn trips(&self) -> &[ThermalTrip] {
        &self.trips
    }

    /// Returns whether automatic governance is enabled for this zone.
    pub fn mode(&self) -> ThermalMode {
        if self.mode.load(Ordering::Acquire) == ThermalMode::Enabled as u8 {
            ThermalMode::Enabled
        } else {
            ThermalMode::Disabled
        }
    }

    /// Sets the zone mode (`Enabled` or `Disabled`).
    pub fn set_mode(&self, mode: ThermalMode) {
        self.mode.store(mode as u8, Ordering::Release);
    }

    /// Reads the live temperature in millidegrees Celsius and caches it on success.
    pub fn read_temp_mc(&self) -> Result<i32, ThermalError> {
        let temp = self.sensor.read_temp_mc()?;
        self.last_temp_mc.store(temp, Ordering::Release);
        Ok(temp)
    }

    /// Returns the most recently sampled temperature, if any.
    pub fn last_temp_mc(&self) -> Option<i32> {
        let cached = self.last_temp_mc.load(Ordering::Acquire);
        (cached != TEMP_UNAVAILABLE_MC).then_some(cached)
    }

    /// Reads the optional supply voltage in millivolts.
    pub fn read_voltage_mv(&self) -> Option<u32> {
        self.sensor.read_voltage_mv()
    }
}

/// A registered cooling device entry (`cooling_device{id}`).
#[derive(Debug)]
pub struct CoolingDeviceEntry {
    id: usize,
    device: Arc<dyn CoolingDevice>,
}

impl CoolingDeviceEntry {
    /// Creates a standalone cooling device entry (also used by unit tests).
    pub fn new(id: usize, device: Arc<dyn CoolingDevice>) -> Self {
        Self { id, device }
    }

    /// Returns the zero-based cooling device index (`cooling_device{id}`).
    pub fn id(&self) -> usize {
        self.id
    }

    /// Returns the underlying cooling device handle.
    pub fn device(&self) -> &Arc<dyn CoolingDevice> {
        &self.device
    }

    /// Returns the cooling device's sysfs `type` string.
    pub fn cooling_type(&self) -> &str {
        self.device.cooling_type()
    }

    /// Returns the maximum discrete cooling state.
    pub fn max_state(&self) -> u32 {
        self.device.max_state()
    }

    /// Returns the currently applied discrete cooling state.
    pub fn cur_state(&self) -> u32 {
        self.device.cur_state()
    }

    /// Applies a discrete cooling state, validating against `0..=max_state()`.
    pub fn set_state(&self, state: u32) -> Result<(), ThermalError> {
        if state > self.device.max_state() {
            return Err(ThermalError::InvalidArgument);
        }
        self.device.set_state(state)
    }

    /// Optionally reads tachometer RPM.
    pub fn read_rpm(&self) -> Option<u32> {
        self.device.read_rpm()
    }
}

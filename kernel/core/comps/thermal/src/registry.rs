// SPDX-License-Identifier: MPL-2.0

//! Global thread-safe registry for thermal zones, cooling devices, bindings,
//! and OPP controllers.

use alloc::{sync::Arc, vec::Vec};

use ostd::sync::Mutex;

use crate::{
    CoolingBinding, CoolingDevice, CoolingDeviceEntry, GovernorReport, OppController, PowerSensor,
    StepWiseGovernor, ThermalError, ThermalSensor, ThermalTrip, ThermalZone,
};

struct ThermalRegistry {
    zones: Vec<Arc<ThermalZone>>,
    coolers: Vec<Arc<CoolingDeviceEntry>>,
    bindings: Vec<CoolingBinding>,
    opps: Vec<Arc<dyn OppController>>,
    power_sensors: Vec<Arc<dyn PowerSensor>>,
}

impl ThermalRegistry {
    const fn new() -> Self {
        Self {
            zones: Vec::new(),
            coolers: Vec::new(),
            bindings: Vec::new(),
            opps: Vec::new(),
            power_sensors: Vec::new(),
        }
    }
}

static REGISTRY: Mutex<ThermalRegistry> = Mutex::new(ThermalRegistry::new());
static GOVERNOR: Mutex<StepWiseGovernor> = Mutex::new(StepWiseGovernor::new());

/// Registers a new [`ThermalSensor`] with its trip table and returns the
/// assigned [`ThermalZone`].
pub fn register_thermal_zone(
    sensor: Arc<dyn ThermalSensor>,
    trips: Vec<ThermalTrip>,
) -> Arc<ThermalZone> {
    let mut reg = REGISTRY.lock();
    let id = reg.zones.len();
    let zone = Arc::new(ThermalZone::new(id, sensor, trips));
    reg.zones.push(Arc::clone(&zone));
    zone
}

/// Registers a new [`CoolingDevice`] and returns its [`CoolingDeviceEntry`].
pub fn register_cooling_device(device: Arc<dyn CoolingDevice>) -> Arc<CoolingDeviceEntry> {
    let mut reg = REGISTRY.lock();
    let id = reg.coolers.len();
    let entry = Arc::new(CoolingDeviceEntry::new(id, device));
    reg.coolers.push(Arc::clone(&entry));
    entry
}

/// Binds a registered `(zone_id, trip_index)` to a registered `cooling_id`.
pub fn bind_zone_cooling(binding: CoolingBinding) -> Result<(), ThermalError> {
    let mut reg = REGISTRY.lock();
    let Some(zone) = reg.zones.get(binding.zone_id) else {
        return Err(ThermalError::InvalidArgument);
    };
    if binding.trip_index >= zone.trips().len() {
        return Err(ThermalError::InvalidArgument);
    }
    let Some(cooler) = reg.coolers.get(binding.cooling_id) else {
        return Err(ThermalError::InvalidArgument);
    };
    if binding.target_state > cooler.max_state() {
        return Err(ThermalError::InvalidArgument);
    }
    reg.bindings.push(binding);
    Ok(())
}

/// Registers a new [`OppController`] and returns its assigned zero-based index.
pub fn register_opp_controller(ctrl: Arc<dyn OppController>) -> usize {
    let mut reg = REGISTRY.lock();
    let id = reg.opps.len();
    reg.opps.push(ctrl);
    id
}

/// Returns a snapshot of all registered thermal zones.
pub fn thermal_zones() -> Vec<Arc<ThermalZone>> {
    REGISTRY.lock().zones.clone()
}

/// Returns a snapshot of all registered cooling devices.
pub fn cooling_devices() -> Vec<Arc<CoolingDeviceEntry>> {
    REGISTRY.lock().coolers.clone()
}

/// Returns a snapshot of all registered OPP controllers.
pub fn opp_controllers() -> Vec<Arc<dyn OppController>> {
    REGISTRY.lock().opps.clone()
}

/// Registers a new [`PowerSensor`] and returns its assigned zero-based index.
pub fn register_power_sensor(sensor: Arc<dyn PowerSensor>) -> usize {
    let mut reg = REGISTRY.lock();
    let id = reg.power_sensors.len();
    reg.power_sensors.push(sensor);
    id
}

/// Returns a snapshot of all registered power sensors.
pub fn power_sensors() -> Vec<Arc<dyn PowerSensor>> {
    REGISTRY.lock().power_sensors.clone()
}

/// Returns `true` if at least one zone-to-cooling binding has been registered.
pub fn has_active_bindings() -> bool {
    !REGISTRY.lock().bindings.is_empty()
}

/// Runs one closed-loop evaluation cycle across all registered zones and
/// cooling devices without holding the registry lock during hardware I/O.
pub fn evaluate_all() -> GovernorReport {
    let (zones, coolers, bindings) = {
        let reg = REGISTRY.lock();
        (reg.zones.clone(), reg.coolers.clone(), reg.bindings.clone())
    };
    let mut gov = GOVERNOR.lock();
    gov.evaluate(&zones, &coolers, &bindings)
}

// SPDX-License-Identifier: MPL-2.0

//! Step-wise hysteresis thermal governor with multi-zone max arbitration.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};

use crate::{CoolingDeviceEntry, ThermalMode, ThermalTripType, ThermalZone};

/// Associates a specific `(zone_id, trip_index)` with a target state on a
/// [`CoolingDeviceEntry`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CoolingBinding {
    /// Source thermal zone index.
    pub zone_id: usize,
    /// Target cooling device index.
    pub cooling_id: usize,
    /// Index into `ThermalZone::trips()`.
    pub trip_index: usize,
    /// Cooling state requested whenever this trip is active.
    pub target_state: u32,
}

/// Record of a single cooling-state change performed during an evaluation cycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StateTransition {
    /// Cooling device index that changed state.
    pub cooling_id: usize,
    /// Previous cooling state.
    pub old_state: u32,
    /// Newly applied cooling state.
    pub new_state: u32,
}

/// Summary returned by [`StepWiseGovernor::evaluate`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GovernorReport {
    /// Number of enabled zones sampled during this cycle.
    pub zones_sampled: usize,
    /// Number of sensor read errors encountered during this cycle.
    pub sensor_errors: usize,
    /// Cooling-state transitions successfully applied during this cycle.
    pub transitions: Vec<StateTransition>,
    /// Number of cooling `set_state` errors encountered.
    pub cooling_errors: usize,
    /// `(zone_id, temp_mc)` pairs that are currently at or above a `Critical` trip.
    pub critical_zones: Vec<(usize, i32)>,
}

/// Chatter-free step-wise hysteresis governor.
///
/// Each `(zone_id, trip_index)` behaves as an independent Schmitt trigger:
/// - When inactive, the trip activates once `temp_mc >= trip.temp_mc`.
/// - When active, the trip stays active until `temp_mc <= trip.temp_mc - hysteresis_mc`.
///
/// For every cooling device that has at least one bound zone in
/// [`ThermalMode::Enabled`], the governor takes the maximum `target_state`
/// across all currently tripped bindings (or `max_state()` if any bound
/// enabled zone is in a `Critical` trip). If all zones bound to a cooling
/// device are in [`ThermalMode::Disabled`], the governor leaves that cooling
/// device untouched so userspace can control it manually.
#[derive(Debug, Default)]
pub struct StepWiseGovernor {
    tripped: BTreeMap<(usize, usize), bool>,
}

impl StepWiseGovernor {
    /// Creates a new governor with all trip latches cleared.
    pub const fn new() -> Self {
        Self {
            tripped: BTreeMap::new(),
        }
    }

    /// Evaluates all enabled thermal zones and updates bound cooling devices.
    pub fn evaluate(
        &mut self,
        zones: &[Arc<ThermalZone>],
        coolers: &[Arc<CoolingDeviceEntry>],
        bindings: &[CoolingBinding],
    ) -> GovernorReport {
        let mut report = GovernorReport::default();
        let mut enabled_zones = BTreeMap::new();
        let mut critical_zone_ids = BTreeMap::new();

        for zone in zones {
            let zone_id = zone.id();
            let is_enabled = zone.mode() == ThermalMode::Enabled;
            enabled_zones.insert(zone_id, is_enabled);
            if !is_enabled {
                continue;
            }

            report.zones_sampled += 1;
            let temp_mc = match zone.read_temp_mc() {
                Ok(temp) => temp,
                Err(_) => {
                    // Fail-safe: preserve existing trip latches so a transient
                    // read failure never drops fan speed under load.
                    report.sensor_errors += 1;
                    continue;
                }
            };

            let mut zone_critical = false;
            for (trip_idx, trip) in zone.trips().iter().enumerate() {
                let key = (zone_id, trip_idx);
                let was_tripped = self.tripped.get(&key).copied().unwrap_or(false);
                let hyst = trip.hysteresis_mc.max(0);
                let now_tripped = if hyst == 0 {
                    temp_mc >= trip.temp_mc
                } else if was_tripped {
                    temp_mc > trip.temp_mc.saturating_sub(hyst)
                } else {
                    temp_mc >= trip.temp_mc
                };
                self.tripped.insert(key, now_tripped);

                if now_tripped && trip.trip_type == ThermalTripType::Critical {
                    zone_critical = true;
                }
            }

            if zone_critical {
                critical_zone_ids.insert(zone_id, temp_mc);
                report.critical_zones.push((zone_id, temp_mc));
            }
        }

        for cooler in coolers {
            let cooling_id = cooler.id();
            let mut has_enabled_binding = false;
            let mut desired_state: u32 = 0;

            for binding in bindings.iter().filter(|b| b.cooling_id == cooling_id) {
                if !enabled_zones
                    .get(&binding.zone_id)
                    .copied()
                    .unwrap_or(false)
                {
                    continue;
                }
                has_enabled_binding = true;

                if critical_zone_ids.contains_key(&binding.zone_id) {
                    desired_state = cooler.max_state();
                    continue;
                }

                if self
                    .tripped
                    .get(&(binding.zone_id, binding.trip_index))
                    .copied()
                    .unwrap_or(false)
                {
                    desired_state = desired_state.max(binding.target_state);
                }
            }

            if !has_enabled_binding {
                continue;
            }

            let clamped = desired_state.min(cooler.max_state());
            let old_state = cooler.cur_state();
            if clamped != old_state {
                match cooler.set_state(clamped) {
                    Ok(()) => {
                        report.transitions.push(StateTransition {
                            cooling_id,
                            old_state,
                            new_state: clamped,
                        });
                    }
                    Err(_) => {
                        report.cooling_errors += 1;
                    }
                }
            }
        }

        report
    }
}

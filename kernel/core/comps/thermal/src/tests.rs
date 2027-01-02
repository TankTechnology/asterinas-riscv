// SPDX-License-Identifier: MPL-2.0

//! Hardware-independent kernel unit tests for `aster-thermal`.

use alloc::{sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

use ostd::prelude::ktest;

use crate::{
    CoolingBinding, CoolingDevice, CoolingDeviceEntry, OppController, StepWiseGovernor,
    ThermalError, ThermalMode, ThermalSensor, ThermalTrip, ThermalTripType, ThermalZone,
};

#[derive(Debug)]
struct MockSensor {
    name: &'static str,
    sensor_type: &'static str,
    temp_mc: AtomicI32,
    voltage_mv: AtomicU32,
    fail_reads: AtomicBool,
}

impl MockSensor {
    fn new(name: &'static str, sensor_type: &'static str, initial_mc: i32) -> Arc<Self> {
        Arc::new(Self {
            name,
            sensor_type,
            temp_mc: AtomicI32::new(initial_mc),
            voltage_mv: AtomicU32::new(850),
            fail_reads: AtomicBool::new(false),
        })
    }

    fn set_temp(&self, temp_mc: i32) {
        self.temp_mc.store(temp_mc, Ordering::Release);
    }

    fn set_fail(&self, fail: bool) {
        self.fail_reads.store(fail, Ordering::Release);
    }
}

impl ThermalSensor for MockSensor {
    fn name(&self) -> &str {
        self.name
    }

    fn sensor_type(&self) -> &str {
        self.sensor_type
    }

    fn read_temp_mc(&self) -> Result<i32, ThermalError> {
        if self.fail_reads.load(Ordering::Acquire) {
            return Err(ThermalError::Timeout);
        }
        Ok(self.temp_mc.load(Ordering::Acquire))
    }

    fn read_voltage_mv(&self) -> Option<u32> {
        Some(self.voltage_mv.load(Ordering::Acquire))
    }
}

#[derive(Debug)]
struct MockFan {
    max_state: u32,
    state: AtomicU32,
    set_calls: AtomicU32,
}

impl MockFan {
    fn new(max_state: u32) -> Arc<Self> {
        Arc::new(Self {
            max_state,
            state: AtomicU32::new(0),
            set_calls: AtomicU32::new(0),
        })
    }

    fn set_calls(&self) -> u32 {
        self.set_calls.load(Ordering::Acquire)
    }
}

impl CoolingDevice for MockFan {
    fn name(&self) -> &str {
        "mock-fan"
    }

    fn cooling_type(&self) -> &str {
        "pwm-fan"
    }

    fn max_state(&self) -> u32 {
        self.max_state
    }

    fn cur_state(&self) -> u32 {
        self.state.load(Ordering::Acquire)
    }

    fn set_state(&self, state: u32) -> Result<(), ThermalError> {
        if state > self.max_state {
            return Err(ThermalError::InvalidArgument);
        }
        self.state.store(state, Ordering::Release);
        self.set_calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn read_rpm(&self) -> Option<u32> {
        Some(1200 + self.cur_state() * 800)
    }
}

#[derive(Debug)]
struct MockOpp {
    freqs: &'static [u32],
    cur_khz: AtomicU32,
}

impl MockOpp {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            freqs: &[1_500_000, 1_600_000, 1_700_000, 1_800_000],
            cur_khz: AtomicU32::new(1_800_000),
        })
    }
}

impl OppController for MockOpp {
    fn name(&self) -> &str {
        "mock-cpu0"
    }

    fn available_freqs_khz(&self) -> &[u32] {
        self.freqs
    }

    fn cur_freq_khz(&self) -> Option<u32> {
        Some(self.cur_khz.load(Ordering::Acquire))
    }

    fn set_freq_khz(&self, freq_khz: u32) -> Result<(), ThermalError> {
        if !self.freqs.contains(&freq_khz) {
            return Err(ThermalError::InvalidArgument);
        }
        self.cur_khz.store(freq_khz, Ordering::Release);
        Ok(())
    }

    fn supports_set_freq(&self) -> bool {
        true
    }
}

fn default_trips() -> Vec<ThermalTrip> {
    vec![
        ThermalTrip::new(ThermalTripType::Active, 45_000, 3_000),
        ThermalTrip::new(ThermalTripType::Active, 55_000, 3_000),
        ThermalTrip::new(ThermalTripType::Active, 65_000, 3_000),
        ThermalTrip::new(ThermalTripType::Active, 75_000, 3_000),
        ThermalTrip::new(ThermalTripType::Critical, 95_000, 0),
    ]
}

fn default_bindings(zone_id: usize, cooling_id: usize) -> Vec<CoolingBinding> {
    vec![
        CoolingBinding {
            zone_id,
            cooling_id,
            trip_index: 0,
            target_state: 1,
        },
        CoolingBinding {
            zone_id,
            cooling_id,
            trip_index: 1,
            target_state: 2,
        },
        CoolingBinding {
            zone_id,
            cooling_id,
            trip_index: 2,
            target_state: 3,
        },
        CoolingBinding {
            zone_id,
            cooling_id,
            trip_index: 3,
            target_state: 4,
        },
    ]
}

#[ktest]
fn step_wise_hysteresis_prevents_chatter() {
    let sensor = MockSensor::new("cpu", "cpu-thermal", 40_000);
    let zone = Arc::new(ThermalZone::new(0, sensor.clone(), default_trips()));
    let fan = MockFan::new(4);
    let cooler = Arc::new(CoolingDeviceEntry::new(0, fan.clone()));
    let bindings = default_bindings(0, 0);
    let mut gov = StepWiseGovernor::new();

    // Below all trips -> remains at state 0.
    let rep = gov.evaluate(
        core::slice::from_ref(&zone),
        core::slice::from_ref(&cooler),
        &bindings,
    );
    assert_eq!(rep.zones_sampled, 1);
    assert!(rep.transitions.is_empty());
    assert_eq!(cooler.cur_state(), 0);
    assert_eq!(zone.last_temp_mc(), Some(40_000));

    // Crosses trip 1 (55 C) -> jumps smoothly to state 2.
    sensor.set_temp(55_000);
    let rep = gov.evaluate(
        core::slice::from_ref(&zone),
        core::slice::from_ref(&cooler),
        &bindings,
    );
    assert_eq!(cooler.cur_state(), 2);
    assert_eq!(rep.transitions.len(), 1);
    assert_eq!(rep.transitions[0].old_state, 0);
    assert_eq!(rep.transitions[0].new_state, 2);

    // Small drop to 53 C (within 3 C hysteresis of 55 C) -> stays at state 2 without chatter.
    sensor.set_temp(53_000);
    let rep = gov.evaluate(
        core::slice::from_ref(&zone),
        core::slice::from_ref(&cooler),
        &bindings,
    );
    assert_eq!(cooler.cur_state(), 2);
    assert!(rep.transitions.is_empty());
    assert_eq!(fan.set_calls(), 1);

    // Drops to 52 C (== 55 - 3 C) -> trip 1 clears, trip 0 (45 C) still active -> state 1.
    sensor.set_temp(52_000);
    let rep = gov.evaluate(
        core::slice::from_ref(&zone),
        core::slice::from_ref(&cooler),
        &bindings,
    );
    assert_eq!(cooler.cur_state(), 1);
    assert_eq!(rep.transitions.len(), 1);

    // Drops to 42 C (== 45 - 3 C) -> all trips clear -> state 0.
    sensor.set_temp(42_000);
    let rep = gov.evaluate(
        core::slice::from_ref(&zone),
        core::slice::from_ref(&cooler),
        &bindings,
    );
    assert_eq!(cooler.cur_state(), 0);
    assert_eq!(rep.transitions.len(), 1);
}

#[ktest]
fn multi_zone_max_cooling_arbitration() {
    let cpu_sensor = MockSensor::new("pvt0", "cpu-thermal", 40_000);
    let ddr_sensor = MockSensor::new("pvt1", "ddr-thermal", 66_000);
    let zones = vec![
        Arc::new(ThermalZone::new(0, cpu_sensor.clone(), default_trips())),
        Arc::new(ThermalZone::new(1, ddr_sensor.clone(), default_trips())),
    ];
    let fan = MockFan::new(4);
    let coolers = vec![Arc::new(CoolingDeviceEntry::new(0, fan))];
    let mut bindings = default_bindings(0, 0);
    bindings.extend(default_bindings(1, 0));
    let mut gov = StepWiseGovernor::new();

    // CPU is cool (40 C) while DDR is hot (66 C -> state 3): fan must honor max (3).
    gov.evaluate(&zones, &coolers, &bindings);
    assert_eq!(coolers[0].cur_state(), 3);

    // Now CPU spikes to critical (96 C): fan jumps to max_state (4) and critical is reported.
    cpu_sensor.set_temp(96_000);
    let rep = gov.evaluate(&zones, &coolers, &bindings);
    assert_eq!(coolers[0].cur_state(), 4);
    assert_eq!(rep.critical_zones, vec![(0, 96_000)]);

    // CPU cools back down to 40 C, DDR still 66 C -> returns to 3 (DDR demand).
    cpu_sensor.set_temp(40_000);
    let rep = gov.evaluate(&zones, &coolers, &bindings);
    assert!(rep.critical_zones.is_empty());
    assert_eq!(coolers[0].cur_state(), 3);
}

#[ktest]
fn disabled_zone_preserves_manual_override_and_errors_fail_safe() {
    let sensor = MockSensor::new("pvt0", "cpu-thermal", 66_000);
    let zone = Arc::new(ThermalZone::new(0, sensor.clone(), default_trips()));
    let fan = MockFan::new(4);
    let cooler = Arc::new(CoolingDeviceEntry::new(0, fan));
    let bindings = default_bindings(0, 0);
    let mut gov = StepWiseGovernor::new();

    // Drive fan to state 3 under hot temperature.
    gov.evaluate(
        core::slice::from_ref(&zone),
        core::slice::from_ref(&cooler),
        &bindings,
    );
    assert_eq!(cooler.cur_state(), 3);

    // Transient sensor error must fail-safe (keep state 3, do not spin down fan).
    sensor.set_fail(true);
    let rep = gov.evaluate(
        core::slice::from_ref(&zone),
        core::slice::from_ref(&cooler),
        &bindings,
    );
    assert_eq!(rep.sensor_errors, 1);
    assert_eq!(cooler.cur_state(), 3);
    sensor.set_fail(false);

    // Switch zone to Disabled (manual mode), manually set fan to state 1.
    zone.set_mode(ThermalMode::Disabled);
    assert_eq!(
        ThermalMode::parse("disabled\n"),
        Some(ThermalMode::Disabled)
    );
    assert_eq!(ThermalMode::parse("enabled"), Some(ThermalMode::Enabled));
    cooler.set_state(1).unwrap();
    let rep = gov.evaluate(
        core::slice::from_ref(&zone),
        core::slice::from_ref(&cooler),
        &bindings,
    );
    assert_eq!(rep.zones_sampled, 0);
    assert_eq!(cooler.cur_state(), 1);

    // Re-enable zone: closed-loop governor immediately resumes state 3.
    zone.set_mode(ThermalMode::Enabled);
    gov.evaluate(
        core::slice::from_ref(&zone),
        core::slice::from_ref(&cooler),
        &bindings,
    );
    assert_eq!(cooler.cur_state(), 3);
}

#[ktest]
fn opp_controller_validation() {
    let opp = MockOpp::new();
    assert_eq!(opp.cur_freq_khz(), Some(1_800_000));
    assert!(opp.supports_set_freq());
    assert_eq!(opp.set_freq_khz(1_600_000), Ok(()));
    assert_eq!(opp.cur_freq_khz(), Some(1_600_000));
    assert_eq!(
        opp.set_freq_khz(1_234_567),
        Err(ThermalError::InvalidArgument)
    );
    assert_eq!(opp.cur_freq_khz(), Some(1_600_000));
}

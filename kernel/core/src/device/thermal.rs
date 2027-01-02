// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic Linux thermal sysfs (`/sys/class/thermal/`) and step-wise
//! closed-loop governor worker.
//!
//! All concrete sensors, cooling devices, and OPP controllers are registered
//! into `aster-thermal` by Layer 2 platform crates (or other drivers). This
//! module publishes standard Linux sysfs nodes:
//! - `/sys/class/thermal/thermal_zone{N}/{type,temp,mode,policy,voltage_mv,trip_point_*_{temp,type}}`
//! - `/sys/class/thermal/cooling_device{N}/{type,max_state,cur_state,rpm}`
//! - `/sys/devices/system/cpu/cpufreq/policy{N}/{scaling_cur_freq,scaling_available_frequencies,scaling_min_freq,scaling_max_freq,scaling_governor,scaling_setspeed}`
//!
//! On platforms with no registered thermal bindings (such as QEMU), no
//! background governor thread is spawned.

use core::{
    fmt::Write,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use aster_device::{
    class::{Class, ClassDevice, ClassHandle},
    common::{Attr, DeviceType as SysDeviceType, Error as DevError, Result as DevResult},
    uevent::UeventVars,
};
use aster_thermal::{CoolingDeviceEntry, PowerSensor, ThermalMode, ThermalZone};
use ostd::sync::WaitQueue;
use spin::Once;

use super::cpu_sysfs;
use crate::{
    prelude::*,
    sched::{Nice, SchedPolicy},
    thread::kernel_thread::ThreadOptions,
};

const GOVERNOR_POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_SYSFS_TRIPS: usize = 5;

enum ThermalClassEntry {
    Zone(Arc<ThermalZone>),
    Cooler(Arc<CoolingDeviceEntry>),
}

struct ThermalClass;

impl Class for ThermalClass {
    const NAME: &'static str = "thermal";
    type Device = ThermalClassEntry;

    fn dev_attrs(&self) -> &'static [Attr<ClassDevice<Self>>] {
        &[]
    }

    fn append_uevent_vars(&self, dev: &ClassDevice<Self>, vars: &mut UeventVars) -> DevResult<()> {
        let kind = match dev.payload() {
            ThermalClassEntry::Zone(_) => "thermal_zone",
            ThermalClassEntry::Cooler(_) => "cooling_device",
        };
        vars.add("THERMAL_KIND", kind)
    }
}

fn as_zone(dev: &ClassDevice<ThermalClass>) -> DevResult<&Arc<ThermalZone>> {
    match dev.payload() {
        ThermalClassEntry::Zone(zone) => Ok(zone),
        ThermalClassEntry::Cooler(_) => Err(DevError::Attribute),
    }
}

fn as_cooler(dev: &ClassDevice<ThermalClass>) -> DevResult<&Arc<CoolingDeviceEntry>> {
    match dev.payload() {
        ThermalClassEntry::Cooler(cooler) => Ok(cooler),
        ThermalClassEntry::Zone(_) => Err(DevError::Attribute),
    }
}

fn show_zone_type(dev: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    let zone = as_zone(dev)?;
    writeln!(w, "{}", zone.sensor_type()).map_err(|_| DevError::Format)
}

fn show_zone_temp(dev: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    let zone = as_zone(dev)?;
    let temp_mc = zone.read_temp_mc().map_err(|_| DevError::Attribute)?;
    writeln!(w, "{temp_mc}").map_err(|_| DevError::Format)
}

fn show_zone_mode(dev: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    let zone = as_zone(dev)?;
    writeln!(w, "{}", zone.mode().as_str()).map_err(|_| DevError::Format)
}

fn store_zone_mode(dev: &ClassDevice<ThermalClass>, text: &str) -> DevResult<()> {
    let zone = as_zone(dev)?;
    let mode = ThermalMode::parse(text).ok_or(DevError::InvalidValue)?;
    zone.set_mode(mode);
    if mode == ThermalMode::Enabled {
        nudge_governor();
    }
    Ok(())
}

fn show_zone_policy(_dev: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    writeln!(w, "step_wise").map_err(|_| DevError::Format)
}

fn show_zone_voltage_mv(dev: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    let zone = as_zone(dev)?;
    match zone.read_voltage_mv() {
        Some(mv) => writeln!(w, "{mv}").map_err(|_| DevError::Format),
        None => writeln!(w, "N/A").map_err(|_| DevError::Format),
    }
}

fn show_trip_temp(dev: &ClassDevice<ThermalClass>, idx: usize, w: &mut dyn Write) -> DevResult<()> {
    let zone = as_zone(dev)?;
    let trip = zone.trips().get(idx).ok_or(DevError::NotFound)?;
    writeln!(w, "{}", trip.temp_mc).map_err(|_| DevError::Format)
}

fn show_trip_type(dev: &ClassDevice<ThermalClass>, idx: usize, w: &mut dyn Write) -> DevResult<()> {
    let zone = as_zone(dev)?;
    let trip = zone.trips().get(idx).ok_or(DevError::NotFound)?;
    writeln!(w, "{}", trip.trip_type.as_str()).map_err(|_| DevError::Format)
}

fn show_trip_0_temp(d: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    show_trip_temp(d, 0, w)
}
fn show_trip_0_type(d: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    show_trip_type(d, 0, w)
}
fn show_trip_1_temp(d: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    show_trip_temp(d, 1, w)
}
fn show_trip_1_type(d: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    show_trip_type(d, 1, w)
}
fn show_trip_2_temp(d: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    show_trip_temp(d, 2, w)
}
fn show_trip_2_type(d: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    show_trip_type(d, 2, w)
}
fn show_trip_3_temp(d: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    show_trip_temp(d, 3, w)
}
fn show_trip_3_type(d: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    show_trip_type(d, 3, w)
}
fn show_trip_4_temp(d: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    show_trip_temp(d, 4, w)
}
fn show_trip_4_type(d: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    show_trip_type(d, 4, w)
}

static ZONE_BASE_ATTRS: &[Attr<ClassDevice<ThermalClass>>] = &[
    Attr::ro("type", show_zone_type),
    Attr::ro("temp", show_zone_temp),
    Attr::rw("mode", show_zone_mode, store_zone_mode),
    Attr::ro("policy", show_zone_policy),
    Attr::ro("voltage_mv", show_zone_voltage_mv),
];

static ZONE_TRIP_ATTRS: &[Attr<ClassDevice<ThermalClass>>] = &[
    Attr::ro("trip_point_0_temp", show_trip_0_temp),
    Attr::ro("trip_point_0_type", show_trip_0_type),
    Attr::ro("trip_point_1_temp", show_trip_1_temp),
    Attr::ro("trip_point_1_type", show_trip_1_type),
    Attr::ro("trip_point_2_temp", show_trip_2_temp),
    Attr::ro("trip_point_2_type", show_trip_2_type),
    Attr::ro("trip_point_3_temp", show_trip_3_temp),
    Attr::ro("trip_point_3_type", show_trip_3_type),
    Attr::ro("trip_point_4_temp", show_trip_4_temp),
    Attr::ro("trip_point_4_type", show_trip_4_type),
];

static THERMAL_ZONE_DEV_TYPE: SysDeviceType<ClassDevice<ThermalClass>> = SysDeviceType {
    name: "thermal_zone",
    attrs: ZONE_BASE_ATTRS,
    devnode: None,
    has_device_link: false,
    append_uevent_vars_fn: None,
};

fn show_cooler_type(dev: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    let cooler = as_cooler(dev)?;
    writeln!(w, "{}", cooler.cooling_type()).map_err(|_| DevError::Format)
}

fn show_cooler_max_state(dev: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    let cooler = as_cooler(dev)?;
    writeln!(w, "{}", cooler.max_state()).map_err(|_| DevError::Format)
}

fn show_cooler_cur_state(dev: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    let cooler = as_cooler(dev)?;
    writeln!(w, "{}", cooler.cur_state()).map_err(|_| DevError::Format)
}

fn store_cooler_cur_state(dev: &ClassDevice<ThermalClass>, text: &str) -> DevResult<()> {
    let cooler = as_cooler(dev)?;
    let state = text
        .trim()
        .parse::<u32>()
        .map_err(|_| DevError::InvalidValue)?;
    cooler.set_state(state).map_err(|_| DevError::InvalidValue)
}

fn show_cooler_rpm(dev: &ClassDevice<ThermalClass>, w: &mut dyn Write) -> DevResult<()> {
    let cooler = as_cooler(dev)?;
    match cooler.read_rpm() {
        Some(rpm) => writeln!(w, "{rpm}").map_err(|_| DevError::Format),
        None => writeln!(w, "N/A").map_err(|_| DevError::Format),
    }
}

static COOLING_ATTRS: &[Attr<ClassDevice<ThermalClass>>] = &[
    Attr::ro("type", show_cooler_type),
    Attr::ro("max_state", show_cooler_max_state),
    Attr::rw("cur_state", show_cooler_cur_state, store_cooler_cur_state),
    Attr::ro("rpm", show_cooler_rpm),
];

static COOLING_DEV_TYPE: SysDeviceType<ClassDevice<ThermalClass>> = SysDeviceType {
    name: "cooling_device",
    attrs: COOLING_ATTRS,
    devnode: None,
    has_device_link: false,
    append_uevent_vars_fn: None,
};

struct HwmonClass;

fn show_hwmon_name(dev: &ClassDevice<HwmonClass>, w: &mut dyn Write) -> DevResult<()> {
    writeln!(w, "{}", dev.payload().name()).map_err(|_| DevError::Format)
}

fn show_hwmon_label(dev: &ClassDevice<HwmonClass>, w: &mut dyn Write) -> DevResult<()> {
    writeln!(w, "{}", dev.payload().label()).map_err(|_| DevError::Format)
}

fn show_hwmon_in1(dev: &ClassDevice<HwmonClass>, w: &mut dyn Write) -> DevResult<()> {
    let mv = dev
        .payload()
        .read_bus_mv()
        .map_err(|_| DevError::Attribute)?;
    writeln!(w, "{mv}").map_err(|_| DevError::Format)
}

fn show_hwmon_curr1(dev: &ClassDevice<HwmonClass>, w: &mut dyn Write) -> DevResult<()> {
    let ma = dev
        .payload()
        .read_current_ma()
        .map_err(|_| DevError::Attribute)?;
    writeln!(w, "{ma}").map_err(|_| DevError::Format)
}

fn show_hwmon_power1(dev: &ClassDevice<HwmonClass>, w: &mut dyn Write) -> DevResult<()> {
    let uw = dev
        .payload()
        .read_power_uw()
        .map_err(|_| DevError::Attribute)?;
    writeln!(w, "{uw}").map_err(|_| DevError::Format)
}

fn show_hwmon_shunt(dev: &ClassDevice<HwmonClass>, w: &mut dyn Write) -> DevResult<()> {
    match dev.payload().shunt_resistor_uohm() {
        Some(uohm) => writeln!(w, "{uohm}").map_err(|_| DevError::Format),
        None => writeln!(w, "0").map_err(|_| DevError::Format),
    }
}

static HWMON_POWER_ATTRS: &[Attr<ClassDevice<HwmonClass>>] = &[
    Attr::ro("name", show_hwmon_name),
    Attr::ro("in1_label", show_hwmon_label),
    Attr::ro("in1_input", show_hwmon_in1),
    Attr::ro("curr1_label", show_hwmon_label),
    Attr::ro("curr1_input", show_hwmon_curr1),
    Attr::ro("power1_label", show_hwmon_label),
    Attr::ro("power1_input", show_hwmon_power1),
    Attr::ro("shunt_resistor", show_hwmon_shunt),
];

impl Class for HwmonClass {
    const NAME: &'static str = "hwmon";
    type Device = Arc<dyn PowerSensor>;

    fn dev_attrs(&self) -> &'static [Attr<ClassDevice<Self>>] {
        HWMON_POWER_ATTRS
    }

    fn append_uevent_vars(&self, dev: &ClassDevice<Self>, vars: &mut UeventVars) -> DevResult<()> {
        vars.add("HWMON_NAME", dev.payload().name())
    }
}

struct PublishedState {
    zones: usize,
    coolers: usize,
    opps: usize,
    hwmons: usize,
    _devices: Vec<Arc<ClassDevice<ThermalClass>>>,
    _hwmon_devices: Vec<Arc<ClassDevice<HwmonClass>>>,
}

static THERMAL_CLASS: Once<Arc<ClassHandle<ThermalClass>>> = Once::new();
static HWMON_CLASS: Once<Arc<ClassHandle<HwmonClass>>> = Once::new();
static PUBLISHED: Mutex<PublishedState> = Mutex::new(PublishedState {
    zones: 0,
    coolers: 0,
    opps: 0,
    hwmons: 0,
    _devices: Vec::new(),
    _hwmon_devices: Vec::new(),
});
static GOVERNOR_STARTED: AtomicBool = AtomicBool::new(false);
static GOVERNOR_NUDGED: AtomicBool = AtomicBool::new(false);
static GOVERNOR_WAKE: WaitQueue = WaitQueue::new();

fn nudge_governor() {
    GOVERNOR_NUDGED.store(true, Ordering::Release);
    GOVERNOR_WAKE.wake_all();
}

/// Registers `/sys/class/thermal` and `/sys/class/hwmon` during kthread device initialization.
pub(super) fn init_in_first_kthread() {
    let handle =
        aster_device::class::register(ThermalClass).expect("failed to register /sys/class/thermal");
    THERMAL_CLASS.call_once(|| handle);
    let hwmon =
        aster_device::class::register(HwmonClass).expect("failed to register /sys/class/hwmon");
    HWMON_CLASS.call_once(|| hwmon);
}

/// Publishes any newly registered thermal zones, cooling devices, OPP
/// controllers, and hwmon power sensors into sysfs, and starts the periodic
/// governor worker if any zone-to-cooling bindings exist.
///
/// Safe to call multiple times (idempotent).
pub fn sync_sysfs_and_start_governor() {
    let Some(class_handle) = THERMAL_CLASS.get() else {
        return;
    };

    let zones = aster_thermal::thermal_zones();
    let coolers = aster_thermal::cooling_devices();
    let opps = aster_thermal::opp_controllers();
    let power_sensors = aster_thermal::power_sensors();

    {
        let mut pub_state = PUBLISHED.lock();

        for zone in zones.iter().skip(pub_state.zones) {
            let name = alloc::format!("thermal_zone{}", zone.id());
            let trip_count = zone.trips().len().min(MAX_SYSFS_TRIPS);
            let dev = ClassDevice::builder(
                class_handle,
                name,
                ThermalClassEntry::Zone(Arc::clone(zone)),
            )
            .dev_type(&THERMAL_ZONE_DEV_TYPE)
            .attrs(&ZONE_TRIP_ATTRS[..trip_count * 2])
            .build();
            if let Err(err) = aster_device::add_device(&dev) {
                warn!(
                    "thermal: failed to publish /sys/class/thermal/thermal_zone{}: {}",
                    zone.id(),
                    err
                );
            } else {
                pub_state._devices.push(dev);
            }
            pub_state.zones += 1;
        }

        for cooler in coolers.iter().skip(pub_state.coolers) {
            let name = alloc::format!("cooling_device{}", cooler.id());
            let dev = ClassDevice::builder(
                class_handle,
                name,
                ThermalClassEntry::Cooler(Arc::clone(cooler)),
            )
            .dev_type(&COOLING_DEV_TYPE)
            .build();
            if let Err(err) = aster_device::add_device(&dev) {
                warn!(
                    "thermal: failed to publish /sys/class/thermal/cooling_device{}: {}",
                    cooler.id(),
                    err
                );
            } else {
                pub_state._devices.push(dev);
            }
            pub_state.coolers += 1;
        }

        for (idx, opp) in opps.iter().enumerate().skip(pub_state.opps) {
            cpu_sysfs::attach_cpufreq_policy(idx, Arc::clone(opp));
            pub_state.opps += 1;
        }

        if let Some(hwmon_handle) = HWMON_CLASS.get() {
            for (idx, sensor) in power_sensors.iter().enumerate().skip(pub_state.hwmons) {
                let dev = ClassDevice::builder(
                    hwmon_handle,
                    alloc::format!("hwmon{idx}"),
                    Arc::clone(sensor),
                )
                .build();
                if let Err(err) = aster_device::add_device(&dev) {
                    warn!(
                        "hwmon: failed to publish /sys/class/hwmon/hwmon{}: {}",
                        idx, err
                    );
                } else {
                    pub_state._hwmon_devices.push(dev);
                }
                pub_state.hwmons += 1;
            }
        }
    }

    if aster_thermal::has_active_bindings() && !GOVERNOR_STARTED.swap(true, Ordering::AcqRel) {
        let initial = aster_thermal::evaluate_all();
        info!(
            "thermal: step-wise governor started (zones={}, transitions={}, poll={}ms)",
            initial.zones_sampled,
            initial.transitions.len(),
            GOVERNOR_POLL_INTERVAL.as_millis()
        );
        ThreadOptions::new(governor_worker_loop)
            .sched_policy(SchedPolicy::Fair(Nice::default()))
            .spawn();
    }
}

fn governor_worker_loop() {
    loop {
        let _ = GOVERNOR_WAKE.wait_until_or_timeout(
            || GOVERNOR_NUDGED.swap(false, Ordering::AcqRel).then_some(()),
            &GOVERNOR_POLL_INTERVAL,
        );

        let report = aster_thermal::evaluate_all();
        for &(zone_id, temp_mc) in &report.critical_zones {
            error!(
                "thermal: CRITICAL temperature on thermal_zone{}: {}.{:03} C",
                zone_id,
                temp_mc / 1000,
                (temp_mc % 1000).unsigned_abs()
            );
        }
        for tr in &report.transitions {
            info!(
                "thermal: cooling_device{} state {} -> {}",
                tr.cooling_id, tr.old_state, tr.new_state
            );
        }
    }
}

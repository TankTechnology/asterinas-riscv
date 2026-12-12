// SPDX-License-Identifier: MPL-2.0

use aster_device::{
    add_device,
    bus::{self, Bus, BusDevice},
    common::Attr,
};

use super::PERF_TYPE_SOFTWARE;

pub(crate) fn init_in_first_kthread() {
    let bus = bus::register(EventSourceBus).unwrap();
    let software = BusDevice::builder(&bus, "software", ()).build();
    add_device(&software).unwrap();
}

struct EventSourceBus;

impl Bus for EventSourceBus {
    const NAME: &'static str = "event_source";
    type Device = ();
    type MatchData = ();

    fn matches(&self, _device: &(), _data: &()) -> bool {
        false
    }

    fn append_uevent_vars(
        &self,
        _device: &BusDevice<Self>,
        _vars: &mut aster_device::uevent::UeventVars,
    ) -> Result<(), aster_device::common::Error> {
        Ok(())
    }

    fn dev_attrs(&self) -> &'static [Attr<BusDevice<Self>>] {
        const ATTRS: &[Attr<BusDevice<EventSourceBus>>] = &[Attr::ro("type", |_, writer| {
            writeln!(writer, "{PERF_TYPE_SOFTWARE}")?;
            Ok(())
        })];
        ATTRS
    }
}

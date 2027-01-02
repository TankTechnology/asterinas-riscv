// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic Linux RTC character device (`/dev/rtc*`) and sysfs
//! (`/sys/class/rtc/rtc*`) adapter over [`aster_time::PlatformRtc`].
//!
//! When a valid hardware RTC is registered during boot (for example, the
//! battery-backed `PCF8563` or on-chip `die0_rtc` on Milk-V Megrez) and the
//! kernel wall clock is still uninitialized (near 1970-01-01), this module
//! automatically seeds [`RealTimeClock`] from hardware so offline boots start
//! at the real date and time.

use core::{
    fmt::Write,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use aster_device::{
    class::{Class, ClassDevice, ClassHandle},
    common::{Attr, DevNode, DevNum, Error as DevError, Result as DevResult},
    uevent::UeventVars,
};
use aster_time::{PlatformRtc, RtcDateTime, RtcError};
use device_id::{DeviceId, MajorId, MinorId};
use spin::Once;

use crate::{
    device::{Device, DeviceType, registry::char},
    events::IoEvents,
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{PerOpenFileOps, StatusFlags},
        vfs::{inode::FileOps, path::Path},
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    time::clocks::RealTimeClock,
    util::ioctl::RawIoctl,
};

/// Linux dynamic RTC character major (`250`).
const RTC_MAJOR: u16 = 250;

/// Minimum Unix epoch considered a plausible real-world calendar date
/// (`2020-01-01 00:00:00 UTC`) before seeding `RealTimeClock`.
const MIN_PLAUSIBLE_EPOCH_SECS: u64 = 1_577_836_800;

// Linux UAPI `<linux/rtc.h>` ioctl numbers (identical on x86_64 and riscv64).
const RTC_UIE_ON: u32 = 0x0000_7003;
const RTC_UIE_OFF: u32 = 0x0000_7004;
const RTC_RD_TIME: u32 = 0x8024_7009;
const RTC_SET_TIME: u32 = 0x4024_700a;
const RTC_EPOCH_READ: u32 = 0x8008_700d;

/// Linux `struct rtc_time` (36 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct LinuxRtcTime {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
}

const _: () = {
    assert!(size_of::<LinuxRtcTime>() == 36);
};

impl From<RtcDateTime> for LinuxRtcTime {
    fn from(dt: RtcDateTime) -> Self {
        Self {
            tm_sec: i32::from(dt.second),
            tm_min: i32::from(dt.minute),
            tm_hour: i32::from(dt.hour),
            tm_mday: i32::from(dt.day),
            tm_mon: i32::from(dt.month.saturating_sub(1)),
            tm_year: i32::from(dt.year) - 1900,
            tm_wday: i32::from(dt.weekday),
            tm_yday: i32::from(dt.year_day()),
            tm_isdst: 0,
        }
    }
}

impl TryFrom<LinuxRtcTime> for RtcDateTime {
    type Error = Error;

    fn try_from(tm: LinuxRtcTime) -> Result<Self> {
        let year = u16::try_from(tm.tm_year.checked_add(1900).unwrap_or(-1))
            .map_err(|_| errno!(EINVAL, "rtc year out of range"))?;
        let month = u8::try_from(tm.tm_mon.checked_add(1).unwrap_or(-1))
            .map_err(|_| errno!(EINVAL, "rtc month out of range"))?;
        let day = u8::try_from(tm.tm_mday).map_err(|_| errno!(EINVAL, "rtc day out of range"))?;
        let hour = u8::try_from(tm.tm_hour).map_err(|_| errno!(EINVAL, "rtc hour out of range"))?;
        let minute =
            u8::try_from(tm.tm_min).map_err(|_| errno!(EINVAL, "rtc minute out of range"))?;
        let second =
            u8::try_from(tm.tm_sec).map_err(|_| errno!(EINVAL, "rtc second out of range"))?;
        let dt = Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            weekday: 0,
        };
        let epoch = dt
            .to_unix_secs()
            .map_err(|_| errno!(EINVAL, "invalid calendar rtc_time"))?;
        Ok(Self::from_unix_secs(epoch))
    }
}

fn rtc_err_to_errno(err: RtcError) -> Error {
    match err {
        RtcError::IoError => errno!(EIO, "rtc hardware I/O error"),
        RtcError::InvalidTime => errno!(EINVAL, "rtc time invalid or low-voltage"),
        RtcError::InvalidArgument => errno!(EINVAL, "invalid rtc argument"),
        RtcError::Unsupported => errno!(EOPNOTSUPP, "unsupported rtc operation"),
    }
}

struct RtcSysEntry {
    rtc: Arc<dyn PlatformRtc>,
    hctosys: AtomicBool,
}

struct RtcClass;

fn show_rtc_name(dev: &ClassDevice<RtcClass>, w: &mut dyn Write) -> DevResult<()> {
    writeln!(w, "{}", dev.payload().rtc.name()).map_err(|_| DevError::Format)
}

fn show_rtc_date(dev: &ClassDevice<RtcClass>, w: &mut dyn Write) -> DevResult<()> {
    let dt = dev
        .payload()
        .rtc
        .read_time()
        .map_err(|_| DevError::Attribute)?;
    writeln!(w, "{:04}-{:02}-{:02}", dt.year, dt.month, dt.day).map_err(|_| DevError::Format)
}

fn show_rtc_time(dev: &ClassDevice<RtcClass>, w: &mut dyn Write) -> DevResult<()> {
    let dt = dev
        .payload()
        .rtc
        .read_time()
        .map_err(|_| DevError::Attribute)?;
    writeln!(w, "{:02}:{:02}:{:02}", dt.hour, dt.minute, dt.second).map_err(|_| DevError::Format)
}

fn show_rtc_since_epoch(dev: &ClassDevice<RtcClass>, w: &mut dyn Write) -> DevResult<()> {
    let dt = dev
        .payload()
        .rtc
        .read_time()
        .map_err(|_| DevError::Attribute)?;
    let epoch = dt.to_unix_secs().map_err(|_| DevError::Attribute)?;
    writeln!(w, "{epoch}").map_err(|_| DevError::Format)
}

fn show_rtc_hctosys(dev: &ClassDevice<RtcClass>, w: &mut dyn Write) -> DevResult<()> {
    let flag = u8::from(dev.payload().hctosys.load(Ordering::Acquire));
    writeln!(w, "{flag}").map_err(|_| DevError::Format)
}

static RTC_ATTRS: &[Attr<ClassDevice<RtcClass>>] = &[
    Attr::ro("name", show_rtc_name),
    Attr::ro("date", show_rtc_date),
    Attr::ro("time", show_rtc_time),
    Attr::ro("since_epoch", show_rtc_since_epoch),
    Attr::ro("hctosys", show_rtc_hctosys),
];

impl Class for RtcClass {
    const NAME: &'static str = "rtc";
    type Device = RtcSysEntry;

    fn devnode(&self, _dev: &ClassDevice<Self>) -> Option<DevNode> {
        Some(DevNode {
            path: None,
            mode: Some(0o644),
        })
    }

    fn dev_attrs(&self) -> &'static [Attr<ClassDevice<Self>>] {
        RTC_ATTRS
    }

    fn append_uevent_vars(&self, dev: &ClassDevice<Self>, vars: &mut UeventVars) -> DevResult<()> {
        vars.add("RTC_NAME", dev.payload().rtc.name())
    }
}

#[derive(Debug)]
struct RtcCharDevice {
    id: DeviceId,
    rtc: Arc<dyn PlatformRtc>,
}

impl Device for RtcCharDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        // `/dev/rtc{N}` is created by `aster_device::add_device` via `RtcClass`
        // together with `/sys/class/rtc/rtc{N}/dev`.
        None
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(RtcFile {
            rtc: Arc::clone(&self.rtc),
        }))
    }
}

struct RtcFile {
    rtc: Arc<dyn PlatformRtc>,
}

impl Pollable for RtcFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for RtcFile {
    fn read_at(
        &self,
        _offset: usize,
        _writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EINVAL, "use RTC_RD_TIME ioctl on /dev/rtc"))
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EINVAL, "use RTC_SET_TIME ioctl on /dev/rtc"))
    }
}

impl PerOpenFileOps for RtcFile {
    fn check_seekable(&self) -> Result<()> {
        Err(errno!(ESPIPE, "rtc device is not seekable"))
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            RTC_RD_TIME => {
                let dt = self.rtc.read_time().map_err(rtc_err_to_errno)?;
                let tm = LinuxRtcTime::from(dt);
                raw_ioctl.write_arg(&tm)?;
                Ok(0)
            }
            RTC_SET_TIME => {
                let tm: LinuxRtcTime = raw_ioctl.read_arg()?;
                let dt = RtcDateTime::try_from(tm)?;
                self.rtc.set_time(&dt).map_err(rtc_err_to_errno)?;
                Ok(0)
            }
            RTC_EPOCH_READ => {
                let epoch_base: u64 = 1900;
                raw_ioctl.write_arg(&epoch_base)?;
                Ok(0)
            }
            RTC_UIE_OFF => Ok(0),
            RTC_UIE_ON => Err(errno!(EINVAL, "rtc update irq not supported")),
            _ => Err(errno!(ENOTTY, "unknown rtc ioctl")),
        }
    }
}

struct PublishedRtcs {
    count: usize,
    clock_seeded: bool,
    _sys_devices: Vec<Arc<ClassDevice<RtcClass>>>,
}

static RTC_CLASS: Once<Arc<ClassHandle<RtcClass>>> = Once::new();
static PUBLISHED: Mutex<PublishedRtcs> = Mutex::new(PublishedRtcs {
    count: 0,
    clock_seeded: false,
    _sys_devices: Vec::new(),
});

/// Registers `/sys/class/rtc` during first-kthread device initialization.
pub(super) fn init_in_first_kthread() {
    let handle =
        aster_device::class::register(RtcClass).expect("failed to register /sys/class/rtc");
    RTC_CLASS.call_once(|| handle);
}

/// Publishes any newly registered [`PlatformRtc`] instances as `/dev/rtc{N}`
/// and `/sys/class/rtc/rtc{N}`, and seeds [`RealTimeClock`] from the first
/// valid RTC if the system clock is still uninitialized.
pub fn sync_rtc_devices_and_seed_clock() {
    let Some(class_handle) = RTC_CLASS.get() else {
        return;
    };

    let rtcs = aster_time::platform_rtcs();
    let mut state = PUBLISHED.lock();

    for (idx, rtc) in rtcs.iter().enumerate().skip(state.count) {
        let minor = idx as u32;
        let dev_id = DeviceId::new(MajorId::new(RTC_MAJOR), MinorId::new(minor));
        let char_dev = Arc::new(RtcCharDevice {
            id: dev_id,
            rtc: Arc::clone(rtc),
        });
        if let Err(err) = char::register(char_dev) {
            warn!("rtc: failed to register /dev/rtc{}: {:?}", idx, err);
        }

        let mut seeded_by_this = false;
        if !state.clock_seeded {
            let now_secs = RealTimeClock::get().read_time().as_secs();
            if now_secs < MIN_PLAUSIBLE_EPOCH_SECS
                && let Ok(dt) = rtc.read_time()
                && let Ok(epoch) = dt.to_unix_secs()
                && epoch >= MIN_PLAUSIBLE_EPOCH_SECS
                && RealTimeClock::set_time(Duration::from_secs(epoch)).is_ok()
            {
                state.clock_seeded = true;
                seeded_by_this = true;
                info!(
                    "rtc: seeded system wall clock from rtc{} ({}) -> {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                    idx,
                    rtc.name(),
                    dt.year,
                    dt.month,
                    dt.day,
                    dt.hour,
                    dt.minute,
                    dt.second
                );
            }
        }

        let sys_dev = ClassDevice::builder(
            class_handle,
            alloc::format!("rtc{idx}"),
            RtcSysEntry {
                rtc: Arc::clone(rtc),
                hctosys: AtomicBool::new(seeded_by_this),
            },
        )
        .devnum(DevNum::char(dev_id))
        .build();
        if let Err(err) = aster_device::add_device(&sys_dev) {
            warn!("rtc: failed to publish /sys/class/rtc/rtc{}: {}", idx, err);
        } else {
            state._sys_devices.push(sys_dev);
        }

        state.count += 1;
    }
}

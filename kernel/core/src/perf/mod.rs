// SPDX-License-Identifier: MPL-2.0

//! Software counters and per-thread timer sampling for `perf_event_open(2)`.
//!
//! Counters use the target thread's profiling clock; sampling shares the
//! timer interrupt with the internal profiler. Each sampled descriptor owns
//! a bounded, mmap-backed perf ring.

mod counting;
mod group;
pub(crate) use sampling::set_thread_enabled;
pub(crate) mod metadata;
mod sampling;
mod sysfs;

use core::{
    fmt::{self, Display},
    sync::atomic::{AtomicU64, Ordering},
};

pub(crate) use counting::TaskCounters;
use ostd::{cpu::CpuId, mm::VmIo, timer::Jiffies};
pub(crate) use sampling::{SampleConfig, is_active as sampling_active, tick as sample_tick};
pub(crate) use sysfs::init_in_first_kthread;

use crate::{
    events::IoEvents,
    fs::{
        file::{
            AccessMode, FileCommon, FileLike, MappableObject, StatusFlags,
            file_table::{FdFlags, WithFileTable},
        },
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::{
        posix_thread::{AsPosixThread, FileTableRefMut},
        signal::{PollHandle, Pollable},
    },
    thread::Thread,
    time::clocks::ProfClock,
    util::ioctl::RawIoctl,
    vm::vmar::FileMmapRequest,
};

/// `PERF_TYPE_SOFTWARE`.
const PERF_TYPE_SOFTWARE: u32 = 1;
/// `PERF_COUNT_SW_CPU_CLOCK`.
const PERF_COUNT_SW_CPU_CLOCK: u64 = 0;
/// `PERF_COUNT_SW_TASK_CLOCK`.
const PERF_COUNT_SW_TASK_CLOCK: u64 = 1;

const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1;
const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
const PERF_FORMAT_ID: u64 = 1 << 2;
const PERF_FORMAT_GROUP: u64 = 1 << 3;
const PERF_FORMAT_LOST: u64 = 1 << 4;

const PERF_IOC_FLAG_GROUP: usize = 1;
const PERF_EVENT_IOC_ENABLE: u32 = 0x2400;
const PERF_EVENT_IOC_DISABLE: u32 = 0x2401;
const PERF_EVENT_IOC_REFRESH: u32 = 0x2402;
const PERF_EVENT_IOC_RESET: u32 = 0x2403;
const PERF_EVENT_IOC_SET_OUTPUT: u32 = 0x2405;
const PERF_EVENT_IOC_PERIOD: u32 = 0x4008_2404;
const PERF_EVENT_IOC_ID: u32 = 0x8008_2407;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// What the file counts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SoftwareEvent {
    /// CPU time while the target is scheduled, at the profiling clock's
    /// timer-tick resolution. Sleeping time must not contribute.
    CpuClock,
    /// CPU time of the target and, when requested, its inherited descendants.
    TaskClock,
    /// A metadata-only event: it never produces samples or CPU counts.
    Dummy,
}

impl SoftwareEvent {
    pub(crate) fn try_from_config(config: u64) -> Result<Self> {
        match config {
            PERF_COUNT_SW_CPU_CLOCK => Ok(Self::CpuClock),
            PERF_COUNT_SW_TASK_CLOCK => Ok(Self::TaskClock),
            9 => Ok(Self::Dummy),
            _ => return Err(errno!(EOPNOTSUPP, "unsupported software perf event")),
        }
    }
}

/// The counting state guarded by one lock.
struct State {
    enabled: bool,
    /// Closed intervals, in nanoseconds.
    accumulated_value: u64,
    accumulated_time: u64,
    /// The raw counter and wall time when the open interval began.
    start_value: u64,
    start_time: u64,
}

impl State {
    fn new(disabled: bool, raw: u64, wall: u64) -> Self {
        Self {
            enabled: !disabled,
            accumulated_value: 0,
            accumulated_time: 0,
            start_value: raw,
            start_time: wall,
        }
    }

    fn value(&self, raw: u64) -> u64 {
        self.accumulated_value.saturating_add(if self.enabled {
            raw.saturating_sub(self.start_value)
        } else {
            0
        })
    }

    fn enabled_time(&self, wall: u64) -> u64 {
        self.accumulated_time.saturating_add(if self.enabled {
            wall.saturating_sub(self.start_time)
        } else {
            0
        })
    }

    fn enable(&mut self, raw: u64, wall: u64) {
        if !self.enabled {
            self.enabled = true;
            self.start_value = raw;
            self.start_time = wall;
        }
    }

    fn disable(&mut self, raw: u64, wall: u64) {
        if self.enabled {
            self.accumulated_value = self
                .accumulated_value
                .saturating_add(raw.saturating_sub(self.start_value));
            self.accumulated_time = self
                .accumulated_time
                .saturating_add(wall.saturating_sub(self.start_time));
            self.enabled = false;
        }
    }

    fn reset(&mut self, raw: u64) {
        self.accumulated_value = 0;
        if self.enabled {
            self.start_value = raw;
        }
    }
}

/// CPU domains and task inheritance options for a counting event.
#[derive(Clone, Copy)]
pub(crate) struct CountingConfig {
    pub(crate) inherit: bool,
    pub(crate) inherit_thread: bool,
    pub(crate) enable_on_exec: bool,
    pub(crate) count_user: bool,
    pub(crate) count_kernel: bool,
}

enum EventCounter {
    Task(Arc<counting::Counter>),
    Cpu(Arc<sampling::Sampler>),
}

/// The file behind one `perf_event_open` descriptor.
pub(crate) struct PerfEventFile {
    id: u64,
    sampler: Option<Arc<sampling::Sampler>>,
    event: SoftwareEvent,
    inherit: bool,
    read_format: u64,
    counter: EventCounter,
    cpu: Option<CpuId>,
    common: FileCommon,
}

impl PerfEventFile {
    pub(crate) fn new(
        event: SoftwareEvent,
        counting: CountingConfig,
        read_format: u64,
        disabled: bool,
        thread: Arc<Thread>,
        sample: Option<SampleConfig>,
        leader: Option<&Self>,
    ) -> Result<Self> {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let target = thread.as_posix_thread().unwrap();
        let counters = target.perf_counters();
        let group = if counting.inherit || sample.is_some() {
            if leader.is_some() || read_format & PERF_FORMAT_GROUP != 0 {
                return Err(errno!(
                    EOPNOTSUPP,
                    "only ordinary task counters can be grouped"
                ));
            }
            None
        } else {
            let parent = leader
                .map(|file| file.membership().ok_or(Errno::EINVAL))
                .transpose()?;
            Some(group::Membership::new(id, counters.id(), parent)?)
        };
        let counter = counters.attach_event(
            counting,
            target.prof_clock().clone(),
            disabled,
            group,
            || {
                sample
                    .map(|config| sampling::Sampler::register(&thread, id, config, !disabled))
                    .transpose()
            },
        )?;
        Ok(Self {
            id,
            sampler: counter.sampler.clone(),
            event,
            inherit: counting.inherit,
            read_format,
            counter: EventCounter::Task(counter),
            cpu: None,
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "anon_inode:[perf_event]".to_string()),
                AccessMode::O_RDWR,
                StatusFlags::empty(),
            ),
        })
    }

    pub(crate) fn new_cpu(
        event: SoftwareEvent,
        read_format: u64,
        disabled: bool,
        cpu: CpuId,
        sample: SampleConfig,
    ) -> Result<Self> {
        if read_format & PERF_FORMAT_GROUP != 0 {
            return Err(errno!(EOPNOTSUPP, "perf groups are not supported"));
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let sampler = sampling::Sampler::register_cpu(cpu, id, sample, !disabled)?;
        Ok(Self {
            id,
            counter: EventCounter::Cpu(sampler.clone()),
            cpu: Some(cpu),
            sampler: Some(sampler),
            event,
            inherit: false,
            read_format,
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "anon_inode:[perf_event]".to_string()),
                AccessMode::O_RDWR,
                StatusFlags::empty(),
            ),
        })
    }

    fn membership(&self) -> Option<&group::Membership> {
        match &self.counter {
            EventCounter::Task(counter) => counter.group.as_ref(),
            EventCounter::Cpu(_) => None,
        }
    }

    fn set_enabled(&self, enabled: bool, all: bool) {
        if let Some(sampler) = &self.sampler {
            sampler.set_enabled(enabled);
        }
        if let EventCounter::Task(counter) = &self.counter {
            if let Some(group) = &counter.group {
                let scope = if all {
                    group::Scope::Group
                } else {
                    group::Scope::Event
                };
                group.set_enabled(counter, enabled, scope);
            } else {
                counter.set_enabled(enabled);
            }
        }
    }

    fn reset(&self, all: bool) {
        if all
            && let EventCounter::Task(counter) = &self.counter
            && let Some(group) = &counter.group
        {
            group.reset(counter);
            return;
        }
        match &self.counter {
            EventCounter::Task(counter) => counter.reset(),
            EventCounter::Cpu(sampler) => sampler.reset_counter(),
        }
    }

    fn read_value(&self) -> (u64, u64) {
        match &self.counter {
            EventCounter::Task(counter) => counter.read_value(),
            EventCounter::Cpu(sampler) => sampler.read_counter(),
        }
    }
}

fn clock_value(clock: &ProfClock, count_user: bool, count_kernel: bool) -> u64 {
    let user = if count_user {
        clock.user_clock().read_time().as_nanos() as u64
    } else {
        0
    };
    let kernel = if count_kernel {
        clock.kernel_clock().read_time().as_nanos() as u64
    } else {
        0
    };
    user.saturating_add(kernel)
}

fn wall_ns() -> u64 {
    Jiffies::elapsed().as_duration().as_nanos() as u64
}

impl Pollable for PerfEventFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.sampler
            .as_ref()
            .map_or(IoEvents::empty(), |sampler| sampler.poll(mask, poller))
    }
}

impl Drop for PerfEventFile {
    fn drop(&mut self) {
        if let Some(group) = self.membership() {
            group.leave();
        }
        if let Some(sampler) = &self.sampler {
            sampler.unregister();
        }
    }
}

impl FileLike for PerfEventFile {
    fn ioctl_with_table(
        &self,
        raw_ioctl: RawIoctl,
        table: &mut FileTableRefMut,
    ) -> Option<Result<i32>> {
        if raw_ioctl.cmd() != PERF_EVENT_IOC_SET_OUTPUT {
            return None;
        }
        Some((|| {
            let raw_fd = i32::try_from(raw_ioctl.arg()).map_err(|_| Error::new(Errno::EBADF))?;
            let file = table.read_with(|table| table.get_file(raw_fd.try_into()?).cloned())?;
            let target = file.downcast_ref::<Self>().ok_or(Errno::EINVAL)?;
            if self.cpu != target.cpu {
                return Err(errno!(EINVAL));
            }
            self.sampler
                .as_ref()
                .ok_or(Errno::EINVAL)?
                .redirect_to(target.sampler.as_ref().ok_or(Errno::EINVAL)?)?;
            Ok(0)
        })())
    }

    fn read(&self, writer: &mut VmWriter) -> Result<usize> {
        let mut fields = Vec::with_capacity(5);
        let grouped = self.read_format & PERF_FORMAT_GROUP != 0;
        let mut single = [(0, 0)];
        let group_values;
        let (time_enabled, values) = if grouped {
            let EventCounter::Task(counter) = &self.counter else {
                return Err(errno!(EOPNOTSUPP));
            };
            let (time, values) = self.membership().ok_or(Errno::EOPNOTSUPP)?.read(counter);
            fields.push(values.len() as u64);
            group_values = values;
            (time, group_values.as_slice())
        } else {
            let (value, time) = self.read_value();
            fields.push(value);
            single[0] = (value, self.id);
            (time, single.as_slice())
        };
        if self.read_format & PERF_FORMAT_TOTAL_TIME_ENABLED != 0 {
            fields.push(time_enabled);
        }
        if self.read_format & PERF_FORMAT_TOTAL_TIME_RUNNING != 0 {
            // This kernel never multiplexes, so running time equals enabled.
            fields.push(time_enabled);
        }
        for &(value, id) in values {
            if grouped {
                fields.push(value);
            }
            if self.read_format & PERF_FORMAT_ID != 0 {
                fields.push(id);
            }
            if self.read_format & PERF_FORMAT_LOST != 0 {
                fields.push(self.sampler.as_ref().map_or(0, |sampler| sampler.lost()));
            }
        }

        let bytes = fields.len() * size_of::<u64>();
        if writer.avail() < bytes {
            return Err(errno!(EINVAL, "the perf counter buffer is too small"));
        }
        for field in fields {
            writer.write_val(&field)?;
        }
        Ok(bytes)
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        let group = raw_ioctl.arg() & PERF_IOC_FLAG_GROUP != 0;
        match raw_ioctl.cmd() {
            PERF_EVENT_IOC_ENABLE => self.set_enabled(true, group),
            PERF_EVENT_IOC_DISABLE => self.set_enabled(false, group),
            PERF_EVENT_IOC_RESET => self.reset(group),
            // `perf` tolerates a refresh/period that does nothing; the
            // counter is free-running rather than period-based.
            PERF_EVENT_IOC_REFRESH | PERF_EVENT_IOC_PERIOD if self.sampler.is_none() => {}
            PERF_EVENT_IOC_ID => {
                crate::context::current_userspace!().write_val(raw_ioctl.arg(), &self.id)?;
            }
            _ => {
                return Err(errno!(ENOTTY, "unknown perf event ioctl"));
            }
        }
        Ok(0)
    }

    fn mappable(&self, request: FileMmapRequest) -> Result<MappableObject<'_>> {
        let sampler = self.sampler.as_ref().ok_or(Errno::ENODEV)?;
        if !request.is_shared() || request.offset() != 0 {
            return Err(errno!(EINVAL));
        }
        Ok(MappableObject::Vmo(sampler.map(request.size())?))
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo {
            event: &'static str,
            inherit: bool,
            enabled: bool,
            cpu: Option<CpuId>,
        }

        impl Display for FdInfo {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                writeln!(f, "pos:\t0")?;
                writeln!(f, "flags:\t0")?;
                writeln!(f, "perf_event:\t{}", self.event)?;
                writeln!(f, "inherit:\t{}", u8::from(self.inherit))?;
                writeln!(f, "enabled:\t{}", u8::from(self.enabled))?;
                writeln!(
                    f,
                    "cpu:\t{}",
                    self.cpu.map_or(-1, |cpu| u32::from(cpu) as i32)
                )
            }
        }

        let event = match self.event {
            SoftwareEvent::CpuClock => "cpu-clock",
            SoftwareEvent::TaskClock => "task-clock",
            SoftwareEvent::Dummy => "dummy",
        };
        let enabled = match &self.counter {
            EventCounter::Task(counter) => counter.is_enabled(),
            EventCounter::Cpu(sampler) => sampler.is_enabled(),
        };
        Box::new(FdInfo {
            event,
            inherit: self.inherit,
            enabled,
            cpu: self.cpu,
        })
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn enable_accumulates_closed_intervals() {
        let mut state = State::new(true, 100, 1_000);
        state.enable(100, 1_000);
        state.disable(150, 1_100);
        assert_eq!(state.value(999), 50);
        assert_eq!(state.enabled_time(999), 100);

        state.enable(200, 2_000);
        assert_eq!(state.value(260), 110);
        assert_eq!(state.enabled_time(2_100), 200);
    }

    #[ktest]
    fn reset_keeps_the_open_interval() {
        let mut state = State::new(false, 10, 100);
        state.disable(20, 150);
        state.enable(30, 200);
        state.reset(40);
        assert_eq!(state.value(50), 10);
        assert_eq!(state.enabled_time(300), 150);
    }

    #[ktest]
    fn clock_filters_select_user_and_kernel_ticks() {
        let clock = ProfClock::new();
        clock.user_clock().add_jiffies(3);
        clock.kernel_clock().add_jiffies(2);
        let user = clock_value(&clock, true, false);
        let kernel = clock_value(&clock, false, true);
        assert!(user > kernel && kernel > 0);
        assert_eq!(clock_value(&clock, true, true), user + kernel);
        assert_eq!(clock_value(&clock, false, false), 0);
    }

    #[ktest]
    fn event_config_selects_a_counter() {
        assert_eq!(
            SoftwareEvent::try_from_config(PERF_COUNT_SW_TASK_CLOCK).unwrap(),
            SoftwareEvent::TaskClock
        );
        assert_eq!(
            SoftwareEvent::try_from_config(PERF_COUNT_SW_CPU_CLOCK).unwrap(),
            SoftwareEvent::CpuClock
        );
        assert_eq!(
            SoftwareEvent::try_from_config(2).unwrap_err().error(),
            Errno::EOPNOTSUPP
        );
    }
}

pub(crate) fn on_timer_sample(pc: usize, user: bool) {
    if sampling_active() {
        let task = ostd::task::Task::current();
        let thread = task
            .as_ref()
            .and_then(|task| crate::thread::AsThread::as_thread(&**task));
        let (pid, tid) = task
            .as_ref()
            .map(|task| crate::thread::task_ids(task))
            .unwrap_or((0, 0));
        sample_tick(thread.map(Arc::as_ref), pid, tid, pc, user);
    }
}

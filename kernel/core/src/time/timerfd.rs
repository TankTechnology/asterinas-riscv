// SPDX-License-Identifier: MPL-2.0

use alloc::sync::Weak;
use core::{
    fmt::Display,
    sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering},
    time::Duration,
};

use atomic_integer_wrapper::define_atomic_version_of_integer_like_type;
use ostd::sync::Mutex;
use spin::Once;

use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, CreationFlags, FileCommon, FileLike, StatusFlags, file_table::FdFlags},
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::signal::{PollHandle, Pollable, Pollee},
    syscall::{ClockId, create_timer_for_clock},
    time::{
        Clock, Timer, clockid_t,
        clocks::{MonotonicClock, RealTimeClock},
        timer::{Timeout, TimerGuard},
    },
};

/// Sentinel offset marking a timerfd canceled by a wall-clock change (`KTIME_MAX`).
const MOFFS_CANCELED: i64 = i64::MAX;

static CANCEL_LIST: Once<Mutex<Vec<Weak<TimerfdFile>>>> = Once::new();

fn cancel_list() -> &'static Mutex<Vec<Weak<TimerfdFile>>> {
    CANCEL_LIST.call_once(|| Mutex::new(Vec::new()))
}

/// Monotonic-to-realtime offset (`ktime_mono_to_real(0)` equivalent).
fn current_moffs_ns() -> i64 {
    let real_ns = RealTimeClock::get().read_time().as_nanos() as i128;
    let mono_ns = MonotonicClock::get().read_time().as_nanos() as i128;
    (real_ns - mono_ns).clamp(i64::MIN as i128 + 1, i64::MAX as i128 - 1) as i64
}

/// Notifies cancelable timerfds after the wall clock was set (`timerfd_clock_was_set`).
pub(crate) fn on_clock_was_set() {
    let moffs_now = current_moffs_ns();
    let list = cancel_list().lock();
    for weak in list.iter() {
        if let Some(file) = weak.upgrade() {
            file.notify_clock_change(moffs_now);
        }
    }
    drop(list);

    // Prune dead weak references outside the iteration above's borrow scope.
    let mut list = cancel_list().lock();
    list.retain(|weak| weak.upgrade().is_some());
}

/// A file-like object representing a timer that can be used with file descriptors.
pub(crate) struct TimerfdFile {
    clockid: clockid_t,
    timer: Arc<Timer>,
    ticks: Arc<AtomicU64>,
    pollee: Pollee,
    settime_flags: AtomicTFDSetTimeFlags,
    might_cancel: AtomicBool,
    moffs_ns: AtomicI64,
    self_ref: Once<Weak<TimerfdFile>>,
    common: FileCommon,
}

bitflags! {
    /// The flags used for timerfd-related operations.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct TFDFlags: u32 {
        const TFD_CLOEXEC  = CreationFlags::O_CLOEXEC.bits();
        const TFD_NONBLOCK = StatusFlags::O_NONBLOCK.bits();
    }
}

// Required by `define_atomic_version_of_integer_like_type`.
impl TryFrom<u32> for TFDFlags {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self> {
        Self::from_bits(value).ok_or_else(|| errno!(EINVAL, "invalid TFDFlags"))
    }
}

// Required by `define_atomic_version_of_integer_like_type`.
impl From<TFDFlags> for u32 {
    fn from(value: TFDFlags) -> Self {
        value.bits()
    }
}

bitflags! {
    /// The flags used for timerfd settime operations.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct TFDSetTimeFlags: u32 {
        const TFD_TIMER_ABSTIME       = 0x1;
        const TFD_TIMER_CANCEL_ON_SET = 0x2;
    }
}

// Required by `define_atomic_version_of_integer_like_type`.
impl TryFrom<u32> for TFDSetTimeFlags {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self> {
        Self::from_bits(value).ok_or_else(|| errno!(EINVAL, "invalid TFDSetTimeFlags"))
    }
}

// Required by `define_atomic_version_of_integer_like_type`.
impl From<TFDSetTimeFlags> for u32 {
    fn from(value: TFDSetTimeFlags) -> Self {
        value.bits()
    }
}

define_atomic_version_of_integer_like_type!(TFDSetTimeFlags, try_from = true, {
    /// An atomic version of `TFDSetTimeFlags`.
    #[derive(Debug, Default)]
    struct AtomicTFDSetTimeFlags(AtomicU32);
});

impl TimerfdFile {
    /// Creates a new `TimerfdFile` instance.
    pub(crate) fn new(clock_id: ClockId, flags: TFDFlags, ctx: &Context) -> Result<Self> {
        let is_valid = matches!(
            clock_id,
            ClockId::CLOCK_REALTIME | ClockId::CLOCK_MONOTONIC | ClockId::CLOCK_BOOTTIME
        );
        if !is_valid {
            return Err(errno!(EINVAL, "invalid clock ID"));
        }

        let ticks = Arc::new(AtomicU64::new(0));
        let pollee = Pollee::new();

        let timer = {
            let ticks = ticks.clone();
            let pollee = pollee.clone();

            let expired_fn = move |_guard: TimerGuard| {
                ticks.fetch_add(1, Ordering::Relaxed);
                pollee.notify(IoEvents::IN);
            };
            create_timer_for_clock(clock_id, expired_fn, ctx)
        }?;

        let pseudo_path = AnonInodeFs::new_path(|_| "anon_inode:[timerfd]".to_string());
        let status_flags = if flags.contains(TFDFlags::TFD_NONBLOCK) {
            StatusFlags::O_NONBLOCK
        } else {
            StatusFlags::empty()
        };

        Ok(TimerfdFile {
            clockid: clock_id as clockid_t,
            timer,
            ticks,
            pollee,
            settime_flags: AtomicTFDSetTimeFlags::default(),
            might_cancel: AtomicBool::new(false),
            moffs_ns: AtomicI64::new(current_moffs_ns()),
            self_ref: Once::new(),
            // Reference: <https://elixir.bootlin.com/linux/v7.0/source/fs/timerfd.c#L436>.
            common: FileCommon::new(pseudo_path, AccessMode::O_RDWR, status_flags),
        })
    }

    pub(crate) fn init_self_ref(self: &Arc<Self>) {
        self.self_ref.call_once(|| Arc::downgrade(self));
    }

    fn take_canceled(&self) -> bool {
        if !self.might_cancel.load(Ordering::Relaxed) {
            return false;
        }
        let moffs = self.moffs_ns.load(Ordering::Relaxed);
        if moffs != MOFFS_CANCELED {
            return false;
        }
        self.moffs_ns.store(current_moffs_ns(), Ordering::Relaxed);
        true
    }

    fn notify_clock_change(&self, moffs_now: i64) {
        if !self.might_cancel.load(Ordering::Relaxed) {
            return;
        }
        let moffs = self.moffs_ns.load(Ordering::Relaxed);
        if moffs == MOFFS_CANCELED || moffs == moffs_now {
            return;
        }
        if self
            .moffs_ns
            .compare_exchange(moffs, MOFFS_CANCELED, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            self.ticks.fetch_add(1, Ordering::Relaxed);
            self.pollee.notify(IoEvents::IN);
        }
    }

    // Sets the timer's timeout and interval.
    //
    // The remaining time and old interval are saved before the settings are applied, and then
    // returned afterwards.
    pub(crate) fn set_time(
        &self,
        expire_time: Duration,
        interval: Duration,
        flags: TFDSetTimeFlags,
        ctx: &Context,
    ) -> Result<(Duration, Duration)> {
        let cancelable = self.clockid == ClockId::CLOCK_REALTIME as clockid_t
            && flags.contains(TFDSetTimeFlags::TFD_TIMER_ABSTIME)
            && flags.contains(TFDSetTimeFlags::TFD_TIMER_CANCEL_ON_SET);
        self.might_cancel.store(cancelable, Ordering::Relaxed);
        if cancelable {
            if let Some(self_weak) = self.self_ref.get() {
                let mut list = cancel_list().lock();
                list.retain(|w| w.upgrade().is_some());
                let ptr = Weak::as_ptr(self_weak);
                if !list.iter().any(|w| Weak::as_ptr(w) == ptr) {
                    list.push(self_weak.clone());
                }
            }
        }

        let mut timer_guard = self.timer.lock();

        let (old_interval, remain) = (timer_guard.interval(), timer_guard.remain());

        timer_guard.set_interval(interval);

        // Cancel the timer and clear the ticks counter.
        timer_guard.cancel();
        self.ticks.store(0, Ordering::Relaxed);
        self.pollee.invalidate();

        self.settime_flags.store(flags, Ordering::Relaxed);
        if expire_time != Duration::ZERO {
            let timeout = if flags.contains(TFDSetTimeFlags::TFD_TIMER_ABSTIME) {
                Timeout::When(
                    ctx.thread_local
                        .borrow_ns_proxy()
                        .time_ns()
                        .offsets()
                        .for_timer(self.timer.timer_manager(), expire_time),
                )
            } else {
                Timeout::After(expire_time)
            };

            timer_guard.set_timeout(timeout);
            drop(timer_guard);

            if self.take_canceled() {
                self.timer.lock().cancel();
                return Err(errno!(ECANCELED, "timer canceled by wall clock change"));
            }
        }

        Ok((old_interval, remain))
    }

    /// Gets the timer's remaining time and interval.
    pub(crate) fn get_time(&self) -> (Duration, Duration) {
        let timer_guard = self.timer.lock();
        (timer_guard.interval(), timer_guard.remain())
    }

    fn is_nonblocking(&self) -> bool {
        self.common.is_nonblocking()
    }

    fn try_read(&self, writer: &mut VmWriter) -> Result<()> {
        if self.take_canceled() {
            self.ticks.store(0, Ordering::Relaxed);
            self.timer.lock().cancel();
            self.pollee.invalidate();
            return Err(errno!(ECANCELED, "timerfd canceled by wall clock change"));
        }

        let ticks = self.ticks.fetch_and(0, Ordering::Relaxed);
        self.pollee.invalidate();

        if ticks == 0 {
            return Err(errno!(EAGAIN, "the counter is zero"));
        }

        writer.write_fallible(&mut ticks.as_bytes().into())?;

        Ok(())
    }

    fn check_io_events(&self) -> IoEvents {
        let mut events = IoEvents::empty();

        if self.ticks.load(Ordering::Relaxed) != 0 {
            events |= IoEvents::IN;
        }

        events
    }
}

impl Pollable for TimerfdFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.pollee
            .poll_with(mask, poller, || self.check_io_events())
    }
}

impl FileLike for TimerfdFile {
    fn read(&self, writer: &mut VmWriter) -> Result<usize> {
        let read_len = size_of::<u64>();

        if writer.avail() < read_len {
            return Err(errno!(EINVAL, "the timer buffer is too small"));
        }

        if self.is_nonblocking() {
            self.try_read(writer)?;
        } else {
            self.wait_events(IoEvents::IN, None, || self.try_read(writer))?;
        }

        Ok(read_len)
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo {
            flags: u32,
            clockid: i32,
            ticks: u64,
            settime_flags: u32,
            it_value: Duration,
            it_interval: Duration,
        }

        impl Display for FdInfo {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                writeln!(f, "pos:\t{}", 0)?;
                writeln!(f, "flags:\t0{:o}", self.flags)?;
                writeln!(f, "mnt_id:\t{}", AnonInodeFs::mount_node().id())?;
                writeln!(f, "ino:\t{}", AnonInodeFs::shared_inode().ino())?;
                writeln!(f, "clockid: {}", self.clockid)?;
                writeln!(f, "ticks: {}", self.ticks)?;
                writeln!(f, "settime flags: 0{:o}", self.settime_flags)?;
                writeln!(
                    f,
                    "it_value: ({}, {})",
                    self.it_value.as_secs(),
                    self.it_value.subsec_nanos()
                )?;
                writeln!(
                    f,
                    "it_interval: ({}, {})",
                    self.it_interval.as_secs(),
                    self.it_interval.subsec_nanos()
                )
            }
        }

        let mut flags = self.common.status_flags().bits() | self.common.access_mode() as u32;
        if fd_flags.contains(FdFlags::CLOEXEC) {
            flags |= CreationFlags::O_CLOEXEC.bits();
        }

        let timer_guard = self.timer.lock();
        Box::new(FdInfo {
            flags,
            clockid: self.clockid,
            ticks: self.ticks.load(Ordering::Relaxed),
            settime_flags: self.settime_flags.load(Ordering::Relaxed).bits(),
            it_value: timer_guard.remain(),
            it_interval: timer_guard.interval(),
        })
    }
}

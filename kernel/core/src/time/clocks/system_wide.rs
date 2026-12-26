// SPDX-License-Identifier: MPL-2.0

use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicI64, AtomicU32, Ordering},
    time::Duration,
};

use aster_time::{read_monotonic_time, read_system_time};
use ostd::{
    cpu::PinCurrentCpu,
    cpu_local,
    sync::SpinLock,
    task::disable_preempt,
    timer::{self, Jiffies},
};
use paste::paste;
use spin::Once;

use crate::time::{self, Clock, timer::TimerManager};

/// A clock that reads the jiffies and turns the counter into a `Duration`.
pub(crate) struct JiffiesClock {
    _private: (),
}

/// A clock that provides the current real time.
pub(crate) struct RealTimeClock {
    _private: (),
}

/// Wall-clock adjustment in signed nanoseconds applied by `clock_settime` / `adjtimex`.
static WALL_CLOCK_ADJUST_NANOS: AtomicI64 = AtomicI64::new(0);

pub(crate) fn apply_wall_clock_adjust(raw: Duration) -> Duration {
    let adjust_nanos = WALL_CLOCK_ADJUST_NANOS.load(Ordering::Acquire);
    if adjust_nanos == 0 {
        return raw;
    }
    if adjust_nanos > 0 {
        raw.saturating_add(Duration::from_nanos(adjust_nanos as u64))
    } else {
        raw.saturating_sub(Duration::from_nanos(adjust_nanos.unsigned_abs()))
    }
}

impl RealTimeClock {
    /// Sets the wall clock (`CLOCK_REALTIME`) to `target` duration since the Unix epoch.
    pub(crate) fn set_time(target: Duration) -> crate::prelude::Result<()> {
        use crate::prelude::errno;
        if target < read_monotonic_time() || target.as_nanos() > i64::MAX as u128 {
            return Err(errno!(EINVAL, "wall clock outside the supported range"));
        }
        let raw = read_system_time().since_epoch();
        let adjust = (target.as_nanos() as i128) - (raw.as_nanos() as i128);
        let adjust_i64 =
            i64::try_from(adjust).map_err(|_| errno!(EINVAL, "wall clock adjustment overflows"))?;
        WALL_CLOCK_ADJUST_NANOS.store(adjust_i64, Ordering::Release);

        crate::time::timerfd::on_clock_was_set();
        update_coarse_clock();
        #[cfg(not(target_arch = "loongarch64"))]
        crate::vdso::on_wall_clock_change();
        Ok(())
    }
    /// Gets the singleton of this clock.
    pub(crate) fn get() -> &'static Arc<RealTimeClock> {
        CLOCK_REALTIME_INSTANCE.get().unwrap()
    }

    /// Gets the CPU-local system-wide [`TimerManager`] singleton of this clock.
    pub(crate) fn timer_manager() -> &'static Arc<TimerManager> {
        let preempt_guard = disable_preempt();
        CLOCK_REALTIME_MANAGER
            .get_on_cpu(preempt_guard.current_cpu())
            .get()
            .unwrap()
    }
}

/// The TAI offset is supplied by userspace and starts at zero.
static TAI_OFFSET_SECONDS: AtomicU32 = AtomicU32::new(0);

pub(crate) fn tai_offset_seconds() -> u32 {
    TAI_OFFSET_SECONDS.load(Ordering::Acquire)
}

pub(crate) fn set_tai_offset_seconds(seconds: u32) {
    if TAI_OFFSET_SECONDS.swap(seconds, Ordering::AcqRel) != seconds {
        #[cfg(not(target_arch = "loongarch64"))]
        crate::vdso::on_wall_clock_change();
    }
}

/// International Atomic Time, derived from realtime and the configured TAI–UTC offset.
pub(crate) struct TaiClock {
    _private: (),
}

impl TaiClock {
    pub(crate) fn get() -> &'static Arc<Self> {
        CLOCK_TAI_INSTANCE.get().unwrap()
    }

    pub(crate) fn timer_manager() -> &'static Arc<TimerManager> {
        let preempt_guard = disable_preempt();
        CLOCK_TAI_MANAGER
            .get_on_cpu(preempt_guard.current_cpu())
            .get()
            .unwrap()
    }
}

// A TAI offset change must still expire pending TAI timers.
impl Clock for TaiClock {
    fn read_time(&self) -> Duration {
        RealTimeClock::get()
            .read_time()
            .saturating_add(Duration::from_secs(tai_offset_seconds().into()))
    }
}

/// A clock that measures time in a way that is monotonically increasing
/// since the system was booted.
pub(crate) struct MonotonicClock {
    _private: (),
}

#[cfg(target_arch = "riscv64")]
cpu_local! {
    static WAIT_TIMERS: Once<Arc<TimerManager>> = Once::new();
}

impl MonotonicClock {
    // A one-shot wait is armed and consumed on the same hart. Other timers
    // may be rearmed from a different CPU and still need the shared queue.
    #[cfg(target_arch = "riscv64")]
    pub(crate) fn wait_manager<'a>(
        manager: &'a Arc<TimerManager>,
        guard: &impl PinCurrentCpu,
    ) -> &'a Arc<TimerManager> {
        let cpu = guard.current_cpu();
        if CLOCK_MONOTONIC_MANAGER
            .get_on_cpu(cpu)
            .get()
            .is_some_and(|shared| Arc::ptr_eq(shared, manager))
        {
            return WAIT_TIMERS.get_on_cpu(cpu).get().unwrap();
        }
        manager
    }

    /// Gets the singleton of this clock.
    pub(crate) fn get() -> &'static Arc<MonotonicClock> {
        CLOCK_MONOTONIC_INSTANCE.get().unwrap()
    }

    /// Gets the CPU-local system-wide [`TimerManager`] singleton of this clock.
    pub(crate) fn timer_manager() -> &'static Arc<TimerManager> {
        let preempt_guard = disable_preempt();
        CLOCK_MONOTONIC_MANAGER
            .get_on_cpu(preempt_guard.current_cpu())
            .get()
            .unwrap()
    }
}

/// A coarse-grained version of the real-time clock.
///
/// This clock will maintain a record to [`RealTimeClock`]. This record
/// will be updated during each system timer interruption. Reading this clock
/// will directly reads the value of the record instead of calculating the time
/// based on the clocksource. Therefore, it is faster but less accurate.
///
/// Usually, it will not be used to create a timer.
pub(crate) struct RealTimeCoarseClock {
    _private: (),
}

impl RealTimeCoarseClock {
    /// Gets the singleton of this clock.
    pub(crate) fn get() -> &'static Arc<RealTimeCoarseClock> {
        CLOCK_REALTIME_COARSE_INSTANCE.get().unwrap()
    }

    /// Returns a reference to the current value of this clock.
    fn current_ref() -> &'static Once<SpinLock<Duration>> {
        static CURRENT: Once<SpinLock<Duration>> = Once::new();

        &CURRENT
    }
}

/// A coarse-grained version of the monotonic clock.
///
/// This clock is based on [`RealTimeCoarseClock`].
///
/// Usually, it will not be used to create a timer.
pub(crate) struct MonotonicCoarseClock {
    _private: (),
}

impl MonotonicCoarseClock {
    /// Gets the singleton of this clock.
    pub(crate) fn get() -> &'static Arc<MonotonicCoarseClock> {
        CLOCK_MONOTONIC_COARSE_INSTANCE.get().unwrap()
    }

    fn current_ref() -> &'static Once<SpinLock<Duration>> {
        static CURRENT: Once<SpinLock<Duration>> = Once::new();

        &CURRENT
    }
}

/// A clock that provides raw monotonic time that is not influenced by NTP corrections.
///
/// Note: Currently, we have not implement NTP corrections, so we treat this clock as the
/// [`MonotonicClock`].
pub(crate) struct MonotonicRawClock {
    _private: (),
}

impl MonotonicRawClock {
    /// Gets the singleton of this clock.
    pub(crate) fn get() -> &'static Arc<MonotonicRawClock> {
        CLOCK_MONOTONIC_RAW_INSTANCE.get().unwrap()
    }
}

/// A clock that measures the time elapsed since the system was booted, including time when the
/// system was suspended.
///
/// Note: Currently, the system will not be suspended, so we treat this clock as the
/// [`MonotonicClock`].
pub(crate) struct BootTimeClock {
    _private: (),
}

impl BootTimeClock {
    /// Gets the singleton of this clock.
    pub(crate) fn get() -> &'static Arc<BootTimeClock> {
        CLOCK_BOOTTIME_INSTANCE.get().unwrap()
    }

    /// Gets the CPU-local system-wide [`TimerManager`] singleton of this clock.
    pub(crate) fn timer_manager() -> &'static Arc<TimerManager> {
        let preempt_guard = disable_preempt();
        CLOCK_BOOTTIME_MANAGER
            .get_on_cpu(preempt_guard.current_cpu())
            .get()
            .unwrap()
    }
}

impl Clock for JiffiesClock {
    fn read_time(&self) -> Duration {
        Jiffies::elapsed().as_duration()
    }
}

impl Clock for RealTimeClock {
    fn uses_monotonic_for_relative_timeouts(&self) -> bool {
        true
    }

    fn read_time(&self) -> Duration {
        apply_wall_clock_adjust(read_system_time().since_epoch())
    }
}

impl Clock for MonotonicClock {
    fn read_time(&self) -> Duration {
        read_monotonic_time()
    }
}

impl Clock for RealTimeCoarseClock {
    fn read_time(&self) -> Duration {
        #[cfg(not(target_arch = "loongarch64"))]
        if let Some((real, _)) = crate::vdso::coarse_times() {
            return real;
        }
        *Self::current_ref().get().unwrap().disable_irq().lock()
    }
}

impl Clock for MonotonicCoarseClock {
    fn read_time(&self) -> Duration {
        #[cfg(not(target_arch = "loongarch64"))]
        if let Some((_, mono)) = crate::vdso::coarse_times() {
            return mono;
        }
        *Self::current_ref().get().unwrap().disable_irq().lock()
    }
}

impl Clock for MonotonicRawClock {
    fn read_time(&self) -> Duration {
        read_monotonic_time()
    }
}

impl Clock for BootTimeClock {
    fn read_time(&self) -> Duration {
        read_monotonic_time()
    }
}

/// Defines the system-wide clocks.
macro_rules! define_system_clocks {
    ($($clock_id:ident => $clock_type:ident,)*) => {
        $(
            paste! {
                pub(crate) static [<$clock_id _INSTANCE>]: Once<Arc<$clock_type>> = Once::new();
            }
        )*

        fn _init_system_wide_clocks() {
            $(
                let clock = Arc::new(
                    $clock_type {
                        _private: (),
                    }
                );
                paste! {
                    [<$clock_id _INSTANCE>].call_once(|| clock.clone());
                }
            )*
        }
    }
}

/// Defines the timer managers of some system-wide clocks.
macro_rules! define_timer_managers {
    ($($clock_id:ident,)*) => {
        $(
            paste! {
                cpu_local! {
                    pub(crate) static [<$clock_id _MANAGER>]: Once<Arc<TimerManager>> = Once::new();
                }
            }
        )*

        fn _init_system_wide_timer_managers() {
            $(
                let clock = paste! {[<$clock_id _INSTANCE>].get().unwrap().clone()};
                let timer_manager = TimerManager::new_system_wide(clock);
                for cpu in ostd::cpu::all_cpus() {
                    paste! {
                        [<$clock_id _MANAGER>].get_on_cpu(cpu).call_once(|| timer_manager.clone());
                    }
                }
                let callback = || {
                    let preempt_guard = ostd::task::disable_preempt();
                    let cpu = preempt_guard.current_cpu();
                    paste! {
                        [<$clock_id _MANAGER>].get_on_cpu(cpu).get().unwrap().process_expired_timers();
                    }
                };
                time::softirq::register_callback(callback);
            )*
        }
    }
}

define_system_clocks! {
    CLOCK_REALTIME          => RealTimeClock,
    CLOCK_TAI               => TaiClock,
    CLOCK_REALTIME_COARSE   => RealTimeCoarseClock,
    CLOCK_MONOTONIC         => MonotonicClock,
    CLOCK_MONOTONIC_COARSE  => MonotonicCoarseClock,
    CLOCK_MONOTONIC_RAW     => MonotonicRawClock,
    CLOCK_BOOTTIME          => BootTimeClock,
}

define_timer_managers![CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME, CLOCK_TAI,];

/// Initializes the system-wide clocks.
fn init_system_wide_clocks() {
    _init_system_wide_clocks();
}

/// Initializes the system-wide CPU-local [`TimerManager`]s.
fn init_system_wide_timer_managers() {
    _init_system_wide_timer_managers();
    #[cfg(target_arch = "riscv64")]
    {
        for cpu in ostd::cpu::all_cpus() {
            WAIT_TIMERS
                .get_on_cpu(cpu)
                .call_once(|| TimerManager::new_system_wide(MonotonicClock::get().clone()));
        }
        time::softirq::register_callback(|| {
            let guard = disable_preempt();
            WAIT_TIMERS
                .get_on_cpu(guard.current_cpu())
                .get()
                .unwrap()
                .process_expired_timers();
        });
    }
}

/// The system-wide [`TimerManager`] for the [`JiffiesClock`].
pub(crate) static JIFFIES_TIMER_MANAGER: Once<Arc<TimerManager>> = Once::new();

fn init_jiffies_clock_manager() {
    let jiffies_clock = JiffiesClock { _private: () };
    let jiffies_timer_manager = TimerManager::new(Arc::new(jiffies_clock));
    JIFFIES_TIMER_MANAGER.call_once(|| jiffies_timer_manager);

    let callback = || {
        JIFFIES_TIMER_MANAGER
            .get()
            .unwrap()
            .process_expired_timers();
    };
    time::softirq::register_callback(callback);
}

fn update_coarse_clock() {
    let real_time = RealTimeClock::get().read_time();
    if let Some(current) = RealTimeCoarseClock::current_ref().get() {
        *current.disable_irq().lock() = real_time;
    }
    let mono_time = MonotonicClock::get().read_time();
    if let Some(current) = MonotonicCoarseClock::current_ref().get() {
        *current.disable_irq().lock() = mono_time;
    }
    #[cfg(not(target_arch = "loongarch64"))]
    crate::vdso::on_coarse_clock_tick(real_time, mono_time);
}

fn init_coarse_clock() {
    let real_time = RealTimeClock::get().read_time();
    RealTimeCoarseClock::current_ref().call_once(|| SpinLock::new(real_time));
    let mono_time = MonotonicClock::get().read_time();
    MonotonicCoarseClock::current_ref().call_once(|| SpinLock::new(mono_time));
    // Coarse clocks are defined to advance on each timer tick; updating them in
    // hardirq avoids multi-tick stalls when timer softirqs are deferred.
    timer::register_callback_on_cpu(update_coarse_clock);
}

pub(super) fn init() {
    init_system_wide_clocks();
    init_system_wide_timer_managers();
    init_jiffies_clock_manager();
    init_coarse_clock();
}

/// Initializes `CLOCK_REALTIME_MANAGER` for process-related kernel tests.
//
// TODO: Enhance `ktest` to allow the registration of initialization functions.
#[cfg(ktest)]
pub(crate) fn init_for_ktest() {
    aster_time::init_for_ktest();
    for cpu in ostd::cpu::all_cpus() {
        CLOCK_REALTIME_MANAGER.get_on_cpu(cpu).call_once(|| {
            let clock = RealTimeClock { _private: () };
            TimerManager::new(Arc::new(clock))
        });
    }
    CLOCK_REALTIME_COARSE_INSTANCE.call_once(|| Arc::new(RealTimeCoarseClock { _private: () }));
    RealTimeCoarseClock::current_ref().call_once(|| SpinLock::new(Duration::from_secs(0)));
    JIFFIES_TIMER_MANAGER.call_once(|| {
        let clock = JiffiesClock { _private: () };
        TimerManager::new(Arc::new(clock))
    });
}

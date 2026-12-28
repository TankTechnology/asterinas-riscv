// SPDX-License-Identifier: MPL-2.0

//! Time offsets are mutable only until the first task enters the namespace.
//! Keep scheduling and timer queues in the host clock domain.

use core::time::Duration;

use spin::Once;

use super::{
    TimerManager,
    clocks::{BootTimeClock, MonotonicClock},
};
use crate::{
    fs::pseudofs::{NsCommonOps, NsType, StashedDentry},
    prelude::*,
    process::UserNamespace,
    syscall::ClockId,
};

const NS_PER_SEC: i128 = 1_000_000_000;
const MAX_TIME: i128 = (i64::MAX as i128 / NS_PER_SEC / 2) * NS_PER_SEC;

#[derive(Clone, Copy, Default)]
pub(crate) struct TimeOffsets {
    monotonic: i128,
    boottime: i128,
}

impl TimeOffsets {
    fn offset(self, clock: ClockId) -> i128 {
        // Linux does not apply time namespace offsets to CLOCK_MONOTONIC_RAW.
        // Reference: <https://elixir.bootlin.com/linux/v6.12/source/kernel/time/namespace.c#L19>.
        match clock {
            ClockId::CLOCK_MONOTONIC | ClockId::CLOCK_MONOTONIC_COARSE => self.monotonic,
            ClockId::CLOCK_BOOTTIME => self.boottime,
            _ => 0,
        }
    }

    pub(crate) fn parts(self, clock: ClockId) -> (i64, u32) {
        let ns = self.offset(clock);
        (
            ns.div_euclid(NS_PER_SEC) as i64,
            ns.rem_euclid(NS_PER_SEC) as u32,
        )
    }

    fn shift(value: Duration, delta: i128) -> Duration {
        if delta == 0 {
            return value;
        }
        let amount = Duration::from_nanos(delta.unsigned_abs() as u64);
        if delta < 0 {
            value.saturating_sub(amount)
        } else {
            value.saturating_add(amount)
        }
    }

    /// Convert an absolute userspace deadline once, before recording restart state.
    pub(crate) fn host_deadline(self, clock: ClockId, value: Duration) -> Duration {
        Self::shift(value, -self.offset(clock))
    }

    pub(crate) fn for_timer(self, manager: &TimerManager, value: Duration) -> Duration {
        let clock = manager.clock();
        let shifted = if core::ptr::addr_eq(Arc::as_ptr(clock), Arc::as_ptr(MonotonicClock::get()))
        {
            ClockId::CLOCK_MONOTONIC
        } else if core::ptr::addr_eq(Arc::as_ptr(clock), Arc::as_ptr(BootTimeClock::get())) {
            ClockId::CLOCK_BOOTTIME
        } else {
            return value;
        };
        self.host_deadline(shifted, value)
    }

    pub(crate) fn visible_time(self, clock: ClockId, value: Duration) -> Duration {
        Self::shift(value, self.offset(clock))
    }

    fn update(&mut self, clock: ClockId, sec: i64, nsec: u32, host_now: Duration) -> Result<()> {
        if nsec >= NS_PER_SEC as u32 {
            return Err(errno!(EINVAL, "invalid nanoseconds"));
        }
        let delta = i128::from(sec) * NS_PER_SEC + i128::from(nsec);
        if delta.unsigned_abs() > i64::MAX as u128
            || !(0..=MAX_TIME).contains(&(host_now.as_nanos() as i128 + delta))
        {
            return Err(errno!(ERANGE, "time namespace offset out of range"));
        }
        match clock {
            ClockId::CLOCK_MONOTONIC => self.monotonic = delta,
            ClockId::CLOCK_BOOTTIME => self.boottime = delta,
            _ => return Err(errno!(EINVAL)),
        }
        Ok(())
    }
}

pub(crate) struct TimeNamespace {
    pending: SpinLock<TimeOffsets>,
    frozen: Once<TimeOffsets>,
    owner: Arc<UserNamespace>,
    stashed_dentry: StashedDentry,
    #[cfg(not(target_arch = "loongarch64"))]
    pub(crate) vvar: Once<crate::vm::page_cache::VmoHandle>,
}

impl TimeNamespace {
    pub(crate) fn initial() -> &'static Arc<Self> {
        static INIT: Once<Arc<TimeNamespace>> = Once::new();
        INIT.call_once(|| {
            let ns = Self::new(
                UserNamespace::get_init_singleton().clone(),
                TimeOffsets::default(),
            );
            ns.freeze();
            ns
        })
    }

    pub(crate) fn new(owner: Arc<UserNamespace>, offsets: TimeOffsets) -> Arc<Self> {
        Arc::new(Self {
            pending: SpinLock::new(offsets),
            frozen: Once::new(),
            owner,
            stashed_dentry: StashedDentry::new(),
            #[cfg(not(target_arch = "loongarch64"))]
            vvar: Once::new(),
        })
    }

    /// A private VMAR is required. Both fork and exec prepare it before
    /// publishing the new task, while setns rejects shared address spaces.
    pub(crate) fn install(
        self: &Arc<Self>,
        _old: &Arc<Self>,
        _vmar: &crate::vm::vmar::Vmar,
    ) -> Result<()> {
        self.freeze();
        #[cfg(not(target_arch = "loongarch64"))]
        crate::vdso::install_time_namespace(_vmar, _old, self)?;
        Ok(())
    }

    fn freeze(&self) {
        if self.frozen.get().is_some() {
            return;
        }
        let pending = self.pending.lock();
        self.frozen.call_once(|| *pending);
    }

    pub(crate) fn offsets(&self) -> TimeOffsets {
        self.frozen
            .get()
            .copied()
            .unwrap_or_else(|| *self.pending.lock())
    }

    /// Validate both records before publishing either offset. Serialize the
    /// final check and update with the first entrant.
    pub(crate) fn configure(&self, entries: &[(ClockId, i64, u32)]) -> Result<()> {
        let now = MonotonicClock::get().read_time();
        let mut pending = self.pending.lock();
        if self.frozen.get().is_some() {
            return Err(errno!(EACCES, "time namespace already in use"));
        }
        let mut next = *pending;
        for &(clock, sec, nsec) in entries {
            next.update(clock, sec, nsec, now)?;
        }
        *pending = next;
        Ok(())
    }
}

impl NsCommonOps for TimeNamespace {
    const TYPE: NsType = NsType::Time;

    fn owner_user_ns(&self) -> Option<&Arc<UserNamespace>> {
        Some(&self.owner)
    }

    fn parent(&self) -> Result<&Arc<Self>> {
        Err(errno!(EINVAL, "a time namespace does not have a parent"))
    }

    fn stashed_dentry(&self) -> &StashedDentry {
        &self.stashed_dentry
    }
}

#[cfg(ktest)]
mod tests {
    use core::time::Duration;

    use ostd::prelude::ktest;

    use super::{ClockId::*, TimeOffsets};

    #[ktest]
    fn negative_offsets_and_deadlines_round_trip() {
        let mut offsets = TimeOffsets::default();
        let now = Duration::from_secs(10);
        offsets
            .update(CLOCK_MONOTONIC, -2, 500_000_000, now)
            .unwrap();
        assert_eq!(offsets.parts(CLOCK_MONOTONIC), (-2, 500_000_000));
        for clock in [CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE] {
            let visible = offsets.visible_time(clock, now);
            assert_eq!(visible, Duration::from_millis(8500));
            assert_eq!(offsets.host_deadline(clock, visible), now);
        }
        assert_eq!(offsets.visible_time(CLOCK_MONOTONIC_RAW, now), now);
        assert_eq!(offsets.host_deadline(CLOCK_MONOTONIC_RAW, now), now);
        assert_eq!(offsets.visible_time(CLOCK_REALTIME, now), now);
        assert_eq!(offsets.visible_time(CLOCK_BOOTTIME, now), now);
    }

    #[ktest]
    fn invalid_offsets_leave_clock_intact() {
        let mut offsets = TimeOffsets::default();
        let now = Duration::from_secs(10);
        for (s, n) in [(-11, 0), (0, 1_000_000_000), (i64::MAX, 0), (i64::MIN, 0)] {
            assert!(offsets.update(CLOCK_BOOTTIME, s, n, now).is_err());
        }
        assert_eq!(offsets.visible_time(CLOCK_BOOTTIME, now), now);
        offsets.update(CLOCK_BOOTTIME, 30, 0, now).unwrap();
        assert_eq!(offsets.host_deadline(CLOCK_BOOTTIME, now), Duration::ZERO);
    }
}

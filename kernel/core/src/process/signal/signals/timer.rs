// SPDX-License-Identifier: MPL-2.0

use alloc::sync::Arc;
use core::fmt::Debug;

use ostd::{mm::Vaddr, sync::SpinLock};
use spin::Once;

use crate::process::signal::{
    c_types::siginfo_t, constants::SI_TIMER, sig_num::SigNum, signals::Signal,
};

#[derive(Default)]
struct TimerSignalInner {
    pending: bool,
    overrun: i32,
    last_overrun: i32,
}

/// Delivery state shared by a POSIX timer and its pending signal.
pub(crate) struct TimerSignalState {
    inner: SpinLock<TimerSignalInner>,
}

impl TimerSignalState {
    pub(crate) fn new() -> Self {
        Self {
            inner: SpinLock::new(TimerSignalInner::default()),
        }
    }

    /// Records one callback and any additional expirations it represents.
    /// Returns true when a new signal must be queued.
    pub(crate) fn record_expirations(&self, callback_overrun: u64) -> bool {
        let callback_overrun = i32::try_from(callback_overrun).unwrap_or(i32::MAX);
        let mut inner = self.inner.disable_irq().lock();
        if inner.pending {
            inner.overrun = inner
                .overrun
                .saturating_add(callback_overrun.saturating_add(1));
            false
        } else {
            inner.pending = true;
            inner.overrun = callback_overrun;
            true
        }
    }

    fn discard(&self) {
        self.inner.disable_irq().lock().pending = false;
    }

    fn complete_delivery(&self) -> i32 {
        let mut inner = self.inner.disable_irq().lock();
        let overrun = inner.overrun;
        inner.pending = false;
        inner.overrun = 0;
        inner.last_overrun = overrun;
        overrun
    }

    pub(crate) fn last_overrun(&self) -> i32 {
        self.inner.disable_irq().lock().last_overrun
    }
}

pub(crate) struct TimerSignal {
    num: SigNum,
    timerid: i32,
    ptr: Vaddr,
    state: Arc<TimerSignalState>,
    delivered: Once<i32>,
}

impl TimerSignal {
    pub(crate) fn new(num: SigNum, timerid: i32, ptr: Vaddr, state: Arc<TimerSignalState>) -> Self {
        Self {
            num,
            timerid,
            ptr,
            state,
            delivered: Once::new(),
        }
    }
}

impl Debug for TimerSignal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TimerSignal")
            .field("num", &self.num)
            .field("timerid", &self.timerid)
            .finish_non_exhaustive()
    }
}

impl Drop for TimerSignal {
    fn drop(&mut self) {
        // Ignored signals and standard signals coalesced with another source
        // never reach to_info(). Allow the next expiration to notify again.
        if self.delivered.get().is_none() {
            self.state.discard();
        }
    }
}

impl Signal for TimerSignal {
    fn num(&self) -> SigNum {
        self.num
    }

    fn to_info(&self) -> siginfo_t {
        let mut info = siginfo_t::new(self.num, SI_TIMER);
        let overrun = self.delivered.call_once(|| self.state.complete_delivery());
        info.set_timer(self.timerid, *overrun);
        info.set_ptr(self.ptr);
        info
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::TimerSignalState;

    #[ktest]
    fn posix_timer_coalesced_expirations_accumulate_overrun() {
        let state = TimerSignalState::new();
        assert!(state.record_expirations(2));
        assert!(!state.record_expirations(3));
        assert_eq!(state.complete_delivery(), 6);
        assert_eq!(state.last_overrun(), 6);
        assert!(state.record_expirations(0));
    }

    #[ktest]
    fn discarded_notifications_release_the_pending_slot() {
        use alloc::sync::Arc;

        use super::{Signal, TimerSignal};
        use crate::process::signal::constants::SIGALRM;

        let state = Arc::new(TimerSignalState::new());
        assert!(state.record_expirations(4));
        drop(TimerSignal::new(SIGALRM, 7, 123, state.clone()));
        assert_eq!(state.last_overrun(), 0);
        assert!(state.record_expirations(2));
        let signal = TimerSignal::new(SIGALRM, 7, 123, state.clone());
        assert_eq!(signal.to_info().timer_fields(), (7, 2, 123));
        assert!(state.record_expirations(1));
        assert_eq!(signal.to_info().timer_fields(), (7, 2, 123));
        drop(signal);
        assert!(!state.record_expirations(0));
        assert_eq!(state.complete_delivery(), 2);
    }

    #[ktest]
    fn posix_timer_overrun_saturates_at_int_max() {
        let state = TimerSignalState::new();
        assert!(state.record_expirations(u64::MAX));
        assert!(!state.record_expirations(u64::MAX));
        assert_eq!(state.complete_delivery(), i32::MAX);
    }
}

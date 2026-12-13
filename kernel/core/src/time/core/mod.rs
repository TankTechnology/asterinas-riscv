// SPDX-License-Identifier: MPL-2.0

use core::time::Duration;

pub(crate) mod timer;

/// A trait that can abstract clocks which have the ability to read time,
/// and has a fixed resolution.
pub(crate) trait Clock: Send + Sync {
    /// Reads the current time of this clock.
    fn read_time(&self) -> Duration;

    /// Whether relative deadlines need a separate monotonic time base.
    fn uses_monotonic_for_relative_timeouts(&self) -> bool {
        false
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic platform RTC trait, civil-date/Unix-epoch conversion, and
//! global registry for `/dev/rtc*` and `/sys/class/rtc/rtc*`.

use alloc::{sync::Arc, vec::Vec};
use core::fmt;

use ostd::sync::Mutex;

/// Error returned by a [`PlatformRtc`] read or write operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RtcError {
    /// Underlying I2C/MMIO access failed.
    IoError,
    /// Hardware indicates invalid or uninitialized time (e.g., low-voltage flag).
    InvalidTime,
    /// Caller supplied an out-of-range calendar date/time.
    InvalidArgument,
    /// The RTC does not support setting the clock.
    Unsupported,
}

/// Broken-down UTC calendar date and time (compatible with Linux `struct rtc_time`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtcDateTime {
    /// Full calendar year (e.g., `2027`).
    pub year: u16,
    /// Month in `1..=12`.
    pub month: u8,
    /// Day of month in `1..=31`.
    pub day: u8,
    /// Hour in `0..=23`.
    pub hour: u8,
    /// Minute in `0..=59`.
    pub minute: u8,
    /// Second in `0..=59`.
    pub second: u8,
    /// Day of week (`0` = Sunday .. `6` = Saturday).
    pub weekday: u8,
}

impl RtcDateTime {
    /// Validates calendar bounds (including leap-year February).
    pub const fn is_valid(&self) -> bool {
        if self.year < 1970 || self.year > 2099 {
            return false;
        }
        if self.month < 1 || self.month > 12 {
            return false;
        }
        let max_day = days_in_month(self.year, self.month);
        if self.day < 1 || self.day > max_day {
            return false;
        }
        self.hour < 24 && self.minute < 60 && self.second < 60
    }

    /// Converts a valid UTC [`RtcDateTime`] into Unix epoch seconds using
    /// Howard Hinnant's branchless Gregorian civil-from-days algorithm.
    pub fn to_unix_secs(&self) -> Result<u64, RtcError> {
        if !self.is_valid() {
            return Err(RtcError::InvalidArgument);
        }
        let y = i64::from(self.year) - i64::from(self.month <= 2);
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400); // [0, 399]
        let m = i64::from(self.month);
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        if days < 0 {
            return Err(RtcError::InvalidArgument);
        }
        let secs = (days as u64) * 86_400
            + u64::from(self.hour) * 3_600
            + u64::from(self.minute) * 60
            + u64::from(self.second);
        Ok(secs)
    }

    /// Converts Unix epoch seconds into a UTC [`RtcDateTime`].
    pub const fn from_unix_secs(epoch_secs: u64) -> Self {
        let days = (epoch_secs / 86_400) as i64;
        let rem = (epoch_secs % 86_400) as u32;
        let hour = (rem / 3_600) as u8;
        let minute = ((rem % 3_600) / 60) as u8;
        let second = (rem % 60) as u8;
        // 1970-01-01 was Thursday (weekday = 4).
        let weekday = ((days + 4).rem_euclid(7)) as u8;

        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
        let month = (mp + if mp < 10 { 3 } else { -9 }) as u8;
        let year = (y + if month <= 2 { 1 } else { 0 }) as u16;

        Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            weekday,
        }
    }

    /// Day of year (`0..=365`) for Linux `struct rtc_time::tm_yday`.
    pub const fn year_day(&self) -> u16 {
        let mut d: u16 = 0;
        let mut m: u8 = 1;
        while m < self.month {
            d += days_in_month(self.year, m) as u16;
            m += 1;
        }
        d + (self.day as u16).saturating_sub(1)
    }
}

/// Returns `true` if `year` is a Gregorian leap year.
pub const fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

/// Returns the number of days in `(year, month)` (`month` in `1..=12`).
pub const fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Decodes a packed BCD byte (`0x00..=0x99`) into binary (`0..=99`).
pub const fn bcd_to_bin(bcd: u8) -> u8 {
    (bcd & 0x0f) + ((bcd >> 4) * 10)
}

/// Encodes a binary value (`0..=99`) into packed BCD.
pub const fn bin_to_bcd(bin: u8) -> u8 {
    ((bin / 10) << 4) | (bin % 10)
}

/// Hardware-agnostic platform RTC interface registered by Layer 2 drivers.
pub trait PlatformRtc: Send + Sync + fmt::Debug + 'static {
    /// Human-readable hardware RTC name (e.g., `"rtc-pcf8563"`, `"eswin-rtc"`).
    fn name(&self) -> &str;

    /// Reads the current UTC time from hardware.
    fn read_time(&self) -> Result<RtcDateTime, RtcError>;

    /// Programs a new UTC time into hardware.
    fn set_time(&self, dt: &RtcDateTime) -> Result<(), RtcError>;
}

static PLATFORM_RTCS: Mutex<Vec<Arc<dyn PlatformRtc>>> = Mutex::new(Vec::new());

/// Registers a platform RTC device and returns its assigned index (`rtc{id}`).
pub fn register_platform_rtc(rtc: Arc<dyn PlatformRtc>) -> usize {
    let mut list = PLATFORM_RTCS.lock();
    let id = list.len();
    list.push(rtc);
    id
}

/// Returns a snapshot of all registered platform RTC devices.
pub fn platform_rtcs() -> Vec<Arc<dyn PlatformRtc>> {
    PLATFORM_RTCS.lock().clone()
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::{RtcDateTime, bcd_to_bin, bin_to_bcd};

    #[ktest]
    fn rtc_calendar_epoch_and_bcd_roundtrip() {
        let cases = [
            (0u64, 1970, 1, 1, 0, 0, 0, 4),
            (951_782_400, 2000, 2, 29, 0, 0, 0, 2), // leap year 2000
            (1_709_164_800, 2024, 2, 29, 0, 0, 0, 4), // leap year 2024
            (1_798_864_139, 2027, 1, 2, 4, 28, 59, 6),
        ];
        for (epoch, y, mo, d, h, mi, s, wd) in cases {
            let dt = RtcDateTime::from_unix_secs(epoch);
            assert_eq!(dt.year, y);
            assert_eq!(dt.month, mo);
            assert_eq!(dt.day, d);
            assert_eq!(dt.hour, h);
            assert_eq!(dt.minute, mi);
            assert_eq!(dt.second, s);
            assert_eq!(dt.weekday, wd);
            assert_eq!(dt.to_unix_secs(), Ok(epoch));
        }

        // Non-leap 2025-02-29 must be rejected.
        let invalid = RtcDateTime {
            year: 2025,
            month: 2,
            day: 29,
            hour: 0,
            minute: 0,
            second: 0,
            weekday: 0,
        };
        assert!(!invalid.is_valid());
        assert!(invalid.to_unix_secs().is_err());

        for v in 0..=99u8 {
            assert_eq!(bcd_to_bin(bin_to_bcd(v)), v);
        }
    }
}

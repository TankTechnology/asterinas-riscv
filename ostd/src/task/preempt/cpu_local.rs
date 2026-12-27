// SPDX-License-Identifier: MPL-2.0

//! This module maintains preemption-related information for the current task
//! on a CPU with a single 32-bit, CPU-local integer value.
//!
//! * Bits from 0 to 30 represents an unsigned counter called `guard_count`,
//!   which is the number of `DisabledPreemptGuard` instances held by the
//!   current CPU;
//! * Bit 31 is set to `!need_preempt`, where `need_preempt` is a boolean value
//!   that will be set by the scheduler when it decides that the current task
//!   _needs_ to be preempted.
//!
//! Thus, the current task on a CPU _should_ be preempted if and only if this
//! integer is equal to zero.
//!
//! The initial value of this integer is equal to `1 << 31`.
//!
//! This module provides a set of functions to access and manipulate
//! `guard_count` and `need_preempt`.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::cpu_local_cell;

/// Returns whether the current task _should_ be preempted or not.
///
/// `should_preempt() == need_preempt() && get_guard_count() == 0`.
#[inline]
pub(in crate::task) fn should_preempt() -> bool {
    PREEMPT_INFO.atomic_load(Ordering::Relaxed) == 0
}

#[inline]
pub(in crate::task) fn need_preempt() -> bool {
    PREEMPT_INFO.atomic_load(Ordering::Relaxed) & NEED_PREEMPT_MASK == 0
}

#[inline]
pub(in crate::task) fn set_need_preempt() {
    PREEMPT_INFO.atomic_fetch_and(!NEED_PREEMPT_MASK, Ordering::Relaxed);
}

#[inline]
pub(in crate::task) fn clear_need_preempt() {
    PREEMPT_INFO.atomic_fetch_or(NEED_PREEMPT_MASK, Ordering::Relaxed);
}

#[inline]
pub(in crate::task) fn get_guard_count() -> u32 {
    PREEMPT_INFO.atomic_load(Ordering::Relaxed) & GUARD_COUNT_MASK
}

#[inline]
pub(in crate::task) fn inc_guard_count() {
    PREEMPT_INFO.atomic_fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(in crate::task) fn dec_guard_count() {
    debug_assert!(get_guard_count() > 0);
    PREEMPT_INFO.atomic_fetch_sub(1, Ordering::Relaxed);
}

cpu_local_cell! {
    static PREEMPT_INFO: AtomicU32 = AtomicU32::new(NEED_PREEMPT_MASK);
}

const NEED_PREEMPT_MASK: u32 = 1 << 31;
const GUARD_COUNT_MASK: u32 = (1 << 31) - 1;

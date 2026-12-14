// SPDX-License-Identifier: MPL-2.0

//! Opt-in VM site counters. A dispatch can be empty or target multiple
//! processors. These are not counts of IPIs or hardware TLB invalidations.

use alloc::string::String;
use core::sync::atomic::{AtomicU64, Ordering};

use spin::Once;

static ENABLED: Once<String> = Once::new();
aster_cmdline::define_kv_param!("asterinas.tlb_stats", ENABLED);

pub(crate) fn enabled() -> bool {
    ENABLED.get().is_some_and(|value| value == "1")
}

/// VM operations that issue a flush or install a page after a fault.
#[derive(Clone, Copy)]
pub(crate) enum Site {
    CowShared,
    Fresh,
    Unmap,
    Protect,
    Freeze,
    Remap,
    Fork,
    CowCopy,
}

const NUM_SITES: usize = Site::CowCopy as usize + 1;
static COUNTS: [AtomicU64; NUM_SITES] = [const { AtomicU64::new(0) }; NUM_SITES];

impl Site {
    #[inline]
    pub(super) fn record(self) {
        if enabled() {
            COUNTS[self as usize].fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn count(self) -> u64 {
        COUNTS[self as usize].load(Ordering::Relaxed)
    }
}

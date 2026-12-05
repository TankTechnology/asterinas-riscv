// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicU16, Ordering};

use spin::Once;

use crate::prelude::*;

/// A thread may have no I/O context, even after cloning with CLONE_IO.
/// Once installed, a context can be shared with other threads or processes.
#[derive(Default)]
pub(crate) struct IoContext {
    priority: Once<Arc<AtomicU16>>,
}

impl IoContext {
    pub(crate) fn priority(&self) -> u16 {
        self.priority
            .get()
            .map_or(0, |value| value.load(Ordering::Relaxed))
    }

    pub(crate) fn set_priority(&self, priority: u16) {
        self.priority
            .call_once(|| Arc::new(AtomicU16::new(priority)))
            .store(priority, Ordering::Relaxed);
    }

    pub(crate) fn fork(&self, share: bool) -> Self {
        let Some(parent) = self.priority.get() else {
            return Self::default();
        };
        let child = if share {
            parent.clone()
        } else {
            let priority = parent.load(Ordering::Relaxed);
            // Ordinary fork copies an explicit scheduling class only.
            if priority >> 13 == 0 {
                return Self::default();
            }
            Arc::new(AtomicU16::new(priority))
        };
        Self {
            priority: Once::initialized(child),
        }
    }

    pub(crate) fn shares_with(&self, other: &Self) -> bool {
        if core::ptr::eq(self, other) {
            return true;
        }
        match (self.priority.get(), other.priority.get()) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

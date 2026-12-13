// SPDX-License-Identifier: MPL-2.0

//! `security` events: LSM and ptrace decisions.
//!
//! These are audit records, not enforcement: the hooks already made their
//! decision, and the event only says that a check failed (or that an attach
//! succeeded). They exist so a denied capability or a denied cross-process
//! access is visible in the same buffer as the syscall that triggered it,
//! instead of only in a userspace log.

use crate::trace::event::TraceEvent;

/// The subsystem name as it appears under `events/`.
pub const NAME: &str = "security";

/// Emitted when a capability check fails.
pub static CAPABILITY_DENIED: TraceEvent = TraceEvent::new(
    14,
    NAME,
    "capability_denied",
    "field:cap long; field:pid int; field:tid int",
);

/// Emitted when an alien access check fails (Yama or the ptrace permission).
pub static ALIEN_ACCESS_DENIED: TraceEvent = TraceEvent::new(
    15,
    NAME,
    "alien_access_denied",
    "field:accessor_pid int; field:target_pid int; field:kind int",
);

/// Emitted when one thread successfully attaches to another.
pub static PTRACE_ATTACH: TraceEvent = TraceEvent::new(
    16,
    NAME,
    "ptrace_attach",
    "field:pid int; field:tid int; field:target_pid int; field:target_tid int",
);

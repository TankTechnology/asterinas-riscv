// SPDX-License-Identifier: MPL-2.0

//! Explicit function entry points for the syscall, exception and network paths.

use crate::trace::event::TraceEvent;

pub const NAME: &str = "ftrace";
pub static FUNCTION: TraceEvent = TraceEvent::new(12, NAME, "function", "field:func char[]");

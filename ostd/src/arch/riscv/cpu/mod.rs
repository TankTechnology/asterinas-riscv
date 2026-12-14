// SPDX-License-Identifier: MPL-2.0

//! CPU context & state control and CPU local memory.

pub mod context;
pub mod extension;
pub mod local;

/// Returns the firmware hart ID of the pinned CPU, which may differ from its
/// logical CPU index when the boot hart is nonzero or hart IDs are sparse.
pub fn current_hart_id(_guard: &dyn crate::cpu::PinCurrentCpu) -> u32 {
    super::boot::smp::get_current_hart_id()
}

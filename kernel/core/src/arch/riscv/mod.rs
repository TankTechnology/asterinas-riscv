// SPDX-License-Identifier: MPL-2.0

pub(crate) mod cpu;
pub mod eic7700_clk;
pub(crate) mod first_process_diag;
mod power;
pub(crate) mod ptrace;
pub(crate) mod signal;

pub(crate) const SUPPORTS_MEMBARRIER_SYNC_CORE: bool = true;

pub(crate) fn flush_icache_for_membarrier(
    vm_space: &ostd::mm::VmSpace,
) -> crate::prelude::Result<()> {
    vm_space.flush_icache(false)?;
    Ok(())
}

pub(crate) fn init() {
    eic7700_clk::init_if_supported();
}

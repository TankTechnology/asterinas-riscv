// SPDX-License-Identifier: MPL-2.0

pub(crate) mod cpu;
mod power;
pub(crate) mod ptrace;
pub(crate) mod signal;

pub(crate) const SUPPORTS_MEMBARRIER_SYNC_CORE: bool = false;

pub(crate) fn flush_icache_for_membarrier(
    _vm_space: &ostd::mm::VmSpace,
) -> crate::prelude::Result<()> {
    Ok(())
}

pub(crate) fn init() {
    power::init();
    ptrace::init();
}

// SPDX-License-Identifier: MPL-2.0

pub(crate) mod cpu;
mod eic7700_clk;
mod power;
pub(crate) mod ptrace;
pub(crate) mod signal;

pub(crate) fn init() {
    eic7700_clk::init_if_supported();
}

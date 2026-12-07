// SPDX-License-Identifier: MPL-2.0

pub mod cpu;
mod eic7700_clk;
pub mod ptrace;
pub mod signal;

pub fn init() {
    eic7700_clk::init_if_supported();
}

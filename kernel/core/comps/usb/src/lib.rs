// SPDX-License-Identifier: MPL-2.0

//! Universal Serial Bus (USB) host support.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

use aster_logger as _;
use component::{ComponentInitError, init_component};

macro_rules! __log_prefix {
    () => {
        "usb: "
    };
}

#[cfg_attr(target_arch = "riscv64", path = "arch/riscv/mod.rs")]
#[cfg_attr(not(target_arch = "riscv64"), path = "arch/other.rs")]
mod arch;
#[cfg(target_arch = "riscv64")]
mod keyboard;
pub mod mass_storage;
#[cfg(target_arch = "riscv64")]
mod mouse;
#[cfg(target_arch = "riscv64")]
mod pci_xhci;

#[init_component]
fn init() -> Result<(), ComponentInitError> {
    arch::init();
    Ok(())
}

/// Probes PCI xHCI host controllers and registers discovered USB Mass Storage devices.
pub fn init_pci_xhci() {
    #[cfg(target_arch = "riscv64")]
    pci_xhci::init();
}

/// Runs the architecture-specific USB host polling worker.
pub fn run_polling() {
    arch::run_polling();
}

/// Runs a second firmware-selected USB host worker when the architecture provides one.
pub fn run_polling_secondary() {
    arch::run_polling_secondary();
}

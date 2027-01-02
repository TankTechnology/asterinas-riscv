// SPDX-License-Identifier: MPL-2.0

//! The assembler crate for the Asterinas kernel.

#![no_std]
#![no_main]
#![deny(unsafe_code)]

// High-level components as external crates.
//
// Keep this list in sync with the high-level component dependencies in `Cargo.toml`.
// Each high-level component crate must have an explicit `extern crate` declaration
// to ensure that its component registration and initialization code are linked into
// the kernel, because the assembler does not otherwise reference symbols from that crate.
#[cfg(all(target_arch = "riscv64", feature = "display_eic7700"))]
extern crate aster_display_eic7700 as _;
#[cfg(not(target_arch = "riscv64"))]
extern crate aster_drm as _;
#[cfg(all(target_arch = "riscv64", feature = "dsp_eic7700"))]
extern crate aster_dsp_eic7700 as _;
#[cfg(all(target_arch = "riscv64", feature = "eic7700_dwmac"))]
extern crate aster_dwmac as _;
#[cfg(all(target_arch = "riscv64", feature = "gpu_powervr"))]
extern crate aster_gpu_powervr as _;
#[cfg(target_arch = "x86_64")]
extern crate aster_i8042 as _;
#[cfg(all(target_arch = "riscv64", feature = "eic7700_mmc"))]
extern crate aster_mmc as _;
#[cfg(all(target_arch = "riscv64", feature = "npu_eic7700"))]
extern crate aster_npu_eic7700 as _;
#[cfg(not(target_arch = "riscv64"))]
extern crate aster_simpledrm as _;
#[cfg(all(target_arch = "riscv64", feature = "soc_eic7700"))]
extern crate aster_soc_eic7700 as _;
extern crate aster_uart as _;
#[cfg(all(target_arch = "riscv64", feature = "vpu_hantro"))]
extern crate aster_vpu_hantro as _;

#[ostd::main]
fn main() {
    aster_core::boot();
}

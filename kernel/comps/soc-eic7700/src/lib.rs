// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700 / EIC7700X SoC platform support component (Milk-V Megrez).
//!
//! Lives outside `aster-core` in Asterinas Layer 2 (`kernel/comps/`) and is
//! linked only when selected by the assembler crate (`kernel/Cargo.toml`).
//! Registers SoC-specific DMA cache/uncached-alias hooks, boot-reserved MMZ
//! contiguous pools, and `/dev/dma_heap/mmz_*` + `/dev/mmz_vb` devices into
//! the hardware-agnostic `aster-dmabuf` subsystem.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

#[macro_use]
extern crate ostd_pod;

macro_rules! __log_prefix {
    () => {
        "soc-eic7700: "
    };
}

mod dma;

use component::{ComponentInitError, init_component};

/// Returns `true` when running on an EIC7700 / Win2030 SoC according to the
/// boot device tree. On QEMU or non-EIC7700 boards this returns `false` so no
/// SoC memory pools or device nodes are created.
pub fn is_eic7700_soc() -> bool {
    #[cfg(target_arch = "riscv64")]
    {
        let Some(fdt) = ostd::arch::boot::DEVICE_TREE.get() else {
            return false;
        };
        const EIC7700_COMPATIBLES: &[&str] = &[
            "eswin,eic7700-clock",
            "eswin,npu",
            "eswin,video-decoder0",
            "eswin-dsp",
        ];
        fdt.find_compatible(EIC7700_COMPATIBLES).is_some()
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        false
    }
}

#[init_component(kthread)]
fn init_kthread() -> Result<(), ComponentInitError> {
    if !is_eic7700_soc() {
        return Ok(());
    }
    dma::init_platform_dma_and_pools();
    Ok(())
}

#[init_component(process)]
fn init_process() -> Result<(), ComponentInitError> {
    if !is_eic7700_soc() {
        return Ok(());
    }
    dma::register_eic7700_heap_devices();
    Ok(())
}

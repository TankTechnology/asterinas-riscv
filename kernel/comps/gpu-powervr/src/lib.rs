// SPDX-License-Identifier: MPL-2.0

//! Imagination PowerVR AXM-8-256 GPU (`/dev/dri/renderD129`) Layer 2 component
//! crate for ESWIN EIC7700X (Milk-V Megrez).
//!
//! Registers an [`aster_core::device::dri::GpuRenderProvider`] during
//! `#[init_component(kthread)]` before `aster-core`'s DRM subsystem initializes
//! `/dev/dri/renderD129`.

#![no_std]
#![deny(unsafe_code)]
#![cfg_attr(target_arch = "riscv64", feature(format_args_nl))]

#[cfg(target_arch = "riscv64")]
extern crate alloc;

#[cfg(target_arch = "riscv64")]
#[macro_use]
extern crate ostd_pod;

#[cfg(target_arch = "riscv64")]
macro_rules! __log_prefix {
    () => {
        "gpu-powervr: "
    };
}

#[cfg(target_arch = "riscv64")]
mod bridge;
#[cfg(target_arch = "riscv64")]
mod probe;
#[cfg(target_arch = "riscv64")]
mod render;

#[cfg(target_arch = "riscv64")]
mod provider {
    use alloc::{boxed::Box, sync::Arc};

    use aster_core::{
        device::dri::{GpuRenderProvider, register_gpu_render_provider},
        fs::file::PerOpenFileOps,
    };

    struct PowerVrGpuProvider;

    impl GpuRenderProvider for PowerVrGpuProvider {
        fn probe_on_request(&self) {
            crate::probe::probe_on_request();
        }

        fn is_enabled(&self) -> bool {
            ostd::boot::boot_info()
                .kernel_cmdline
                .split_whitespace()
                .any(|word| word == "asterinas.powervr=1")
        }

        fn bus_device_name(&self) -> &'static str {
            "powervr-gpu"
        }

        fn register_log_line(&self) -> &'static str {
            "ASTERINAS_POWERVR_RENDER status=registered node=/dev/dri/renderD129 sysfs=/sys/class/drm/renderD129 bvnc=30.3.408.101"
        }

        fn open_render_file(&self) -> Box<dyn PerOpenFileOps> {
            crate::render::open_render_file()
        }

        fn drain_pending_work(&self) {
            crate::bridge::drain_all_pending_ccbs();
        }
    }

    pub(super) fn register() {
        register_gpu_render_provider(Arc::new(PowerVrGpuProvider));
    }
}

use component::{ComponentInitError, init_component};

#[init_component(kthread)]
fn init_kthread() -> Result<(), ComponentInitError> {
    #[cfg(target_arch = "riscv64")]
    provider::register();
    Ok(())
}

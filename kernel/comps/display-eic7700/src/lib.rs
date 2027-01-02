// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700 / EIC7700X native display controller (VeriSilicon DC8000 +
//! Synopsys DW-HDMI) Layer 2 component crate.
//!
//! Registers an [`aster_core::device::dri::NativeDisplayProvider`] during
//! `#[init_component(kthread)]` before `aster-core`'s generic DRM KMS device
//! initializes `/dev/dri/card0`.

#![no_std]
#![deny(unsafe_code)]

#[cfg(target_arch = "riscv64")]
extern crate alloc;

#[cfg(target_arch = "riscv64")]
macro_rules! __log_prefix {
    () => {
        "display-eic7700: "
    };
}

#[cfg(target_arch = "riscv64")]
mod contract;
#[cfg(target_arch = "riscv64")]
mod dc8000;
#[cfg(target_arch = "riscv64")]
mod hdmi;

#[cfg(target_arch = "riscv64")]
mod provider {
    use alloc::{string::String, sync::Arc};

    use aster_core::{
        device::dri::{
            NativeDisplayProvider, NativePoolInfo,
            backend::{CursorBackend, ScanoutBackend},
            register_native_display_provider,
        },
        prelude::*,
    };
    use aster_framebuffer::framebuffer::FrameBuffer;

    struct Eic7700DisplayProvider;

    impl NativeDisplayProvider for Eic7700DisplayProvider {
        fn native_scanout_requested(&self) -> bool {
            crate::dc8000::native_scanout_requested()
        }

        fn native_backend(
            &self,
            framebuffer: &Arc<FrameBuffer>,
            pool: NativePoolInfo<'_>,
        ) -> Result<(Arc<dyn ScanoutBackend>, Option<Arc<dyn CursorBackend>>)> {
            let native = crate::dc8000::native_backend(framebuffer, pool)?;
            Ok((
                Arc::clone(&native) as Arc<dyn ScanoutBackend>,
                Some(native as Arc<dyn CursorBackend>),
            ))
        }

        fn native_snapshot_line(&self) -> Option<String> {
            crate::dc8000::native_snapshot_line()
        }

        fn log_handoff_probe(&self, pool: NativePoolInfo<'_>) {
            crate::dc8000::log_handoff_probe(pool);
        }

        fn driver_name_override(&self, has_gpu_render: bool) -> Option<&'static str> {
            if has_gpu_render {
                // RockOS `libpvr_dri_support.so` (`dbm_es_drm.c`) pairs
                // `/dev/dri/card0` with `/dev/dri/renderD129` (`pvr`) when
                // the display DRM driver reports `"es_drm"`.
                Some("es_drm")
            } else {
                None
            }
        }
    }

    pub(super) fn register() {
        register_native_display_provider(Arc::new(Eic7700DisplayProvider));
    }
}

use component::{ComponentInitError, init_component};

#[init_component(kthread)]
fn init_kthread() -> Result<(), ComponentInitError> {
    #[cfg(target_arch = "riscv64")]
    provider::register();
    Ok(())
}

// SPDX-License-Identifier: MPL-2.0

//! Mmap-able NPU SPRAM file descriptor exporter for `ES_NPU_IOCTL_GET_SRAM_FD`.

use aster_core::{device::dmabuf::export_iomem_fd, prelude::*};

pub(crate) const NPU_SPRAM_USABLE_SIZE: u32 = 0x0040_0000; // 4 MiB (`spram-size = <0x400000>`)

pub(crate) fn export_npu_sram_fd(size: usize) -> Result<i32> {
    let spram = super::hw_io()
        .and_then(|io| io.spram_io.as_ref())
        .ok_or_else(|| errno!(ENODEV, "sram iomem unavailable"))?;
    export_iomem_fd("eswin-npu-sram", spram.clone(), size, true)
}

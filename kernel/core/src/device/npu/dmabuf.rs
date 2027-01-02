// SPDX-License-Identifier: MPL-2.0

//! Mmap-able NPU SPRAM file returned by `ES_NPU_IOCTL_GET_SRAM_FD`.
//!
//! General DMA-BUF & DMA-Heap support lives in the hardware-agnostic
//! `aster-dmabuf` crate (`kernel/core/comps/dmabuf/`) and `device::dmabuf`;
//! EIC7700X's boot-reserved MMZ pool and `/dev/mmz_vb` live in
//! `kernel/comps/soc-eic7700/`.

use core::fmt;

use crate::{
    events::IoEvents,
    fs::{
        file::{
            AccessMode, FileCommon, FileLike, Mappable, MappableObject, MappedObject, SeekFrom,
            StatusFlags, file_table::FdFlags,
        },
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    util::ioctl::RawIoctl,
    vm::vmar::{FileMmapRequest, MapHandle},
};

// Linux UAPI `DMA_BUF_IOCTL_SYNC` & `DMA_BUF_SET_NAME_*`
const DMA_BUF_IOCTL_SYNC: u32 = 0x4008_6200;
const DMA_BUF_SET_NAME_A: u32 = 0x4004_6201;
const DMA_BUF_SET_NAME_B: u32 = 0x4008_6201;

pub(super) const NPU_SPRAM_USABLE_SIZE: u32 = 0x0040_0000; // 4 MiB (`spram-size = <0x400000>`)

#[derive(Debug)]
struct NpuSramMapHandle;

impl MappedObject for NpuSramMapHandle {
    fn dup_at_offset(&self, _offset: usize) -> Box<dyn MappedObject> {
        Box::new(Self)
    }
}

/// Mmap-able NPU SPRAM file returned by `ES_NPU_IOCTL_GET_SRAM_FD`.
pub(super) struct NpuSramFile {
    common: FileCommon,
    size: usize,
}

impl NpuSramFile {
    pub(super) fn new(size: usize) -> Arc<Self> {
        Arc::new(Self {
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "dmabuf:[eswin-npu-sram]".to_string()),
                AccessMode::O_RDWR,
                StatusFlags::empty(),
            ),
            size,
        })
    }
}

impl Debug for NpuSramFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NpuSramFile")
            .field("size", &self.size)
            .finish()
    }
}

impl Mappable for NpuSramFile {
    fn map(&self, offset: usize, mut handle: MapHandle) -> Result<Box<dyn MappedObject>> {
        if offset >= self.size {
            return Err(errno!(EINVAL, "sram mmap offset out of range"));
        }
        let len = self.size - offset;
        let spram = super::hw_io()
            .and_then(|io| io.spram_io.as_ref())
            .ok_or_else(|| errno!(ENODEV, "sram iomem unavailable"))?;
        let sliced = spram.slice(offset..offset + len);
        handle.map_iomem(0, sliced);
        Ok(Box::new(NpuSramMapHandle))
    }
}

impl Pollable for NpuSramFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileLike for NpuSramFile {
    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn mappable(&self, _request: FileMmapRequest) -> Result<MappableObject<'_>> {
        Ok(MappableObject::Device(self))
    }

    fn seek(&self, seek_from: SeekFrom) -> Result<usize> {
        match seek_from {
            SeekFrom::Start(0) | SeekFrom::Current(0) => Ok(0),
            SeekFrom::End(0) => Ok(self.size),
            _ => Err(errno!(EINVAL)),
        }
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            DMA_BUF_IOCTL_SYNC | DMA_BUF_SET_NAME_A | DMA_BUF_SET_NAME_B => Ok(0),
            _ => Err(errno!(ENOTTY)),
        }
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _fd_flags: FdFlags) -> Box<dyn fmt::Display> {
        struct Info(usize);
        impl fmt::Display for Info {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                writeln!(f, "size:\t{}", self.0)?;
                writeln!(f, "exp_name:\teswin-npu-sram")
            }
        }
        Box::new(Info(self.size))
    }
}

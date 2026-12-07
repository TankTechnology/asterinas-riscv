// SPDX-License-Identifier: MPL-2.0

use aster_block::{BLOCK_SIZE, BlockDevice, SECTOR_SIZE};
use aster_nvme::NvmeBlockDevice;
use aster_virtio::device::block::device::BlockDevice as VirtIoBlockDevice;
use device_id::DeviceId;
use ostd::mm::VmIo;

use crate::{
    context::current_userspace,
    device::{Device, DeviceType, DevtmpfsInodeMeta, add_node, r#loop},
    events::IoEvents,
    fs::{
        file::{PerOpenFileOps, SettableStatusFlags, StatusFlags},
        vfs::{
            inode::FileOps,
            path::{Path, PathResolver},
        },
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    thread::kernel_thread::ThreadOptions,
    util::ioctl::{RawIoctl, dispatch_ioctl},
};

pub(super) fn init_in_first_kthread() {
    for device in aster_block::collect_all() {
        if device.is_partition() {
            continue;
        }

        // Spawn threads for virtio block devices
        if device.downcast_ref::<VirtIoBlockDevice>().is_some() {
            let device_clone = device.clone();
            let task_fn = move || {
                info!("spawn the virtio-block thread");
                let virtio_block_device = device_clone.downcast_ref::<VirtIoBlockDevice>().unwrap();
                loop {
                    virtio_block_device.handle_requests();
                }
            };
            ThreadOptions::new(task_fn).spawn();
        }
        // Spawn threads for NVMe block devices
        else if device.downcast_ref::<NvmeBlockDevice>().is_some() {
            let device_clone = device.clone();
            let task_fn = move || {
                info!("spawn the nvme-block thread");
                let nvme_block_device = device_clone.downcast_ref::<NvmeBlockDevice>().unwrap();
                loop {
                    nvme_block_device.handle_requests();
                }
            };
            ThreadOptions::new(task_fn).spawn();
        }
    }
}

pub(super) fn init_in_first_process(path_resolver: &PathResolver) -> Result<()> {
    for device in aster_block::collect_all() {
        let device = Arc::new(BlockFile::new(device));
        if let Some(devtmpfs_meta) = device.devtmpfs_meta() {
            let dev_id = device.id().as_encoded_u64();
            add_node(DeviceType::Block, dev_id, &devtmpfs_meta, path_resolver)?;
        }
    }

    Ok(())
}

mod ioctl_defs {
    use crate::util::ioctl::{InData, NoData, OutData, ioc};

    // Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/linux/fs.h>

    /// Returns whether the block device is read-only (`0` = read-write).
    pub(crate) type BlkRoGet = ioc!(BLKROGET, 0x12, 94, NoData);
    /// Returns the device size in 512-byte sectors (`unsigned long`).
    pub(crate) type BlkGetSize = ioc!(BLKGETSIZE, 0x12, 96, NoData);
    /// Flushes block device buffers.
    pub(crate) type BlkFlsBuf = ioc!(BLKFLSBUF, 0x12, 97, NoData);
    /// Returns the logical sector size of the block device.
    pub(crate) type BlkGetSectorSize = ioc!(BLKSSZGET, 0x12, 104, NoData);
    /// Returns the soft block size of the block device (`size_t` / `int`).
    pub(crate) type BlkBszGet = ioc!(BLKBSZGET, 0x12, 112, OutData<usize>);
    /// Sets the soft block size of the block device.
    pub(crate) type BlkBszSet = ioc!(BLKBSZSET, 0x12, 113, InData<usize>);
    /// Returns the device size in bytes.
    pub(crate) type BlkGetSize64 = ioc!(BLKGETSIZE64, 0x12, 114, OutData<u64>);
    /// Returns the minimum I/O size in bytes (`unsigned int`).
    pub(crate) type BlkIoMin = ioc!(BLKIOMIN, 0x12, 120, NoData);
    /// Returns the optimal I/O size in bytes (`unsigned int`).
    pub(crate) type BlkIoOpt = ioc!(BLKIOOPT, 0x12, 121, NoData);
    /// Returns the alignment offset in bytes (`int`).
    pub(crate) type BlkAlignOff = ioc!(BLKALIGNOFF, 0x12, 122, NoData);
    /// Returns the physical sector size in bytes (`unsigned int`).
    pub(crate) type BlkPbszGet = ioc!(BLKPBSZGET, 0x12, 123, NoData);
}

/// Represents a block device inode in the filesystem.
//
// TODO: This type wraps an `Arc<dyn BlockDevice>` in another `Arc` just to implement the `Device`
// trait. It leads to redundant vtable dispatch, reference counting, and heap allocation. We should
// devise a better strategy to eliminate the unnecessary intermediate `Arc`.
#[derive(Debug)]
struct BlockFile(Arc<dyn BlockDevice>);

impl BlockFile {
    fn new(device: Arc<dyn BlockDevice>) -> Self {
        Self(device)
    }
}

impl Device for BlockFile {
    fn type_(&self) -> DeviceType {
        DeviceType::Block
    }

    fn id(&self) -> DeviceId {
        self.0.id()
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsInodeMeta<'_>> {
        Some(DevtmpfsInodeMeta::new(self.0.name()))
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        // Loop devices need their own ioctl_with_table handler (LOOP_SET_FD, etc.).
        if self.0.downcast_ref::<r#loop::LoopDevice>().is_some() {
            let loop_file = r#loop::LoopFile::new(self.0.clone());
            return loop_file.open();
        }
        Ok(Box::new(OpenBlockFile(self.0.clone())))
    }
}

/// Represents an opened block device file ready for I/O operations.
//
// TODO: This type wraps an `Arc<dyn BlockDevice>` in another `Box` just to implement the
// `PerOpenFileOps` trait. It leads to redundant vtable dispatch and heap allocation. We should
// devise a better strategy to eliminate the unnecessary intermediate `Box`.
struct OpenBlockFile(Arc<dyn BlockDevice>);

impl FileOps for OpenBlockFile {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let total = writer.avail();
        if total == 0 {
            return Ok(0);
        }

        let device_size = self.0.metadata().nr_sectors * SECTOR_SIZE;
        if offset >= device_size {
            return Ok(0);
        }

        let read_len = total.min(device_size - offset);
        {
            // `VmIo::read` does not allow short writes,
            // so the writer must be precisely limited here.
            let mut limited_writer = writer.clone_exclusive();
            limited_writer.limit(read_len);
            self.0.read(offset, &mut limited_writer)?;
        }
        writer.skip(read_len);
        Ok(read_len)
    }

    fn write_at(
        &self,
        offset: usize,
        reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let total = reader.remain();
        if total == 0 {
            return Ok(0);
        }

        let device_size = self.0.metadata().nr_sectors * SECTOR_SIZE;
        if offset >= device_size {
            return_errno_with_message!(
                Errno::ENOSPC,
                "the write offset is beyond the block device"
            );
        }

        let write_len = total.min(device_size - offset);
        {
            // `VmIo::write` does not allow short writes,
            // so the reader must be precisely limited here.
            let mut limited_reader = reader.clone();
            limited_reader.limit(write_len);
            self.0.write(offset, &mut limited_reader)?;
        }
        reader.skip(write_len);
        Ok(write_len)
    }
}

impl Pollable for OpenBlockFile {
    fn poll(&self, mask: IoEvents, _: Option<&mut PollHandle>) -> IoEvents {
        let events = IoEvents::IN | IoEvents::OUT;
        events & mask
    }
}

impl PerOpenFileOps for OpenBlockFile {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }

    fn seek_end(&self) -> Result<Option<usize>> {
        Ok(Some(self.0.metadata().nr_sectors * SECTOR_SIZE))
    }

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        handle_common_block_ioctl(
            raw_ioctl,
            self.0.metadata().nr_sectors,
            false,
            SECTOR_SIZE.max(BLOCK_SIZE) as i32,
        )
    }

    fn settable_status_flags(&self) -> SettableStatusFlags {
        SettableStatusFlags::minimal().with_o_direct()
    }
}

pub(crate) fn handle_common_block_ioctl(
    raw_ioctl: RawIoctl,
    nr_sectors: usize,
    read_only: bool,
    logical_sector_size: i32,
) -> Result<i32> {
    use ioctl_defs::*;

    dispatch_ioctl!(match raw_ioctl {
        _cmd @ BlkRoGet => {
            let ro = i32::from(read_only);
            current_userspace!().write_val(raw_ioctl.arg(), &ro)?;
            Ok(0)
        }
        _cmd @ BlkGetSize => {
            let sectors = nr_sectors as u64;
            current_userspace!().write_val(raw_ioctl.arg(), &sectors)?;
            Ok(0)
        }
        _cmd @ BlkFlsBuf => {
            Ok(0)
        }
        _cmd @ BlkGetSectorSize => {
            current_userspace!().write_val(raw_ioctl.arg(), &logical_sector_size)?;
            Ok(0)
        }
        _cmd @ BlkBszGet => {
            let bsz = BLOCK_SIZE as i32;
            current_userspace!().write_val(raw_ioctl.arg(), &bsz)?;
            Ok(0)
        }
        _cmd @ BlkBszSet => {
            let bsz: i32 = current_userspace!().read_val(raw_ioctl.arg())?;
            let Ok(bsz) = usize::try_from(bsz) else {
                return_errno_with_message!(Errno::EINVAL, "invalid block size");
            };
            if !(SECTOR_SIZE..=BLOCK_SIZE).contains(&bsz) || !bsz.is_power_of_two() {
                return_errno_with_message!(Errno::EINVAL, "invalid block size");
            }
            Ok(0)
        }
        cmd @ BlkGetSize64 => {
            let size = (nr_sectors * SECTOR_SIZE) as u64;
            cmd.write(&size)?;
            Ok(0)
        }
        _cmd @ BlkIoMin => {
            let iomin = SECTOR_SIZE as u32;
            current_userspace!().write_val(raw_ioctl.arg(), &iomin)?;
            Ok(0)
        }
        _cmd @ BlkIoOpt => {
            let ioopt = BLOCK_SIZE as u32;
            current_userspace!().write_val(raw_ioctl.arg(), &ioopt)?;
            Ok(0)
        }
        _cmd @ BlkAlignOff => {
            let align = 0i32;
            current_userspace!().write_val(raw_ioctl.arg(), &align)?;
            Ok(0)
        }
        _cmd @ BlkPbszGet => {
            let pbsz = SECTOR_SIZE as u32;
            current_userspace!().write_val(raw_ioctl.arg(), &pbsz)?;
            Ok(0)
        }
        _ => return_errno_with_message!(
            Errno::ENOTTY,
            "the ioctl command is not supported by block devices"
        ),
    })
}

pub(super) fn lookup(id: DeviceId) -> Option<Arc<dyn Device>> {
    let block_device = aster_block::lookup(id)?;

    let mut registry = DEVICE_REGISTRY.lock();
    let block_device_file = registry
        .entry(id.to_raw())
        .or_insert_with(move || Arc::new(BlockFile::new(block_device)))
        .clone();
    Some(block_device_file)
}

// TODO: Merge the two mapping tables, one is here and the other is in the block component.
// Maintaining two mapping tables is undesirable due to duplication and (potential) inconsistency.
static DEVICE_REGISTRY: Mutex<BTreeMap<u32, Arc<dyn Device>>> = Mutex::new(BTreeMap::new());

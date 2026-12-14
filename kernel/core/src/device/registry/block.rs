// SPDX-License-Identifier: MPL-2.0

use alloc::borrow::ToOwned;

use aster_block::{BLOCK_SIZE, BlockDevice, SECTOR_SIZE, bio::BioStatus};
use aster_device::{
    class::{self, Class, ClassDevice},
    common::{Attr, DevNum, DeviceType as SysDeviceType},
};
use aster_nvme::NvmeBlockDevice;
use aster_virtio::device::block::device::BlockDevice as VirtIoBlockDevice;
use device_id::DeviceId;
use ostd::mm::VmIo;

use crate::{
    context::current_userspace,
    device::{Device, DeviceType},
    dispatch_ioctl,
    events::IoEvents,
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{PerOpenFileOps, SettableStatusFlags, StatusFlags, SyncMode},
        vfs::{inode::FileOps, path::Path},
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    thread::kernel_thread::ThreadOptions,
    util::{ReadWithLen, ioctl::RawIoctl},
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

    // Partition scanning performs synchronous block I/O, so the request
    // handling threads above must be available first.
    aster_block::scan_partitions();
}

struct BlockSysClass;

const BLOCK_SYS_ATTRS: &[Attr<ClassDevice<BlockSysClass>>] = &[
    Attr::ro("stat", |dev, w| {
        if let Some(stats) = dev.payload().io_stats() {
            writeln!(w, "{stats}")?;
        }
        Ok(())
    }),
    Attr::ro("size", |dev, w| {
        writeln!(w, "{}", dev.payload().metadata().nr_sectors)?;
        Ok(())
    }),
    Attr::ro("ro", |dev, w| {
        let ro = dev
            .payload()
            .downcast_ref::<crate::device::loopback::LoopDevice>()
            .is_some_and(|disk| disk.read_only());
        writeln!(w, "{}", u8::from(ro))?;
        Ok(())
    }),
];

const BLOCK_PART_ATTRS: &[Attr<ClassDevice<BlockSysClass>>] = &[Attr::ro("partition", |dev, w| {
    let name = dev.payload().name();
    let prefix = name.trim_end_matches(|c: char| c.is_ascii_digit());
    let part_num = &name[prefix.len()..];
    if part_num.is_empty() {
        writeln!(w, "{}", dev.payload().id().minor().get())?;
    } else {
        writeln!(w, "{}", part_num)?;
    }
    Ok(())
})];

static BLOCK_DISK_TYPE: SysDeviceType<ClassDevice<BlockSysClass>> = SysDeviceType::named("disk");
static BLOCK_PART_TYPE: SysDeviceType<ClassDevice<BlockSysClass>> = SysDeviceType {
    name: "partition",
    attrs: BLOCK_PART_ATTRS,
    devnode: None,
    has_device_link: false,
    append_uevent_vars_fn: None,
};

impl Class for BlockSysClass {
    const NAME: &'static str = "block";
    type Device = Arc<dyn BlockDevice>;

    fn dev_attrs(&self) -> &'static [Attr<ClassDevice<Self>>] {
        BLOCK_SYS_ATTRS
    }

    fn append_uevent_vars(
        &self,
        _dev: &ClassDevice<Self>,
        _vars: &mut aster_device::uevent::UeventVars,
    ) -> aster_device::common::Result<()> {
        Ok(())
    }
}

pub(super) fn init_in_first_process() -> Result<()> {
    let block_class = class::register(BlockSysClass)
        .map_err(|_| errno!(EEXIST, "failed to register block class"))?;
    let all_devices = aster_block::collect_all();
    let mut disks: Vec<(Arc<dyn BlockDevice>, Arc<ClassDevice<BlockSysClass>>)> = Vec::new();

    for device in &all_devices {
        if device.is_partition() {
            continue;
        }
        let sys_dev = ClassDevice::builder(&block_class, device.name().to_owned(), device.clone())
            .dev_type(&BLOCK_DISK_TYPE)
            .devnum(DevNum::block(device.id()))
            .build();
        aster_device::add_device(&sys_dev)
            .map_err(|_| errno!(EIO, "failed to register block disk in sysfs"))?;
        if let Some(disk) = device.downcast_ref::<crate::device::loopback::LoopDevice>() {
            aster_device::register_legacy_device_child(&sys_dev, disk.attributes())
                .map_err(|_| errno!(EIO, "failed to publish loop attributes"))?;
        }
        disks.push((device.clone(), sys_dev));
    }

    for device in &all_devices {
        if !device.is_partition() {
            continue;
        }
        let parent_sys = disks
            .iter()
            .find(|(disk, _)| {
                device
                    .whole_disk()
                    .is_some_and(|parent| parent.id() == disk.id())
            })
            .map(|(_, sys_dev)| sys_dev.clone());
        let mut builder =
            ClassDevice::builder(&block_class, device.name().to_owned(), device.clone())
                .dev_type(&BLOCK_PART_TYPE)
                .devnum(DevNum::block(device.id()));
        if let Some(parent_sys) = parent_sys {
            builder = builder.parent(parent_sys);
        }
        let sys_dev = builder.build();
        aster_device::add_device(&sys_dev)
            .map_err(|_| errno!(EIO, "failed to register block partition in sysfs"))?;
    }

    Ok(())
}

mod ioctl_defs {
    use crate::{
        ioc,
        util::ioctl::{InData, NoData, OutData},
    };

    // Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/linux/fs.h>

    pub(super) type BlkRoGet = ioc!(BLKROGET, 0x12, 94, NoData);
    pub(super) type BlkGetSize = ioc!(BLKGETSIZE, 0x12, 96, NoData);
    pub(super) type BlkFlsBuf = ioc!(BLKFLSBUF, 0x12, 97, NoData);
    pub(super) type BlkGetSectorSize = ioc!(BLKSSZGET, 0x12, 104, NoData);
    pub(super) type BlkBszGet = ioc!(BLKBSZGET, 0x12, 112, OutData<usize>);
    pub(super) type BlkBszSet = ioc!(BLKBSZSET, 0x12, 113, InData<usize>);
    pub(super) type BlkGetSize64 = ioc!(BLKGETSIZE64, 0x12, 114, OutData<u64>);
    pub(super) type BlkIoMin = ioc!(BLKIOMIN, 0x12, 120, NoData);
    pub(super) type BlkIoOpt = ioc!(BLKIOOPT, 0x12, 121, NoData);
    pub(super) type BlkAlignOff = ioc!(BLKALIGNOFF, 0x12, 122, NoData);
    pub(super) type BlkPbszGet = ioc!(BLKPBSZGET, 0x12, 123, NoData);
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

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        Some(DevtmpfsNodeMeta::new(self.0.name().to_owned()).unwrap())
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        if let Some(disk) = self.0.downcast_ref::<crate::device::loopback::LoopDevice>() {
            return Ok(Box::new(disk.open()));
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
        self.0.read_with_len(offset, writer, read_len)?;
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
            return Err(errno!(
                ENOSPC,
                "the write offset is beyond the block device"
            ));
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

    fn sync(&self, _mode: SyncMode) -> Result<()> {
        match self.0.sync()? {
            // Linux treats an unsupported block-device flush as success.
            // Reference: <https://github.com/torvalds/linux/blob/v6.16/block/fops.c#L609-L611>
            BioStatus::Complete | BioStatus::NotSupported => Ok(()),
            status @ (BioStatus::NoSpace | BioStatus::IoError) => Err(status.into()),
            BioStatus::Init | BioStatus::Submit | BioStatus::Zeros => {
                Err(errno!(EIO, "invalid block device flush status"))
            }
        }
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
                return Err(errno!(EINVAL, "invalid block size"));
            };
            if !(SECTOR_SIZE..=BLOCK_SIZE).contains(&bsz) || !bsz.is_power_of_two() {
                return Err(errno!(EINVAL, "invalid block size"));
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
        _ => Err(errno!(
            ENOTTY,
            "the ioctl command is not supported by block devices"
        )),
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

#[cfg(ktest)]
mod tests;

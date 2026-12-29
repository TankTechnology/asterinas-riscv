// SPDX-License-Identifier: MPL-2.0

//! PCI xHCI host controller driver exposing USB Mass Storage as a block device.

use alloc::{boxed::Box, format, string::String, sync::Arc, vec};
use core::{
    fmt::Debug,
    sync::atomic::{AtomicU32, Ordering},
};

use aster_block::{
    BlockDevice, BlockDeviceMeta, MajorIdOwner, SECTOR_SIZE,
    bio::{BioEnqueueError, BioStatus, BioType, SubmittedBio},
};
use aster_device::{
    bus::Driver,
    common::{Attr, Error as DeviceError, Result as DeviceResult},
};
use aster_pci::{
    bus::{PciBus, PciDevice, PciMatch},
    cfg_space::{Bar, Command},
};
use device_id::{DeviceId, MinorId};
use ostd::{
    bus::usb::UsbBulkDevice,
    io::IoMem,
    mm::{VmIo, dma::DmaWindow},
    sync::Mutex,
};
use spin::Once;

use crate::mass_storage::{BulkTransport, MassStorageError, UsbMassStorageDevice};

// PCI class code for USB 3.0 xHCI host controller.
const PCI_CLASS_SERIAL_BUS: u8 = 0x0c;
const PCI_SUBCLASS_USB: u8 = 0x03;
const PCI_PROGIF_XHCI: u8 = 0x30;

static USB_BLK_MAJOR: Once<MajorIdOwner> = Once::new();
static USB_BLK_MINOR: AtomicU32 = AtomicU32::new(0);

struct XhciBulkTransport(Mutex<UsbBulkDevice>);

impl BulkTransport for XhciBulkTransport {
    fn bulk_out(&self, data: &[u8]) -> Result<usize, MassStorageError> {
        self.0
            .lock()
            .bulk_out(data)
            .map_err(|_| MassStorageError::Transport)
    }

    fn bulk_in(&self, buf: &mut [u8]) -> Result<usize, MassStorageError> {
        self.0
            .lock()
            .bulk_in(buf)
            .map_err(|_| MassStorageError::Transport)
    }
}

struct UsbBlockDevice {
    name: String,
    id: DeviceId,
    disk: Mutex<UsbMassStorageDevice<XhciBulkTransport>>,
    nr_sectors: usize,
}

impl Debug for UsbBlockDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UsbBlockDevice")
            .field("name", &self.name)
            .field("nr_sectors", &self.nr_sectors)
            .finish()
    }
}

impl BlockDevice for UsbBlockDevice {
    fn enqueue(&self, bio: SubmittedBio) -> Result<(), BioEnqueueError> {
        let bio_type = bio.type_();
        let disk = self.disk.lock();
        if bio_type == BioType::Flush {
            let status = if disk.sync_cache().is_ok() {
                BioStatus::Complete
            } else {
                BioStatus::IoError
            };
            bio.complete(status);
            return Ok(());
        }

        let mut lba = bio.sid_range().start.to_raw() as u32;
        for segment in bio.segments() {
            let nbytes = segment.nbytes();
            let count = (nbytes / SECTOR_SIZE) as u16;
            if count == 0 {
                continue;
            }
            let mut tmp = vec![0u8; nbytes];
            let ok = match bio_type {
                BioType::Read => {
                    if disk.read_blocks(lba, count, &mut tmp).is_ok() {
                        segment.dma_slice().write_bytes(0, &tmp).is_ok()
                    } else {
                        false
                    }
                }
                BioType::Write => {
                    if segment.dma_slice().read_bytes(0, &mut tmp).is_ok() {
                        disk.write_blocks(lba, count, &tmp).is_ok()
                    } else {
                        false
                    }
                }
                _ => true,
            };
            if !ok {
                bio.complete(BioStatus::IoError);
                return Ok(());
            }
            lba = lba.wrapping_add(u32::from(count));
        }

        bio.complete(BioStatus::Complete);
        Ok(())
    }

    fn metadata(&self) -> BlockDeviceMeta {
        BlockDeviceMeta {
            max_nr_segments_per_bio: usize::MAX,
            nr_sectors: self.nr_sectors,
        }
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn id(&self) -> DeviceId {
        self.id
    }
}

struct PciXhciDriver;

impl Driver<PciBus> for PciXhciDriver {
    fn name(&self) -> &str {
        "xhci-pci"
    }

    fn match_data(&self) -> &[PciMatch] {
        &[PciMatch::Class {
            class: PCI_CLASS_SERIAL_BUS,
            subclass: PCI_SUBCLASS_USB,
            prog_if: PCI_PROGIF_XHCI,
        }]
    }

    fn suppress_bind_attrs(&self) -> bool {
        true
    }

    fn on_probe(&self, device: &Arc<PciDevice>) -> DeviceResult<()> {
        let cmd = device.read_command();
        device.write_command(cmd | Command::MEMORY_SPACE | Command::BUS_MASTER);
        let Some(Bar::Memory(mem_bar)) = device.bar_manager().bar(0) else {
            return Err(DeviceError::NoDriver);
        };
        let base = mem_bar.base() as usize;
        let size = mem_bar.size() as usize;
        let mmio = IoMem::acquire(base..base + size).map_err(|_| DeviceError::NoDriver)?;
        let dma_window = DmaWindow::new(0, 0, usize::MAX).ok_or(DeviceError::NoDriver)?;
        let bulk = match UsbBulkDevice::open_mass_storage(mmio, dma_window) {
            Ok(dev) => dev,
            Err(err) => {
                ostd::info!("xhci-pci: no USB Mass Storage BOT device found: {:?}", err);
                return Ok(());
            }
        };
        let disk = match UsbMassStorageDevice::probe(XhciBulkTransport(Mutex::new(bulk)), 0) {
            Ok(d) => d,
            Err(err) => {
                ostd::warn!("xhci-pci: USB Mass Storage SCSI probe failed: {:?}", err);
                return Ok(());
            }
        };
        let cap = disk.capacity();
        let nr_sectors =
            (cap.block_count as usize) * (cap.block_size as usize / SECTOR_SIZE).max(1);
        let major = USB_BLK_MAJOR
            .call_once(|| aster_block::allocate_major("usbblk").unwrap())
            .get();
        let minor = USB_BLK_MINOR.fetch_add(1, Ordering::Relaxed);
        let name = format!("usb{}", minor);
        ostd::info!(
            "xhci-pci: registered USB Mass Storage /dev/{} ({} sectors, {}B blocks)",
            name,
            nr_sectors,
            cap.block_size,
        );
        let blk = Arc::new(UsbBlockDevice {
            name,
            id: DeviceId::new(major, MinorId::new(minor)),
            disk: Mutex::new(disk),
            nr_sectors,
        });
        let _ = aster_block::register(blk);
        Ok(())
    }

    fn dev_attrs(&self) -> &'static [Attr<PciDevice>] {
        &[]
    }
}

pub(crate) fn init() {
    if let Some(bus) = aster_pci::PCI_BUS.get() {
        if let Ok(handle) = bus.register_driver(Box::new(PciXhciDriver)) {
            core::mem::forget(handle);
        }
    }
}

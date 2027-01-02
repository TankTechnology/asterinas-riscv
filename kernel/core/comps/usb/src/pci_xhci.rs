// SPDX-License-Identifier: MPL-2.0

//! PCI xHCI host controller driver exposing USB Mass Storage as a block device.

use alloc::{boxed::Box, format, string::String, sync::Arc, vec, vec::Vec};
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

// Maximum bytes per coalesced USB Mass Storage SCSI READ_10/WRITE_10 transfer.
// Kept under 64 KiB so every bulk data phase fits in a single xHCI TRB (max 64 KiB - 1).
const MAX_XFER_BYTES: usize = 60 * 1024;

struct UsbBlockInner {
    disk: UsbMassStorageDevice<XhciBulkTransport>,
    bounce: Vec<u8>,
}

struct UsbBlockDevice {
    name: String,
    id: DeviceId,
    inner: Mutex<UsbBlockInner>,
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
        let mut inner = self.inner.lock();
        if bio_type == BioType::Flush {
            let status = if inner.disk.sync_cache().is_ok() {
                BioStatus::Complete
            } else {
                BioStatus::IoError
            };
            bio.complete(status);
            return Ok(());
        }

        let segments = bio.segments();
        let mut lba = bio.sid_range().start.to_raw() as u32;
        let mut idx = 0usize;

        while idx < segments.len() {
            // Skip any zero-sector segment.
            let seg_len = segments[idx].nbytes();
            if seg_len < SECTOR_SIZE {
                idx += 1;
                continue;
            }

            // If a single segment exceeds MAX_XFER_BYTES, stream it in MAX_XFER_BYTES chunks.
            if seg_len > MAX_XFER_BYTES {
                let mut off = 0usize;
                while off < seg_len {
                    let chunk = (seg_len - off).min(MAX_XFER_BYTES);
                    let count = (chunk / SECTOR_SIZE) as u16;
                    if count == 0 {
                        break;
                    }
                    let xfer_bytes = usize::from(count) * SECTOR_SIZE;
                    let UsbBlockInner { disk, bounce } = &mut *inner;
                    let ok = match bio_type {
                        BioType::Read => {
                            disk.read_blocks(lba, count, &mut bounce[..xfer_bytes])
                                .is_ok()
                                && segments[idx]
                                    .dma_slice()
                                    .write_bytes(off, &bounce[..xfer_bytes])
                                    .is_ok()
                        }
                        BioType::Write => {
                            segments[idx]
                                .dma_slice()
                                .read_bytes(off, &mut bounce[..xfer_bytes])
                                .is_ok()
                                && disk.write_blocks(lba, count, &bounce[..xfer_bytes]).is_ok()
                        }
                        _ => true,
                    };
                    if !ok {
                        bio.complete(BioStatus::IoError);
                        return Ok(());
                    }
                    lba = lba.wrapping_add(u32::from(count));
                    off += xfer_bytes;
                }
                idx += 1;
                continue;
            }

            // Coalesce consecutive BIO segments up to MAX_XFER_BYTES into one SCSI transfer.
            let start_idx = idx;
            let mut total_bytes = 0usize;
            while idx < segments.len() {
                let n = segments[idx].nbytes();
                if n < SECTOR_SIZE || total_bytes + n > MAX_XFER_BYTES {
                    break;
                }
                total_bytes += n;
                idx += 1;
            }

            let count = (total_bytes / SECTOR_SIZE) as u16;
            let UsbBlockInner { disk, bounce } = &mut *inner;
            let ok = match bio_type {
                BioType::Read => {
                    if disk
                        .read_blocks(lba, count, &mut bounce[..total_bytes])
                        .is_ok()
                    {
                        let mut off = 0usize;
                        let mut all_ok = true;
                        for seg in &segments[start_idx..idx] {
                            let n = seg.nbytes();
                            if seg
                                .dma_slice()
                                .write_bytes(0, &bounce[off..off + n])
                                .is_err()
                            {
                                all_ok = false;
                                break;
                            }
                            off += n;
                        }
                        all_ok
                    } else {
                        false
                    }
                }
                BioType::Write => {
                    let mut off = 0usize;
                    let mut all_ok = true;
                    for seg in &segments[start_idx..idx] {
                        let n = seg.nbytes();
                        if seg
                            .dma_slice()
                            .read_bytes(0, &mut bounce[off..off + n])
                            .is_err()
                        {
                            all_ok = false;
                            break;
                        }
                        off += n;
                    }
                    all_ok
                        && disk
                            .write_blocks(lba, count, &bounce[..total_bytes])
                            .is_ok()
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

/// Probes SCSI capacity on an opened [`UsbBulkDevice`] and registers it into
/// `aster-block` as `/dev/usb{N}`. Shared by both PCI xHCI and platform DWC3
/// xHCI hosts (e.g., Milk-V Megrez).
pub(crate) fn register_usb_bulk_device(
    source: &str,
    bulk: UsbBulkDevice,
) -> Result<String, MassStorageError> {
    let disk = UsbMassStorageDevice::probe(XhciBulkTransport(Mutex::new(bulk)), 0)?;
    let cap = disk.capacity();
    let nr_sectors = (cap.block_count as usize) * (cap.block_size as usize / SECTOR_SIZE).max(1);
    let major = USB_BLK_MAJOR
        .call_once(|| aster_block::allocate_major("usbblk").unwrap())
        .get();
    let minor = USB_BLK_MINOR.fetch_add(1, Ordering::Relaxed);
    let name = format!("usb{}", minor);
    ostd::info!(
        "{}: registered USB Mass Storage /dev/{} ({} sectors, {}B blocks)",
        source,
        name,
        nr_sectors,
        cap.block_size,
    );
    let blk = Arc::new(UsbBlockDevice {
        name: name.clone(),
        id: DeviceId::new(major, MinorId::new(minor)),
        inner: Mutex::new(UsbBlockInner {
            disk,
            bounce: vec![0u8; MAX_XFER_BYTES],
        }),
        nr_sectors,
    });
    let _ = aster_block::register(blk);
    Ok(name)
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
        if let Err(err) = register_usb_bulk_device("xhci-pci", bulk) {
            ostd::warn!("xhci-pci: USB Mass Storage SCSI probe failed: {:?}", err);
        }
        Ok(())
    }

    fn dev_attrs(&self) -> &'static [Attr<PciDevice>] {
        &[]
    }
}

pub(crate) fn init() {
    if let Some(bus) = aster_pci::PCI_BUS.get()
        && let Ok(handle) = bus.register_driver(Box::new(PciXhciDriver))
    {
        core::mem::forget(handle);
    }
}

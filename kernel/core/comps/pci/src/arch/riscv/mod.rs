// SPDX-License-Identifier: MPL-2.0

//! PCI bus access

use core::ops::RangeInclusive;

use fdt_util::AcquireIoMems;
use ostd::{Error, arch::boot::DEVICE_TREE, io::IoMem, mm::VmIoOnce, sync::SpinLock, warn};
use spin::Once;

use crate::PciDeviceLocation;

static PCI_ECAM_CFG_SPACE: Once<IoMem> = Once::new();
static PCI_MMIO32_ALLOC: SpinLock<Option<(u64, u64)>> = SpinLock::new(None);

/// Allocates a naturally-aligned MMIO address from the DTB 32-bit PCI window
/// for PCI devices whose BAR was left unassigned (`0`) by firmware.
pub(crate) fn alloc_mmio(size: u64) -> Option<u64> {
    if size == 0 || !size.is_power_of_two() {
        return None;
    }
    let align = size.max(0x1000);
    let mut guard = PCI_MMIO32_ALLOC.lock();
    let (cursor, end) = guard.as_mut()?;
    let aligned = (*cursor).checked_add(align - 1)? & !(align - 1);
    let next = aligned.checked_add(size)?;
    if next > *end {
        return None;
    }
    *cursor = next;
    Some(aligned)
}

pub(crate) fn write32(location: &PciDeviceLocation, offset: u32, value: u32) -> Result<(), Error> {
    if offset > PCI_ECAM_MAX_OFFSET {
        return Err(Error::InvalidArgs);
    }
    PCI_ECAM_CFG_SPACE.get().ok_or(Error::IoError)?.write_once(
        (encode_as_address_offset(location) | offset) as usize,
        &value,
    )
}

pub(crate) fn read32(location: &PciDeviceLocation, offset: u32) -> Result<u32, Error> {
    if offset > PCI_ECAM_MAX_OFFSET {
        return Err(Error::InvalidArgs);
    }
    PCI_ECAM_CFG_SPACE
        .get()
        .ok_or(Error::IoError)?
        .read_once((encode_as_address_offset(location) | offset) as usize)
}

/// The maximum offset in the 12-bit configuration space when using [`encode_as_address_offset`].
const PCI_ECAM_MAX_OFFSET: u32 = 0xffc;

const PCI_ECAM_BUS_SHIFT: u32 = 20;
const PCI_ECAM_DEVICE_SHIFT: u32 = 15;
const PCI_ECAM_FUNCTION_SHIFT: u32 = 12;

/// Encodes the bus, device, and function into an address offset in the PCI MMIO region.
fn encode_as_address_offset(location: &PciDeviceLocation) -> u32 {
    // We only support ECAM here for RISC-V platforms. Offsets are from
    // <https://www.kernel.org/doc/Documentation/devicetree/bindings/pci/host-generic-pci.txt>.
    ((location.bus as u32) << PCI_ECAM_BUS_SHIFT)
        | ((location.device as u32) << PCI_ECAM_DEVICE_SHIFT)
        | ((location.function as u32) << PCI_ECAM_FUNCTION_SHIFT)
}

/// Initializes the platform-specific module for accessing the PCI configuration space.
///
/// Returns a range for the PCI bus number, or [`None`] if there is no PCI bus.
pub(crate) fn init() -> Option<RangeInclusive<u8>> {
    // We follow the Linux's PCI device tree to obtain the register information
    // about the PCI bus. See also the specification at
    // <https://www.kernel.org/doc/Documentation/devicetree/bindings/pci/host-generic-pci.txt>.
    //
    // TODO: Support multiple PCIe segment groups instead of assuming only one
    // PCIe segment group is in use.
    let Some(pci) = DEVICE_TREE
        .get()
        .unwrap()
        .find_compatible(&["pci-host-ecam-generic"])
    else {
        warn!("no generic host controller node found in the device tree");
        return None;
    };

    let bus_range = if let Some(prop) = pci.property("bus-range") {
        if prop.value.len() != 8 || prop.value[0..3] != [0, 0, 0] || prop.value[4..7] != [0, 0, 0] {
            warn!(
                "node should have a `bus-range` property with two bytes, but found `{:?}`",
                prop.value
            );
            return None;
        }
        if prop.value[3] != 0 {
            // TODO: We don't support this case because the base address corresponds to the first
            // bus. Therefore, an offset must be applied to the bus value in `read32`/`write32`.
            warn!(
                "node with a non-zero bus start `{}` is not supported yet",
                prop.value[3]
            );
            return None;
        }
        prop.value[3]..=prop.value[7]
    } else {
        // "bus-range: Optional property [..] If absent, defaults to <0 255> (i.e. all buses)."
        0..=255
    };

    let io_size = (*bus_range.end() as usize + 1) << PCI_ECAM_BUS_SHIFT;
    let [io_mem] = pci.acquire_io_mems([io_size])?;

    PCI_ECAM_CFG_SPACE.call_once(|| io_mem);

    // Parse standard 7-cell PCI OF `ranges` to seed 32-bit MMIO BAR fallback allocation
    // when booting directly without firmware BAR assignment (e.g. QEMU `-kernel`).
    if let Some(ranges) = pci.property("ranges") {
        for chunk in ranges.value.chunks_exact(28) {
            let pci_hi = u32::from_be_bytes(chunk[0..4].try_into().unwrap());
            let space_code = (pci_hi >> 24) & 0x3;
            if space_code == 0x2 {
                let cpu_hi = u32::from_be_bytes(chunk[12..16].try_into().unwrap()) as u64;
                let cpu_lo = u32::from_be_bytes(chunk[16..20].try_into().unwrap()) as u64;
                let sz_hi = u32::from_be_bytes(chunk[20..24].try_into().unwrap()) as u64;
                let sz_lo = u32::from_be_bytes(chunk[24..28].try_into().unwrap()) as u64;
                let base = (cpu_hi << 32) | cpu_lo;
                let size = (sz_hi << 32) | sz_lo;
                if base != 0 && size != 0 {
                    *PCI_MMIO32_ALLOC.lock() = Some((base, base.saturating_add(size)));
                    break;
                }
            }
        }
    }

    Some(bus_range)
}

pub(crate) const MSIX_DEFAULT_MSG_ADDR: u32 = 0x2400_0000;

pub(crate) fn construct_remappable_msix_address(_remapping_index: u32) -> u32 {
    unimplemented!()
}

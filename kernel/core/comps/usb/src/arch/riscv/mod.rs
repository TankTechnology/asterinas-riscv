// SPDX-License-Identifier: MPL-2.0

use alloc::sync::Arc;
use core::{ops::Range, str};

use aster_input::input_dev::RegisteredInputDevice;
use fdt::node::FdtNode;
use ostd::{
    arch::{
        boot::DEVICE_TREE,
        irq::{self as arch_irq, InterruptSourceInFdt},
    },
    bus::usb::{
        MouseReportLayout, PollingUsbHidHost, UsbBulkDevice, UsbDeviceInfo, UsbHidInfo,
        UsbHidReport, UsbKeyboardError,
    },
    io::IoMem,
    irq::IrqLine,
    mm::{HasSize, dma::DmaWindow, io::VmIoOnce},
    sync::{Mutex, SpinLock, Waiter},
    timer,
};
use spin::Once;

use crate::{
    keyboard::{HidBootKeyboard, register as register_keyboard},
    mouse::{HidBootMouse, register as register_mouse},
    pci_xhci::register_usb_bulk_device,
};

mod capability;

const EIC7700_DWC3_MMIO_SIZE: usize = 0x1_0000;
const EIC7700_USB0_MMIO_START: usize = 0x5048_0000;
const EIC7700_USB1_MMIO_START: usize = 0x5049_0000;
const EIC7700_DRAM_START: usize = 0x8000_0000;
const EIC7700_DRAM_SIZE: usize = 0x4_0000_0000;
const PAGE_SIZE: usize = 0x1000;
const USB_HOST_SELECTOR: &str = "asterinas,usb-host";
const DWC3_GCTL: usize = 0xc110;
const DWC3_GCTL_PRTCAPDIR_MASK: u32 = 0x3 << 12;
const DWC3_GCTL_PRTCAP_HOST: u32 = 0x1 << 12;
const XHCI_PORTSC_OFFSET_FROM_OP: usize = 0x400;
const XHCI_PORTSC_STRIDE: usize = 0x10;
const XHCI_PORTSC_CCS: u32 = 1 << 0;
// 250 Hz timer wakeup ticks used for low-overhead hotplug port polling (~250 ms)
// and debounce settle delay (~160 ms).
const HOTPLUG_POLL_TICKS: usize = 64;
const HOTPLUG_DEBOUNCE_TICKS: usize = 40;

#[derive(Clone, Debug, Eq, PartialEq)]
struct Dwc3HostConfig {
    mmio_range: Range<usize>,
    interrupt_parent: u32,
    interrupt: u32,
    dma_window: DmaWindow,
}

#[derive(Debug)]
struct HostResources {
    mmio: IoMem,
    dma_window: DmaWindow,
    interrupt_source: InterruptSourceInFdt,
    max_ports: u8,
}

/// Computes the byte offset of xHCI `PORTSC` for 0-based `port_index`.
const fn xhci_portsc_offset(op_base: usize, port_index: u8) -> usize {
    op_base + XHCI_PORTSC_OFFSET_FROM_OP + (port_index as usize) * XHCI_PORTSC_STRIDE
}

/// Returns a bitmask of xHCI root-hub ports currently reporting Current Connect
/// Status (`PORTSC.CCS == 1`).
fn xhci_port_connect_mask(mmio: &IoMem, max_ports: u8) -> u64 {
    let op_base = (mmio.read_once::<u32>(0).unwrap_or(0) & 0xff) as usize;
    if op_base == 0 || op_base >= 0x100 {
        return 0;
    }
    let mut mask = 0u64;
    let ports = max_ports.min(64);
    for port in 0..ports {
        let off = xhci_portsc_offset(op_base, port);
        if off + 4 <= mmio.size() {
            let portsc = mmio.read_once::<u32>(off).unwrap_or(0);
            if (portsc & XHCI_PORTSC_CCS) != 0 {
                mask |= 1u64 << port;
            }
        }
    }
    mask
}

const MAX_SELECTED_DWC3_HOSTS: usize = 2;

static DWC3_HOST_RESOURCES: SpinLock<[Option<HostResources>; MAX_SELECTED_DWC3_HOSTS]> =
    SpinLock::new([None, None]);

fn dwc3_host_gctl(gctl: u32) -> u32 {
    (gctl & !DWC3_GCTL_PRTCAPDIR_MASK) | DWC3_GCTL_PRTCAP_HOST
}

fn prepare_dwc3_host(mmio: &IoMem) -> Result<(), ()> {
    let gctl = mmio.read_once::<u32>(DWC3_GCTL).map_err(|_| ())?;
    let host_gctl = dwc3_host_gctl(gctl);
    if host_gctl != gctl {
        mmio.write_once(DWC3_GCTL, &host_gctl).map_err(|_| ())?;
    }

    let observed = mmio.read_once::<u32>(DWC3_GCTL).map_err(|_| ())?;
    if observed & DWC3_GCTL_PRTCAPDIR_MASK != DWC3_GCTL_PRTCAP_HOST {
        return Err(());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConfigError {
    Disabled,
    UnsupportedCompatible,
    NotHost,
    InvalidMmio,
    InvalidInterrupt,
    CoherentDma,
    InvalidDmaWindow,
}

#[derive(Clone, Copy)]
struct ConfigFields<'a> {
    status: Option<&'a str>,
    is_dwc3: bool,
    dr_mode: Option<&'a str>,
    mmio: Option<(usize, usize)>,
    interrupt_parent: Option<u32>,
    interrupt: Option<u32>,
    dma_noncoherent: bool,
    dma_ranges: Option<&'a [u8]>,
}

fn parse_dma_window(bytes: &[u8]) -> Option<DmaWindow> {
    if bytes.len() != 3 * size_of::<u64>() {
        return None;
    }
    let read_u64 = |offset| u64::from_be_bytes(bytes[offset..offset + 8].try_into().unwrap());
    let device_start = read_u64(0);
    let cpu_start = read_u64(8);
    let size = read_u64(16);

    let device_start = usize::try_from(device_start).ok()?;
    let cpu_start = usize::try_from(cpu_start).ok()?;
    let size = usize::try_from(size).ok()?;
    if !device_start.is_multiple_of(PAGE_SIZE)
        || !cpu_start.is_multiple_of(PAGE_SIZE)
        || !size.is_multiple_of(PAGE_SIZE)
    {
        return None;
    }

    DmaWindow::new(device_start, cpu_start, size)
}

fn effective_dma_window(mmio_start: usize, advertised: DmaWindow) -> Option<DmaWindow> {
    let is_eic7700_xhci = matches!(
        mmio_start,
        EIC7700_USB0_MMIO_START | EIC7700_USB1_MMIO_START
    );
    let is_eic7700_parent_window =
        advertised == DmaWindow::new(0, 0xc000_0000, 0x200_0000_0000).unwrap();
    if is_eic7700_xhci && is_eic7700_parent_window {
        // The EIC7700 U-Boot xHCI handoff programs direct DRAM addresses in
        // DCBAAP and related registers. Preserve that working device view.
        DmaWindow::new(EIC7700_DRAM_START, EIC7700_DRAM_START, EIC7700_DRAM_SIZE)
    } else {
        Some(advertised)
    }
}

fn validate_config(fields: ConfigFields<'_>) -> Result<Dwc3HostConfig, ConfigError> {
    if !matches!(fields.status, None | Some("ok" | "okay")) {
        return Err(ConfigError::Disabled);
    }
    if !fields.is_dwc3 {
        return Err(ConfigError::UnsupportedCompatible);
    }
    if fields.dr_mode != Some("host") {
        return Err(ConfigError::NotHost);
    }

    let (mmio_start, mmio_size) = fields.mmio.ok_or(ConfigError::InvalidMmio)?;
    if mmio_size != EIC7700_DWC3_MMIO_SIZE || !mmio_start.is_multiple_of(PAGE_SIZE) {
        return Err(ConfigError::InvalidMmio);
    }
    let mmio_end = mmio_start
        .checked_add(mmio_size)
        .ok_or(ConfigError::InvalidMmio)?;

    let interrupt_parent = fields
        .interrupt_parent
        .filter(|value| *value != 0)
        .ok_or(ConfigError::InvalidInterrupt)?;
    let interrupt = fields
        .interrupt
        .filter(|value| *value != 0)
        .ok_or(ConfigError::InvalidInterrupt)?;

    if !fields.dma_noncoherent {
        return Err(ConfigError::CoherentDma);
    }
    let advertised_dma_window = fields
        .dma_ranges
        .and_then(parse_dma_window)
        .ok_or(ConfigError::InvalidDmaWindow)?;
    let dma_window = effective_dma_window(mmio_start, advertised_dma_window)
        .ok_or(ConfigError::InvalidDmaWindow)?;

    Ok(Dwc3HostConfig {
        mmio_range: mmio_start..mmio_end,
        interrupt_parent,
        interrupt,
        dma_window,
    })
}

fn resolve_selected<T>(
    selector: Option<&str>,
    resolve: impl FnOnce(&str) -> Option<T>,
) -> Option<T> {
    selector
        .filter(|selector| !selector.is_empty())
        .and_then(resolve)
}

fn selected_host_paths(value: &[u8]) -> Option<[Option<&str>; MAX_SELECTED_DWC3_HOSTS]> {
    let strings = value.strip_suffix(&[0])?;
    if strings.is_empty() {
        return None;
    }

    let mut paths = [None; MAX_SELECTED_DWC3_HOSTS];
    for (count, bytes) in strings.split(|byte| *byte == 0).enumerate() {
        if bytes.is_empty() || count == MAX_SELECTED_DWC3_HOSTS {
            return None;
        }
        paths[count] = Some(str::from_utf8(bytes).ok()?);
    }
    Some(paths)
}

fn config_from_node(node: FdtNode<'_, '_>) -> Result<Dwc3HostConfig, ConfigError> {
    let status = match node.property("status") {
        Some(property) => Some(property.as_str().ok_or(ConfigError::Disabled)?),
        None => None,
    };
    let is_dwc3 = node
        .compatible()
        .is_some_and(|compatibles| compatibles.all().any(|value| value == "snps,dwc3"));
    let dr_mode = node
        .property("dr_mode")
        .or_else(|| node.property("dr-mode"))
        .and_then(|property| property.as_str());
    let mmio = node.reg().and_then(|mut regions| {
        let region = regions.next()?;
        Some((region.starting_address as usize, region.size?))
    });
    let interrupt_parent = node
        .property("interrupt-parent")
        .and_then(|property| property.as_usize())
        .and_then(|value| value.try_into().ok());
    let interrupt = node
        .interrupts()
        .and_then(|mut interrupts| interrupts.next())
        .and_then(|value| value.try_into().ok());
    let dma_noncoherent = node.property("dma-noncoherent").is_some();
    let dma_ranges = node.property("dma-ranges");

    validate_config(ConfigFields {
        status,
        is_dwc3,
        dr_mode,
        mmio,
        interrupt_parent,
        interrupt,
        dma_noncoherent,
        dma_ranges: dma_ranges.map(|property| property.value),
    })
}

pub(super) fn init() {
    let device_tree = DEVICE_TREE.get().unwrap();
    let selector = device_tree
        .find_node("/chosen")
        .and_then(|chosen| chosen.property(USB_HOST_SELECTOR));
    let Some(selector) = selector else {
        return;
    };
    let Some(selectors) = selected_host_paths(selector.value) else {
        ostd::warn!("invalid '/chosen/{}' property", USB_HOST_SELECTOR);
        return;
    };
    let mut resources = DWC3_HOST_RESOURCES.lock();
    for (index, selector) in selectors.into_iter().flatten().enumerate() {
        let Some(node) = resolve_selected(Some(selector), |path| device_tree.find_node(path))
        else {
            ostd::warn!(
                "failed to resolve USB host {} selected by '/chosen/{}'",
                index,
                USB_HOST_SELECTOR
            );
            continue;
        };
        let config = match config_from_node(node) {
            Ok(config) => config,
            Err(error) => {
                ostd::warn!("rejected selected USB host {}: {:?}", index, error);
                continue;
            }
        };

        ostd::info!(
            "Selected DWC3 USB host {}: mmio={:#x?}, interrupt={}:{}, DMA={:#x}+{:#x}->{:#x}",
            index,
            config.mmio_range,
            config.interrupt_parent,
            config.interrupt,
            config.dma_window.device_start(),
            config.dma_window.size(),
            config.dma_window.cpu_start(),
        );

        let mmio = match IoMem::acquire(config.mmio_range.clone()) {
            Ok(mmio) => mmio,
            Err(_) => {
                ostd::warn!(
                    "failed to retain selected xHCI MMIO range for host {}",
                    index
                );
                continue;
            }
        };

        let capabilities = match capability::probe(&mmio) {
            Ok(capabilities) => capabilities,
            Err(error) => {
                ostd::warn!(
                    "xHCI capability probe failed for host {}: {:?}",
                    index,
                    error
                );
                continue;
            }
        };
        ostd::info!(
            "Detected xHCI {} {:#06x}: slots={}, ports={}, interrupters={}, AC64={}, CSZ64={}",
            index,
            capabilities.version,
            capabilities.max_slots,
            capabilities.max_ports,
            capabilities.max_interrupters,
            capabilities.addresses_64bit,
            capabilities.contexts_64byte,
        );

        resources[index] = Some(HostResources {
            mmio,
            dma_window: config.dma_window,
            interrupt_source: InterruptSourceInFdt {
                interrupt_parent: config.interrupt_parent,
                arguments: [config.interrupt],
            },
            max_ports: capabilities.max_ports,
        });
    }
}

static HID_HOSTS: [Once<Mutex<PollingUsbHidHost>>; MAX_SELECTED_DWC3_HOSTS] =
    [Once::new(), Once::new()];

struct DeferredKeyboardState {
    decoder: HidBootKeyboard,
    registered: RegisteredInputDevice,
}

impl DeferredKeyboardState {
    fn new(info: UsbDeviceInfo) -> Self {
        ostd::info!(
            "USB boot keyboard registered: {:04x}:{:04x} bus=usb name=usb_boot_keyboard",
            info.vendor_id,
            info.product_id,
        );
        Self {
            decoder: HidBootKeyboard::new(),
            registered: register_keyboard(info.vendor_id, info.product_id),
        }
    }
}

struct DeferredMouseState {
    decoder: HidBootMouse,
    registered: RegisteredInputDevice,
}

impl DeferredMouseState {
    fn new(info: UsbDeviceInfo, layout: Option<MouseReportLayout>) -> Self {
        let layout = layout.unwrap_or(crate::mouse::BOOT_MOUSE_LAYOUT);
        ostd::info!(
            "USB boot mouse registered: {:04x}:{:04x} bus=usb name=usb_boot_mouse",
            info.vendor_id,
            info.product_id,
        );
        Self {
            decoder: HidBootMouse::new(layout),
            registered: register_mouse(info.vendor_id, info.product_id, layout),
        }
    }
}

/// Failed transfers in a row before the HID task gives up for good.
///
/// A failed transfer leaves the report queue re-armed, so a device that
/// recovers delivers its next report on its own and the run resets to zero.
/// This threshold is only for a controller that is really gone.
const HID_FAILURE_RETIREMENT_THRESHOLD: u32 = 32;

struct DeferredHidState {
    keyboard: Option<DeferredKeyboardState>,
    mouse: Option<DeferredMouseState>,
    /// Failed transfers in a row since the last delivered report.
    consecutive_failures: u32,
}

impl DeferredHidState {
    fn new(info: UsbHidInfo) -> Self {
        Self {
            keyboard: info.keyboard.map(DeferredKeyboardState::new),
            mouse: info
                .mouse
                .map(|mouse| DeferredMouseState::new(mouse, info.mouse_layout)),
            consecutive_failures: 0,
        }
    }
}

struct EnabledHidIrqs<'a> {
    host: &'a Mutex<PollingUsbHidHost>,
}

impl<'a> EnabledHidIrqs<'a> {
    fn new(host: &'a Mutex<PollingUsbHidHost>) -> Result<Self, UsbKeyboardError> {
        let enable_result = host.lock().enable_irq();
        if let Err(error) = enable_result {
            if let Err(disable_error) = host.lock().disable_irq() {
                ostd::warn!(
                    "failed to restore disabled xHCI interrupts after enable error: {:?}",
                    disable_error
                );
            }
            return Err(error);
        }
        Ok(Self { host })
    }
}

impl Drop for EnabledHidIrqs<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.host.lock().disable_irq() {
            ostd::warn!("failed to disable xHCI interrupts: {:?}", error);
        }
    }
}

fn process_deferred_hid(host: &Mutex<PollingUsbHidHost>, state: &mut DeferredHidState) -> bool {
    loop {
        let report = {
            let mut host = host.lock();
            match host.poll_report() {
                Ok(Some(report)) => {
                    state.consecutive_failures = 0;
                    report
                }
                Ok(None) => return true,
                Err(error) => {
                    state.consecutive_failures += 1;
                    if state.consecutive_failures < HID_FAILURE_RETIREMENT_THRESHOLD {
                        // Only the keyboard reports its transfer errors up to
                        // here, but the mouse lives in this same task. Ending
                        // the task over one of them takes the other device
                        // down too, and the report queue has already re-armed
                        // the failed transfer, so stay up and let the next
                        // interrupt try again.
                        ostd::warn!(
                            "USB HID transfer failed, retrying ({}/{}): {:?}",
                            state.consecutive_failures,
                            HID_FAILURE_RETIREMENT_THRESHOLD,
                            error,
                        );
                        return true;
                    }
                    ostd::warn!(
                        "USB HID retired after {} consecutive transfer failures: {:?}",
                        state.consecutive_failures,
                        error,
                    );
                    return false;
                }
            }
        };
        match report {
            UsbHidReport::Keyboard(report) => {
                let Some(keyboard) = &mut state.keyboard else {
                    continue;
                };
                let events = keyboard.decoder.decode(report);
                if !events.is_empty() {
                    keyboard.registered.submit_events(&events);
                }
            }
            UsbHidReport::Mouse {
                bytes,
                actual_length,
            } => {
                let Some(mouse) = &mut state.mouse else {
                    continue;
                };
                match mouse.decoder.decode(bytes, actual_length) {
                    Ok(events) if !events.is_empty() => mouse.registered.submit_events(&events),
                    Ok(_) => {}
                    Err(error) => ostd::warn!("invalid USB boot mouse report: {:?}", error),
                }
            }
        }
    }
}

/// Interrupt-driven USB HID boot keyboard and mouse loop.
///
/// The xHCI event ring interrupt (from the DTB `interrupt-parent`/`interrupt`
/// properties) drives HID input: the handler wakes this task, which drains
/// the event ring and emits evdev events. No polling loop runs while the
/// keyboard is idle.
pub(crate) fn run_polling() {
    run_dwc3_hid_worker(0);
}

/// Runs the second firmware-selected DWC3/xHCI HID worker, when present.
pub(crate) fn run_polling_secondary() {
    run_dwc3_hid_worker(1);
}

fn run_dwc3_hid_worker(index: usize) {
    let Some(resources) = DWC3_HOST_RESOURCES.lock()[index].take() else {
        return;
    };
    if prepare_dwc3_host(&resources.mmio).is_err() {
        ostd::warn!("failed to select DWC3 host {} role", index);
        return;
    }
    ostd::info!(
        "Starting DWC3 xHCI host {}: bytes={:#x}, ports={}, irq={}:{}",
        index,
        resources.mmio.size(),
        resources.max_ports,
        resources.interrupt_source.interrupt_parent,
        resources.interrupt_source.arguments[0],
    );
    run_hid_interrupt_driven(index, resources, &HID_HOSTS[index]);
}

fn sleep_timer_ticks(waiter: &Waiter, ticks: usize) {
    for _ in 0..ticks {
        waiter.wait();
    }
}

fn bind_mass_storage_unique(
    index: usize,
    mmio: IoMem,
    dma_window: DmaWindow,
) -> Result<(), UsbKeyboardError> {
    let bulk = UsbBulkDevice::open_mass_storage(mmio, dma_window)?;
    let tag = if index == 0 {
        "dwc3-xhci0"
    } else {
        "dwc3-xhci1"
    };
    match register_usb_bulk_device(tag, bulk) {
        Ok(dev_name) => {
            ostd::info!(
                "DWC3 xHCI host {} bound USB Mass Storage block device /dev/{}",
                index,
                dev_name
            );
            Ok(())
        }
        Err(err) => {
            ostd::warn!(
                "DWC3 xHCI host {} USB Mass Storage SCSI probe failed: {:?}",
                index,
                err
            );
            Err(UsbKeyboardError::Enumeration)
        }
    }
}

fn run_hid_interrupt_driven(
    index: usize,
    resources: HostResources,
    host_slot: &'static Once<Mutex<PollingUsbHidHost>>,
) {
    // Arm the periodic wakeup before discovery. Yielding on an otherwise idle
    // CPU can immediately reselect this worker for the entire discovery window,
    // starving RCU while an empty controller is repeatedly probed.
    let (waiter, waker) = Waiter::new_pair();
    let poll_waker = Arc::downgrade(&waker);

    // Keep a 250 Hz (4 ms) periodic timer wakeup active alongside the platform
    // IRQ callback. On EIC7700 DWC3 (Megrez), a single latched startup IRQ can
    // fire when the PLIC pin is first unmasked while runtime HID transfer
    // completions do not raise the PLIC line; relying on one-way IRQ probing or
    // per-CPU one-shot timers across task migrations can strand HID input.
    timer::register_callback_on_cpu(move || {
        if let Some(waker) = poll_waker.upgrade() {
            waker.wake_up();
        }
    });

    // OSTD's xHCI constructor requires unique ownership of `IoMem`
    // (`mmio.is_unique() == true`). Host 0 moves its unique `IoMem` directly
    // into `PollingUsbHidHost` (keyboard + mouse fast path); secondary DWC3
    // hosts (Host 1) watch `PORTSC.CCS` for attachment and move their unique
    // `IoMem` into `UsbBulkDevice::open_mass_storage` to expose `/dev/usb*`.
    let HostResources {
        mmio,
        dma_window,
        interrupt_source,
        max_ports,
    } = resources;

    if index > 0 {
        let mut mask = xhci_port_connect_mask(&mmio, max_ports);
        if mask == 0 {
            ostd::info!(
                "DWC3 xHCI host {} idle at boot (no port connected); watching {} ports for USB storage hotplug",
                index,
                max_ports
            );
            while mask == 0 {
                sleep_timer_ticks(&waiter, HOTPLUG_POLL_TICKS);
                mask = xhci_port_connect_mask(&mmio, max_ports);
            }
            ostd::info!(
                "DWC3 xHCI host {} hotplug detected (port_mask={:#x}); debouncing",
                index,
                mask
            );
            sleep_timer_ticks(&waiter, HOTPLUG_DEBOUNCE_TICKS);
        } else {
            ostd::info!(
                "DWC3 xHCI host {} port connect mask={:#x}; probing USB Mass Storage",
                index,
                mask
            );
        }

        if let Err(err) = bind_mass_storage_unique(index, mmio, dma_window) {
            ostd::info!(
                "DWC3 xHCI host {}: no USB Mass Storage device attached ({:?})",
                index,
                err
            );
        }
        return;
    }

    let host = match PollingUsbHidHost::open(mmio, dma_window, || waiter.wait()) {
        Ok(host) => Mutex::new(host),
        Err(error) => {
            ostd::warn!("xHCI host {} HID startup failed: {:?}", index, error);
            return;
        }
    };
    let mut state = DeferredHidState::new(host.lock().info());
    host_slot.call_once(|| host);
    let host = host_slot.get().unwrap();

    // Map the xHCI event-ring interrupt while both the PLIC source and the
    // controller IRQ are disabled.
    let irq_line = match IrqLine::alloc() {
        Ok(line) => line,
        Err(_) => {
            ostd::warn!("failed to allocate USB IRQ line");
            return;
        }
    };

    let irq_chip = match arch_irq::IRQ_CHIP.get() {
        Some(chip) => chip,
        None => {
            ostd::warn!("IRQ chip unavailable for USB");
            return;
        }
    };
    let mut mapped_irq = match irq_chip.map_fdt_pin_to_masked(interrupt_source, irq_line) {
        Ok(mapped) => mapped,
        Err(_) => {
            ostd::warn!("failed to map USB interrupt to PLIC");
            return;
        }
    };
    if mapped_irq
        .on_active_and_mask({
            let waker = waker.clone();
            move |_| {
                waker.wake_up();
            }
        })
        .is_err()
    {
        ostd::warn!("failed to register exclusive USB IRQ callback");
        return;
    }

    // Keep this composite guard after `mapped_irq`: its explicit Drop disables
    // controller INTE first and PCI INTx second, before the PLIC mapping drops.
    let _enabled_hid_irqs = match EnabledHidIrqs::new(host) {
        Ok(guard) => guard,
        Err(error) => {
            ostd::warn!("failed to enable xHCI interrupts: {:?}", error);
            return;
        }
    };

    ostd::info!("USB HID interrupt-driven loop started (250 Hz timer fallback active)");

    loop {
        if !process_deferred_hid(host, &mut state) {
            return;
        }
        if mapped_irq.rearm().is_err() {
            ostd::warn!("USB IRQ rearm rejected by mapping state");
            return;
        }
        waiter.wait();
    }
}

#[cfg(ktest)]
mod tests {
    use core::cell::Cell;

    use ostd::prelude::*;

    use super::*;

    const MEGREZ_DMA_RANGES: [u8; 24] = [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // Device 0.
        0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, // CPU 0xc0000000.
        0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, // Size 2 TiB.
    ];

    fn valid_fields() -> ConfigFields<'static> {
        ConfigFields {
            status: Some("okay"),
            is_dwc3: true,
            dr_mode: Some("host"),
            mmio: Some((0x5049_0000, EIC7700_DWC3_MMIO_SIZE)),
            interrupt_parent: Some(7),
            interrupt: Some(86),
            dma_noncoherent: true,
            dma_ranges: Some(&MEGREZ_DMA_RANGES),
        }
    }

    #[ktest]
    fn parses_megrez_noncoherent_dma_window() {
        assert_eq!(
            parse_dma_window(&MEGREZ_DMA_RANGES),
            DmaWindow::new(0, 0xc000_0000, 0x200_0000_0000)
        );
    }

    #[ktest]
    fn validates_selected_megrez_host_controller() {
        let config = validate_config(valid_fields()).unwrap();

        assert_eq!(config.mmio_range, 0x5049_0000..0x504a_0000);
        assert_eq!(config.interrupt_parent, 7);
        assert_eq!(config.interrupt, 86);
        assert_eq!(
            config.dma_window,
            DmaWindow::new(0x8000_0000, 0x8000_0000, 0x4_0000_0000).unwrap()
        );
    }

    #[ktest]
    fn rejects_disabled_device_mode_and_implicit_coherency() {
        let mut fields = valid_fields();
        fields.status = Some("disabled");
        assert_eq!(validate_config(fields), Err(ConfigError::Disabled));

        fields = valid_fields();
        fields.dr_mode = Some("peripheral");
        assert_eq!(validate_config(fields), Err(ConfigError::NotHost));

        fields = valid_fields();
        fields.dma_noncoherent = false;
        assert_eq!(validate_config(fields), Err(ConfigError::CoherentDma));
    }

    #[ktest]
    fn rejects_unsupported_controller_and_invalid_interrupts() {
        let mut fields = valid_fields();
        fields.is_dwc3 = false;
        assert_eq!(
            validate_config(fields),
            Err(ConfigError::UnsupportedCompatible)
        );

        fields = valid_fields();
        fields.interrupt_parent = Some(0);
        assert_eq!(validate_config(fields), Err(ConfigError::InvalidInterrupt));

        fields = valid_fields();
        fields.interrupt = None;
        assert_eq!(validate_config(fields), Err(ConfigError::InvalidInterrupt));
    }

    #[ktest]
    fn rejects_malformed_or_overflowing_ranges() {
        assert_eq!(parse_dma_window(&MEGREZ_DMA_RANGES[..20]), None);

        let mut overflowing = MEGREZ_DMA_RANGES;
        overflowing[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
        assert_eq!(parse_dma_window(&overflowing), None);

        let mut fields = valid_fields();
        fields.mmio = Some((usize::MAX - 0x7fff, EIC7700_DWC3_MMIO_SIZE));
        assert_eq!(validate_config(fields), Err(ConfigError::InvalidMmio));
    }

    #[ktest]
    fn resolves_only_the_explicitly_selected_controller() {
        let calls = Cell::new(0);
        let selected = resolve_selected(Some("/soc/usb1/dwc3"), |path| {
            calls.set(calls.get() + 1);
            (path == "/soc/usb1/dwc3").then_some(0x5049_0000)
        });

        assert_eq!(selected, Some(0x5049_0000));
        assert_eq!(calls.get(), 1);
        assert_eq!(resolve_selected(None, |_| Some(0x5048_0000)), None);
        assert_eq!(resolve_selected(Some(""), |_| Some(0x5048_0000)), None);
    }

    #[ktest]
    fn parses_one_or_two_explicit_host_selectors() {
        assert_eq!(
            selected_host_paths(b"/soc/usb0/dwc3\0"),
            Some([Some("/soc/usb0/dwc3"), None])
        );
        assert_eq!(
            selected_host_paths(b"/soc/usb0/dwc3\0/soc/usb1/dwc3\0"),
            Some([Some("/soc/usb0/dwc3"), Some("/soc/usb1/dwc3")])
        );
        assert_eq!(selected_host_paths(b""), None);
        assert_eq!(selected_host_paths(b"/soc/usb0/dwc3"), None);
        assert_eq!(selected_host_paths(b"/soc/usb0/dwc3\0\0"), None);
        assert_eq!(
            selected_host_paths(b"/soc/usb0/dwc3\0/soc/usb1/dwc3\0/third\0"),
            None
        );
    }

    #[ktest]
    fn selects_dwc3_host_role_without_changing_other_controls() {
        let firmware_device_mode = 0x0019_2004;

        assert_eq!(dwc3_host_gctl(firmware_device_mode), 0x0019_1004);
        assert_eq!(
            dwc3_host_gctl(firmware_device_mode) & !DWC3_GCTL_PRTCAPDIR_MASK,
            firmware_device_mode & !DWC3_GCTL_PRTCAPDIR_MASK
        );
    }

    #[ktest]
    fn usb_keyboard_and_mouse_are_registered_before_the_first_report() {
        component::init_all(
            component::InitStage::Bootstrap,
            component::parse_metadata!(),
        )
        .unwrap();
        let before = aster_input::count_devices();
        let state = DeferredHidState::new(UsbHidInfo {
            keyboard: Some(UsbDeviceInfo {
                vendor_id: 0x0627,
                product_id: 0x0001,
            }),
            mouse: Some(UsbDeviceInfo {
                vendor_id: 0x0627,
                product_id: 0x0002,
            }),
            mouse_layout: None,
        });

        assert_eq!(aster_input::count_devices(), before + 2);
        assert_eq!(
            state
                .keyboard
                .as_ref()
                .unwrap()
                .registered
                .device()
                .id()
                .bustype(),
            aster_input::input_dev::InputId::BUS_USB
        );
        assert_eq!(
            state
                .mouse
                .as_ref()
                .unwrap()
                .registered
                .device()
                .id()
                .bustype(),
            aster_input::input_dev::InputId::BUS_USB
        );
        drop(state);
        assert_eq!(aster_input::count_devices(), before);
    }

    #[ktest]
    fn computes_xhci_portsc_offsets_from_op_base() {
        // EIC7700 DWC3 xHCI uses CAPLENGTH = 0x20, PORTSC[0] at op_base + 0x400.
        assert_eq!(xhci_portsc_offset(0x20, 0), 0x420);
        assert_eq!(xhci_portsc_offset(0x20, 1), 0x430);
        assert_eq!(xhci_portsc_offset(0x20, 3), 0x450);
    }
}

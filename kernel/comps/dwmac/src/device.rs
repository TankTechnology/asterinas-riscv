// SPDX-License-Identifier: MPL-2.0

//! Asterinas network-device adapter for the selected EIC7700 GMAC.

extern crate alloc;

use alloc::{string::ToString, sync::Arc};
use core::{fmt, hint::spin_loop, time::Duration};

use aster_bigtcp::{
    device::{AnyNetworkDevice, Checksum, DeviceCapabilities, EthernetAddress, Medium, NetError},
    packet::{FreshTxPacket, LinkLayer, RxPacket, TxPacket},
};
use aster_softirq::BottomHalfDisabled;
use ostd::{
    arch::irq::{DeferredMappedIrqLine, IRQ_CHIP},
    irq::IrqLine,
    mm::VmWriter,
    sync::SpinLock,
    timer::Jiffies,
};

use crate::{
    arch::{MegrezPlatform, PlatformError, SelectedPortInfo, dma_write_barrier},
    descriptor::DescriptorError,
    diagnostics::{MtlRxLossDiagnostics, RxDescriptorDrop, RxDiagnostics, TxDiagnostics},
    poll::{PollEndAction, RxPollBudget},
    queue::{DmaQueue, POLL_BUDGET, QUEUE_SIZE, QueueAddresses, QueueError},
    regs::{
        DMA_CHANNEL0_CONTROL, DMA_CHANNEL0_INTERRUPT_ENABLE, DMA_CHANNEL0_RX_CONTROL,
        DMA_CHANNEL0_RX_DESCRIPTOR_LIST, DMA_CHANNEL0_RX_DESCRIPTOR_LIST_HIGH,
        DMA_CHANNEL0_RX_RING_LENGTH, DMA_CHANNEL0_RX_TAIL_POINTER, DMA_CHANNEL0_STATUS,
        DMA_CHANNEL0_TX_CONTROL, DMA_CHANNEL0_TX_DESCRIPTOR_LIST,
        DMA_CHANNEL0_TX_DESCRIPTOR_LIST_HIGH, DMA_CHANNEL0_TX_RING_LENGTH,
        DMA_CHANNEL0_TX_TAIL_POINTER, DMA_DEBUG_STATUS0, DMA_MODE, DMA_SYSTEM_BUS_MODE,
        MAC_ADDRESS0_HIGH, MAC_ADDRESS0_LOW, MAC_CONFIGURATION, MAC_DEBUG, MAC_HW_FEATURE0,
        MAC_HW_FEATURE0_RXCOE, MAC_HW_FEATURE0_TXCOESEL, MAC_HW_FEATURE1, MAC_INTERRUPT_ENABLE,
        MAC_PACKET_FILTER, MAC_QUEUE0_TX_FLOW_CONTROL, MAC_RX_FLOW_CONTROL, MAC_RX_QUEUE_CONTROL0,
        MTL_QUEUE0_INTERRUPT_CONTROL_STATUS, MTL_RX_QUEUE0_DEBUG,
        MTL_RX_QUEUE0_MISSED_PACKET_OVERFLOW_COUNTER, MTL_RX_QUEUE0_OPERATION_MODE,
        MTL_TX_QUEUE0_OPERATION_MODE, configure_flow_control, configure_queue_zero,
        decode_flow_control_debug, decode_mtl_rx_loss, dma_interrupt_enable,
        dma_status_needs_rx_resume, dma_system_bus_mode_for_feature, encode_ring_length,
        encode_rx_buffer_size, mac_tx_flow_control_busy, validate_flow_control_readback,
        validate_rx_fifo_readback,
    },
};

const DEVICE_NAME: &str = "eic7700-rj45";
const DMA_SOFTWARE_RESET: u32 = 1;
const DMA_TX_PBL_32: u32 = 32 << 16;
const DMA_TX_OPERATE_ON_SECOND_PACKET: u32 = 1 << 4;
const DMA_TX_START: u32 = 1;
const DMA_RX_PBL_32: u32 = 32 << 16;
const DMA_RX_START: u32 = 1;
const DMA_STATUS_FATAL_BUS: u32 = 1 << 12;
const DMA_STATUS_KNOWN: u32 = 0x003f_fdc7;
const MAC_CONFIG_IPC: u32 = 1 << 27;
const MAC_CONFIG_DUPLEX: u32 = 1 << 13;
const MAC_CONFIG_FAST_ETHERNET: u32 = 1 << 14;
const MAC_CONFIG_PORT_SELECT: u32 = 1 << 15;
const MAC_CONFIG_TX_ENABLE: u32 = 1 << 1;
const MAC_CONFIG_RX_ENABLE: u32 = 1;
const MAC_ADDRESS_ENABLE: u32 = 1 << 31;
const RX_DIAGNOSTIC_PREFIX_LEN: usize = 94;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DeviceError {
    Dma(QueueError),
    Irq,
    Platform(PlatformError),
    RegisterEncoding,
    RegisterReadback,
    ResetTimeout,
    TxFlowControlBusyTimeout,
}

impl From<PlatformError> for DeviceError {
    fn from(error: PlatformError) -> Self {
        Self::Platform(error)
    }
}

impl From<QueueError> for DeviceError {
    fn from(error: QueueError) -> Self {
        Self::Dma(error)
    }
}

pub(super) fn register(mut platform: MegrezPlatform) -> Result<(), DeviceError> {
    let selected = platform.select_linked()?;
    let queue = DmaQueue::new()?;
    stop_both_controllers(&platform)?;
    reset_dma(&platform, selected.alias_index)?;
    let (tx_coe, rx_coe, mac_feature0) =
        configure_selected(&platform, selected, queue.addresses())?;

    let irq_line = IrqLine::alloc().map_err(|_| DeviceError::Irq)?;
    let irq_chip = IRQ_CHIP.get().ok_or(DeviceError::Irq)?;
    let mut irq = irq_chip
        .map_fdt_pin_to_masked(selected.interrupt_source, irq_line)
        .map_err(|_| DeviceError::Irq)?;
    irq.on_active_and_mask(|_| {
        aster_network::raise_receive_softirq();
        aster_network::raise_send_softirq();
    })
    .map_err(|_| DeviceError::Irq)?;

    let device = DwmacDevice {
        platform,
        selected,
        queue,
        irq,
        rx_poll: RxPollBudget::default(),
        rx_diagnostics: RxDiagnostics::default(),
        mtl_rx_loss: MtlRxLossDiagnostics::default(),
        tx_diagnostics: TxDiagnostics::default(),
        tx_stall: TxStallWatch::new(),
        tx_coe,
        rx_coe,
        fatal: false,
        capabilities: ethernet_capabilities(tx_coe, rx_coe),
    };
    device.log_hardware_state("started");
    let interrupt_enable = dma_interrupt_enable(selected.version);
    device.write(DMA_CHANNEL0_INTERRUPT_ENABLE.offset(), interrupt_enable)?;
    ostd::info!(
        "ASTERINAS_GMAC_SELECTED key={} alias={} version={:#04x} feature0={:#010x} tx_coe={} rx_coe={} interrupt_enable={:#010x} speed={}Mbps duplex={} mac={:02x?}",
        DEVICE_NAME,
        selected.alias_index,
        selected.version,
        mac_feature0,
        tx_coe,
        rx_coe,
        interrupt_enable,
        selected.link_state.speed_mbps(),
        selected.link_state.is_full_duplex(),
        selected.mac_address,
    );
    let device = Arc::new(SpinLock::<_, BottomHalfDisabled>::new(device));
    aster_network::register_device_with_link(DEVICE_NAME.to_string(), true, device.clone());
    device.lock().irq.rearm().map_err(|_| DeviceError::Irq)?;
    ostd::notice!(
        "ASTERINAS_GMAC_READY key={} alias={} version={:#04x} speed={}Mbps duplex={} mac={:02x?}",
        DEVICE_NAME,
        selected.alias_index,
        selected.version,
        selected.link_state.speed_mbps(),
        selected.link_state.is_full_duplex(),
        selected.mac_address,
    );
    Ok(())
}

fn stop_both_controllers(platform: &MegrezPlatform) -> Result<(), DeviceError> {
    for alias in [0, 1] {
        platform.write_gmac(alias, DMA_CHANNEL0_INTERRUPT_ENABLE.offset() as usize, 0)?;
        let tx = platform.read_gmac(alias, DMA_CHANNEL0_TX_CONTROL.offset() as usize)?;
        platform.write_gmac(
            alias,
            DMA_CHANNEL0_TX_CONTROL.offset() as usize,
            tx & !DMA_TX_START,
        )?;
        let rx = platform.read_gmac(alias, DMA_CHANNEL0_RX_CONTROL.offset() as usize)?;
        platform.write_gmac(
            alias,
            DMA_CHANNEL0_RX_CONTROL.offset() as usize,
            rx & !DMA_RX_START,
        )?;
        let mac = platform.read_gmac(alias, MAC_CONFIGURATION.offset() as usize)?;
        platform.write_gmac(
            alias,
            MAC_CONFIGURATION.offset() as usize,
            mac & !(MAC_CONFIG_TX_ENABLE | MAC_CONFIG_RX_ENABLE),
        )?;
    }
    Ok(())
}

fn reset_dma(platform: &MegrezPlatform, alias: u8) -> Result<(), DeviceError> {
    let mode = platform.read_gmac(alias, DMA_MODE.offset() as usize)?;
    platform.write_gmac(alias, DMA_MODE.offset() as usize, mode | DMA_SOFTWARE_RESET)?;
    let deadline = aster_time::read_monotonic_time()
        .checked_add(Duration::from_secs(1))
        .ok_or(DeviceError::ResetTimeout)?;
    loop {
        if platform.read_gmac(alias, DMA_MODE.offset() as usize)? & DMA_SOFTWARE_RESET == 0 {
            return Ok(());
        }
        if aster_time::read_monotonic_time() >= deadline {
            return Err(DeviceError::ResetTimeout);
        }
        spin_loop();
    }
}

fn configure_selected(
    platform: &MegrezPlatform,
    selected: SelectedPortInfo,
    addresses: QueueAddresses,
) -> Result<(bool, bool, u32), DeviceError> {
    let alias = selected.alias_index;
    let read = |offset: u32| platform.read_gmac(alias, offset as usize);
    let write = |offset: u32, value| platform.write_gmac(alias, offset as usize, value);
    let split = |address: usize| (address as u32, (address as u64 >> 32) as u32);
    let (tx_low, tx_high) = split(addresses.tx_ring);
    let (rx_low, rx_high) = split(addresses.rx_ring);
    let mac_feature0 = read(MAC_HW_FEATURE0.offset())?;
    let tx_coe = mac_feature0 & MAC_HW_FEATURE0_TXCOESEL != 0;
    let rx_coe = mac_feature0 & MAC_HW_FEATURE0_RXCOE != 0;
    let mac_feature1 = read(MAC_HW_FEATURE1.offset())?;
    let queue_zero = configure_queue_zero(
        mac_feature1,
        read(MTL_TX_QUEUE0_OPERATION_MODE.offset())?,
        read(MTL_RX_QUEUE0_OPERATION_MODE.offset())?,
        read(MAC_RX_QUEUE_CONTROL0.offset())?,
    )
    .map_err(|_| DeviceError::RegisterEncoding)?;
    let system_bus_mode = dma_system_bus_mode_for_feature(mac_feature1, tx_high, rx_high);
    write(DMA_SYSTEM_BUS_MODE.offset(), system_bus_mode)?;
    write(DMA_CHANNEL0_CONTROL.offset(), 0)?;
    write(DMA_CHANNEL0_TX_DESCRIPTOR_LIST_HIGH.offset(), tx_high)?;
    write(DMA_CHANNEL0_TX_DESCRIPTOR_LIST.offset(), tx_low)?;
    write(DMA_CHANNEL0_RX_DESCRIPTOR_LIST_HIGH.offset(), rx_high)?;
    write(DMA_CHANNEL0_RX_DESCRIPTOR_LIST.offset(), rx_low)?;
    let ring_length = encode_ring_length(QUEUE_SIZE).map_err(|_| DeviceError::RegisterEncoding)?;
    write(DMA_CHANNEL0_TX_RING_LENGTH.offset(), ring_length)?;
    write(DMA_CHANNEL0_RX_RING_LENGTH.offset(), ring_length)?;
    dma_write_barrier();
    write(
        DMA_CHANNEL0_TX_TAIL_POINTER.offset(),
        addresses.initial_tx_tail as u32,
    )?;
    write(
        DMA_CHANNEL0_RX_TAIL_POINTER.offset(),
        addresses.initial_rx_tail as u32,
    )?;
    let rx_buffer = encode_rx_buffer_size(crate::queue::BUFFER_SIZE)
        .map_err(|_| DeviceError::RegisterEncoding)?;
    write(
        DMA_CHANNEL0_TX_CONTROL.offset(),
        DMA_TX_PBL_32 | DMA_TX_OPERATE_ON_SECOND_PACKET,
    )?;
    write(DMA_CHANNEL0_RX_CONTROL.offset(), DMA_RX_PBL_32 | rx_buffer)?;
    write(
        MTL_TX_QUEUE0_OPERATION_MODE.offset(),
        queue_zero.mtl_tx_operation_mode,
    )?;
    let flow_disabled = configure_flow_control(queue_zero.mtl_rx_operation_mode, false, false)
        .map_err(|_| DeviceError::RegisterEncoding)?;
    write(
        MTL_RX_QUEUE0_OPERATION_MODE.offset(),
        flow_disabled.mtl_rx_operation_mode,
    )?;
    let actual_mtl_rx = read(MTL_RX_QUEUE0_OPERATION_MODE.offset())?;
    validate_rx_fifo_readback(mac_feature1, actual_mtl_rx)
        .map_err(|_| DeviceError::RegisterReadback)?;
    let flow_control = configure_flow_control(
        actual_mtl_rx,
        selected.link_state.tx_pause(),
        selected.link_state.rx_pause(),
    )
    .map_err(|_| DeviceError::RegisterEncoding)?;
    write(
        MTL_RX_QUEUE0_OPERATION_MODE.offset(),
        flow_control.mtl_rx_operation_mode,
    )?;
    write(
        MAC_RX_QUEUE_CONTROL0.offset(),
        queue_zero.mac_rx_queue_control0,
    )?;
    let mac_low = u32::from_le_bytes([
        selected.mac_address[0],
        selected.mac_address[1],
        selected.mac_address[2],
        selected.mac_address[3],
    ]);
    let mac_high = u32::from(selected.mac_address[4])
        | (u32::from(selected.mac_address[5]) << 8)
        | MAC_ADDRESS_ENABLE;
    write(MAC_ADDRESS0_HIGH.offset(), mac_high)?;
    write(MAC_ADDRESS0_LOW.offset(), mac_low)?;
    write(MAC_PACKET_FILTER.offset(), 0)?;
    wait_for_tx_flow_control_idle(platform, alias)?;
    write(
        MAC_QUEUE0_TX_FLOW_CONTROL.offset(),
        flow_control.mac_tx_flow_control_queue0,
    )?;
    write(
        MAC_RX_FLOW_CONTROL.offset(),
        flow_control.mac_rx_flow_control,
    )?;
    let actual_mtl_rx = read(MTL_RX_QUEUE0_OPERATION_MODE.offset())?;
    let actual_mac_tx = read(MAC_QUEUE0_TX_FLOW_CONTROL.offset())?;
    let actual_mac_rx = read(MAC_RX_FLOW_CONTROL.offset())?;
    validate_flow_control_readback(flow_control, actual_mtl_rx, actual_mac_tx, actual_mac_rx)
        .map_err(|_| DeviceError::RegisterReadback)?;
    ostd::info!(
        "configured GMAC{} queue zero: feature1={:#010x} system_bus={:#010x} tx_ring={:#018x} rx_ring={:#018x} mac_rxq={:#010x} mtl_tx={:#010x} mtl_rx={:#010x}",
        alias,
        mac_feature1,
        system_bus_mode,
        addresses.tx_ring,
        addresses.rx_ring,
        queue_zero.mac_rx_queue_control0,
        queue_zero.mtl_tx_operation_mode,
        flow_control.mtl_rx_operation_mode,
    );
    ostd::info!(
        "ASTERINAS_GMAC_FLOW_CONTROL tx_pause={} rx_pause={} rx_fifo_bytes={} mac_tx={:#010x} mac_rx={:#010x} mtl_rx={:#010x} actual_mac_tx={:#010x} actual_mac_rx={:#010x} actual_mtl_rx={:#010x}",
        selected.link_state.tx_pause(),
        selected.link_state.rx_pause(),
        flow_control.rx_fifo_bytes,
        flow_control.mac_tx_flow_control_queue0,
        flow_control.mac_rx_flow_control,
        flow_control.mtl_rx_operation_mode,
        actual_mac_tx,
        actual_mac_rx,
        actual_mtl_rx,
    );
    ostd::info!(
        "ASTERINAS_GMAC_DMA_CONTRACT version={:#04x} ring_paddr={:#018x} ring_daddr={:#018x} ring_cpu_alias={:#018x?} tx_ring={:#018x} rx_ring={:#018x} tx_tail={:#018x} rx_tail={:#018x}",
        selected.version,
        addresses.ring_paddr,
        addresses.ring_daddr,
        addresses.ring_cpu_alias,
        addresses.tx_ring,
        addresses.rx_ring,
        addresses.initial_tx_tail,
        addresses.initial_rx_tail,
    );
    write(MAC_INTERRUPT_ENABLE.offset(), 0)?;
    write(DMA_CHANNEL0_STATUS.offset(), DMA_STATUS_KNOWN)?;
    write(
        DMA_CHANNEL0_TX_CONTROL.offset(),
        DMA_TX_PBL_32 | DMA_TX_OPERATE_ON_SECOND_PACKET | DMA_TX_START,
    )?;
    write(
        DMA_CHANNEL0_RX_CONTROL.offset(),
        DMA_RX_PBL_32 | rx_buffer | DMA_RX_START,
    )?;
    let ipc_bit = if rx_coe { MAC_CONFIG_IPC } else { 0 };
    write(
        MAC_CONFIGURATION.offset(),
        mac_configuration(selected) | ipc_bit | MAC_CONFIG_TX_ENABLE | MAC_CONFIG_RX_ENABLE,
    )
    .map_err(DeviceError::Platform)?;
    Ok((tx_coe, rx_coe, mac_feature0))
}

fn wait_for_tx_flow_control_idle(platform: &MegrezPlatform, alias: u8) -> Result<(), DeviceError> {
    let deadline = aster_time::read_monotonic_time()
        .checked_add(Duration::from_millis(10))
        .ok_or(DeviceError::TxFlowControlBusyTimeout)?;
    loop {
        let register = platform.read_gmac(alias, MAC_QUEUE0_TX_FLOW_CONTROL.offset() as usize)?;
        if !mac_tx_flow_control_busy(register) {
            return Ok(());
        }
        if aster_time::read_monotonic_time() >= deadline {
            return Err(DeviceError::TxFlowControlBusyTimeout);
        }
        spin_loop();
    }
}

fn mac_configuration(selected: SelectedPortInfo) -> u32 {
    let duplex = if selected.link_state.is_full_duplex() {
        MAC_CONFIG_DUPLEX
    } else {
        0
    };
    let speed = match selected.link_state.speed_mbps() {
        1000 => 0,
        100 => MAC_CONFIG_PORT_SELECT | MAC_CONFIG_FAST_ETHERNET,
        10 => MAC_CONFIG_PORT_SELECT,
        _ => 0,
    };
    duplex | speed
}

fn ethernet_capabilities(tx_coe: bool, rx_coe: bool) -> DeviceCapabilities {
    let mut capabilities = DeviceCapabilities::default();
    capabilities.medium = Medium::Ethernet;
    capabilities.max_transmission_unit = 1514;
    capabilities.max_burst_size = None;
    let offload_mode = match (tx_coe, rx_coe) {
        (true, true) => Checksum::None,
        (true, false) => Checksum::Rx,
        (false, true) => Checksum::Tx,
        (false, false) => Checksum::Both,
    };
    capabilities.checksum.ipv4 = offload_mode;
    capabilities.checksum.icmpv4 = Checksum::Both;
    capabilities.checksum.tcp = offload_mode;
    capabilities.checksum.udp = offload_mode;
    capabilities
}

/// Watches for a transmit path that has stopped making progress.
///
/// The receive interrupt is masked on every activation and only re-armed when a
/// poll ends with no receive work left, so a stall that happens while receives
/// are busy leaves the line masked with nothing scheduled to unmask it. That
/// shows up as a ring full of descriptors the hardware never completes: `send`
/// reports Busy, the stack stops handing packets to the device, and the board
/// looks offline while received traffic keeps arriving.
///
/// Nothing else observes that state today, so it is recorded here and the line
/// is re-armed, which is enough to resume a stalled ring.
struct TxStallWatch {
    last_reclaimed: u64,
    since: Option<Jiffies>,
    attempts: u32,
}

impl TxStallWatch {
    /// How long the ring may hold unreclaimed descriptors without progress
    /// before it counts as a stall. `Jiffies` runs at 1000 Hz, so this is 2 s.
    const STALL_JIFFIES: u64 = 2_000;

    /// How many times one stall episode may try to kick the ring. Re-arming
    /// schedules another poll, which lands back here, so an unbounded number of
    /// attempts would spin; after this many the episode is left to the network
    /// watchdog and to the report it already emitted.
    const MAX_ATTEMPTS: u32 = 4;

    const fn new() -> Self {
        Self {
            last_reclaimed: 0,
            since: None,
            attempts: 0,
        }
    }
}

struct DwmacDevice {
    platform: MegrezPlatform,
    selected: SelectedPortInfo,
    queue: DmaQueue,
    irq: DeferredMappedIrqLine,
    rx_poll: RxPollBudget,
    rx_diagnostics: RxDiagnostics,
    mtl_rx_loss: MtlRxLossDiagnostics,
    tx_diagnostics: TxDiagnostics,
    tx_stall: TxStallWatch,
    tx_coe: bool,
    rx_coe: bool,
    fatal: bool,
    capabilities: DeviceCapabilities,
}

impl DwmacDevice {
    fn read(&self, offset: u32) -> Result<u32, DeviceError> {
        self.platform
            .read_gmac(self.selected.alias_index, offset as usize)
            .map_err(DeviceError::Platform)
    }

    fn write(&self, offset: u32, value: u32) -> Result<(), DeviceError> {
        self.platform
            .write_gmac(self.selected.alias_index, offset as usize, value)
            .map_err(DeviceError::Platform)
    }

    /// Dumps the MAC/MTL/DMA state machines for datapath debugging.
    ///
    /// This fires on every RX progress report, so it is debug-level: the board
    /// boots with `loglevel=info`, which keeps a demo console quiet without
    /// losing the snapshot when the link is actually being diagnosed
    /// (`loglevel=debug`).
    fn log_hardware_state(&self, stage: &str) {
        let registers = (
            self.read(MAC_DEBUG.offset()),
            self.read(MTL_RX_QUEUE0_DEBUG.offset()),
            self.read(DMA_DEBUG_STATUS0.offset()),
            self.read(MTL_QUEUE0_INTERRUPT_CONTROL_STATUS.offset()),
        );
        let (Ok(mac_debug), Ok(mtl_rx_debug), Ok(dma_debug), Ok(mtl_queue_interrupt)) = registers
        else {
            ostd::debug!("ASTERINAS_GMAC_HW_STATE stage={} read_failure=true", stage);
            return;
        };
        let state =
            decode_flow_control_debug(mac_debug, mtl_rx_debug, dma_debug, mtl_queue_interrupt);
        ostd::debug!(
            "ASTERINAS_GMAC_HW_STATE stage={} mac_debug={:#010x} mtl_rx_debug={:#010x} dma_debug={:#010x} mtl_irq={:#010x} mac_tx_state={} mac_tx_active={} mac_rx_fifo_state={} mac_rx_active={} mtl_rx_packets={} mtl_rx_fill={} mtl_rx_read_state={} mtl_rx_write_active={} dma_tx_state={} dma_rx_state={} mtl_rx_overflow={}",
            stage,
            mac_debug,
            mtl_rx_debug,
            dma_debug,
            mtl_queue_interrupt,
            state.mac_tx_controller_state,
            state.mac_tx_engine_active,
            state.mac_rx_fifo_state,
            state.mac_rx_engine_active,
            state.mtl_rx_queued_packets,
            state.mtl_rx_fill_level,
            state.mtl_rx_read_state,
            state.mtl_rx_write_active,
            state.dma_tx_state,
            state.dma_rx_state,
            state.mtl_rx_overflow,
        );
    }

    fn service_status(&mut self) -> u32 {
        let Ok(status) = self.read(DMA_CHANNEL0_STATUS.offset()) else {
            self.fatal = true;
            return u32::MAX;
        };
        let needs_rx_resume = dma_status_needs_rx_resume(status);
        if needs_rx_resume {
            self.rx_poll.record_rx_buffer_unavailable();
        }
        if status & DMA_STATUS_FATAL_BUS != 0 {
            self.fatal = true;
        }
        if self
            .write(DMA_CHANNEL0_STATUS.offset(), status & DMA_STATUS_KNOWN)
            .is_err()
        {
            self.fatal = true;
            return status;
        }
        if needs_rx_resume && {
            dma_write_barrier();
            self.write(
                DMA_CHANNEL0_RX_TAIL_POINTER.offset(),
                self.queue.rx_resume_tail() as u32,
            )
            .is_err()
        } {
            self.fatal = true;
        }
        status
    }

    fn record_received_frame(&mut self, packet: &RxPacket<LinkLayer>) {
        if !self.rx_diagnostics.can_sample_frame() {
            return;
        }

        let mut prefix = [0u8; RX_DIAGNOSTIC_PREFIX_LEN];
        let mut payload = packet.reader();
        let prefix_len = payload.remain().min(prefix.len());
        payload.limit(prefix_len);
        let copied = payload.read(&mut VmWriter::from(&mut prefix[..prefix_len]));
        debug_assert_eq!(copied, prefix_len);
        self.rx_diagnostics
            .record_frame(&prefix[..copied], self.selected.mac_address);
    }

    fn record_receive_error(&mut self, error: QueueError) {
        let drop = match error {
            QueueError::Descriptor(DescriptorError::FragmentedFrame) => {
                RxDescriptorDrop::Fragmented
            }
            QueueError::Descriptor(DescriptorError::FrameTooLong) => RxDescriptorDrop::FrameTooLong,
            QueueError::Descriptor(DescriptorError::ReceiveError) => RxDescriptorDrop::ReceiveError,
            _ => RxDescriptorDrop::Other,
        };
        self.rx_diagnostics.record_descriptor_drop(drop);
    }
    /// Records transmit progress and recovers a ring that stopped moving.
    ///
    /// Called once per poll cycle, which is also where the line is re-armed for
    /// the next receive interrupt, so a stall is noticed on the same path that
    /// can fix it.
    fn watch_tx_progress(&mut self) {
        if self.queue.reclaim_tx(POLL_BUDGET).is_err() {
            self.fatal = true;
            return;
        }
        let progress = self.queue.progress();
        let now = Jiffies::elapsed();

        if progress.tx_reclaimed != self.tx_stall.last_reclaimed {
            self.tx_stall.last_reclaimed = progress.tx_reclaimed;
            self.tx_stall.since = None;
            self.tx_stall.attempts = 0;
            return;
        }
        if progress.tx_outstanding == 0 {
            self.tx_stall.since = None;
            self.tx_stall.attempts = 0;
            return;
        }

        let since = *self.tx_stall.since.get_or_insert(now);
        if now.as_u64().saturating_sub(since.as_u64()) < TxStallWatch::STALL_JIFFIES {
            return;
        }
        if self.tx_stall.attempts >= TxStallWatch::MAX_ATTEMPTS {
            return;
        }
        if self.tx_stall.attempts == 0 {
            let dma_status = self.read(DMA_CHANNEL0_STATUS.offset()).unwrap_or(u32::MAX);
            ostd::warn!(
                "ASTERINAS_GMAC_TX_STALL submitted={} reclaimed={} outstanding={} dma_status={:#010x} fatal={}",
                progress.tx_submitted,
                progress.tx_reclaimed,
                progress.tx_outstanding,
                dma_status,
                self.fatal,
            );
        }
        // Re-arming is the recovery that matches the state above: if the line
        // was left masked, the next receive interrupt schedules the poll that
        // reclaims the ring.
        self.tx_stall.attempts += 1;
        if self.irq.rearm().is_err() {
            self.fatal = true;
        }
        aster_network::raise_send_softirq();
    }
}

impl AnyNetworkDevice for DwmacDevice {
    fn mac_addr(&self) -> EthernetAddress {
        EthernetAddress(self.selected.mac_address)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.capabilities.clone()
    }

    fn can_receive(&self) -> bool {
        !self.fatal && self.rx_poll.can_receive() && self.queue.can_receive()
    }

    fn can_send(&self) -> bool {
        !self.fatal && self.queue.can_send()
    }

    fn receive(&mut self) -> Result<RxPacket<LinkLayer>, NetError> {
        let packet = self.queue.receive(self.rx_coe);
        if let Some(tail) = self.queue.take_rx_tail() {
            dma_write_barrier();
            if self
                .write(DMA_CHANNEL0_RX_TAIL_POINTER.offset(), tail as u32)
                .is_err()
            {
                self.fatal = true;
                return Err(NetError::NotReady);
            }
        }
        match packet {
            Ok(buffer) => {
                self.rx_poll.record_received();
                if ostd::log::max_level() >= ostd::log::LevelFilter::Debug {
                    self.record_received_frame(&buffer);
                }
                Ok(buffer)
            }
            Err(QueueError::Allocation) => Err(NetError::NoMemory),
            Err(QueueError::NotReady) => Err(NetError::NotReady),
            Err(error) => {
                self.record_receive_error(error);
                self.service_status();
                Err(NetError::NotReady)
            }
        }
    }

    fn send(&mut self, packet: TxPacket<LinkLayer>) -> Result<(), NetError> {
        if ostd::log::max_level() >= ostd::log::LevelFilter::Debug {
            let mut prefix = [0u8; RX_DIAGNOSTIC_PREFIX_LEN];
            let mut payload = packet.reader();
            let prefix_len = payload.remain().min(prefix.len());
            payload.limit(prefix_len);
            let copied = payload.read(&mut VmWriter::from(&mut prefix[..prefix_len]));
            if self.tx_diagnostics.record_frame(&prefix[..copied]) {
                ostd::debug!("ASTERINAS_GMAC_TX stage=tcp-data-submitted");
            }
        }
        let tail = match self.queue.send(packet, self.tx_coe) {
            Ok(tail) => tail,
            Err(QueueError::Allocation) => return Err(NetError::NoMemory),
            Err(QueueError::Full) => return Err(NetError::Busy),
            Err(_) => return Err(NetError::NotReady),
        };
        dma_write_barrier();
        self.write(DMA_CHANNEL0_TX_TAIL_POINTER.offset(), tail as u32)
            .map_err(|_| NetError::NotReady)
    }

    fn alloc_tx_buffer(payload_len: usize) -> Result<FreshTxPacket, ostd::Error> {
        crate::queue::alloc_tx_buffer(payload_len)
    }

    fn free_processed_tx_buffers(&mut self) {
        if self.queue.reclaim_tx(POLL_BUDGET).is_err() {
            self.fatal = true;
        }
    }

    fn notify_poll_end(&mut self) {
        self.watch_tx_progress();
        let dma_status = self.service_status();
        let more_rx = !self.fatal && self.queue.can_receive();
        match self.rx_poll.finish(self.fatal, more_rx) {
            PollEndAction::Rearm => {
                if self.irq.rearm().is_err() {
                    self.fatal = true;
                } else if let Some(stats) = self.rx_poll.record_rearmed() {
                    ostd::debug!(
                        "ASTERINAS_GMAC_RX_POLL received={} budget_exhaustions={} reschedules={} plic_rearms={} rx_buffer_unavailable={}",
                        stats.received,
                        stats.budget_exhaustions,
                        stats.reschedules,
                        stats.plic_rearms,
                        stats.rx_buffer_unavailable,
                    );
                }
            }
            PollEndAction::Reschedule => {
                aster_network::raise_send_softirq();
                aster_network::raise_receive_softirq();
            }
            PollEndAction::Stop => {}
        }
        if let Some(rx) = self.rx_poll.take_progress_report() {
            if ostd::log::max_level() >= ostd::log::LevelFilter::Debug {
                self.log_hardware_state("rx-progress");
                match self.read(MTL_RX_QUEUE0_MISSED_PACKET_OVERFLOW_COUNTER.offset()) {
                    Ok(register) => self.mtl_rx_loss.record(decode_mtl_rx_loss(register)),
                    Err(_) => self.mtl_rx_loss.record_read_failure(),
                }
                let tx = self.queue.progress();
                let diagnostics = self.rx_diagnostics.report();
                let mtl_rx_loss = self.mtl_rx_loss.report();
                let tx_diagnostics = self.tx_diagnostics.report();
                ostd::debug!(
                    "ASTERINAS_GMAC_DATAPATH rx={} rx_budget={} rx_reschedules={} plic_rearms={} rx_buffer_unavailable={} tx_submitted={} tx_reclaimed={} tx_outstanding={} rx_head={} rx_tail={:#018x} dma_status={:#010x}",
                    rx.received,
                    rx.budget_exhaustions,
                    rx.reschedules,
                    rx.plic_rearms,
                    rx.rx_buffer_unavailable,
                    tx.tx_submitted,
                    tx.tx_reclaimed,
                    tx.tx_outstanding,
                    tx.rx_head,
                    tx.rx_tail,
                    dma_status,
                );
                ostd::debug!(
                    "ASTERINAS_GMAC_MTL_RX_LOSS missed_packets={} missed_counter_overflows={} fifo_overflow_packets={} fifo_counter_overflows={} read_failures={}",
                    mtl_rx_loss.missed_packets,
                    mtl_rx_loss.missed_counter_overflows,
                    mtl_rx_loss.fifo_overflow_packets,
                    mtl_rx_loss.fifo_counter_overflows,
                    mtl_rx_loss.read_failures,
                );
                ostd::debug!(
                    "ASTERINAS_GMAC_RX_CLASS observed={} arp={} arp_requests={} arp_replies={} arp_replies_to_us={} ipv4_other={} tcp_syn={} tcp_syn_ack={} tcp_other={} other={} malformed={} descriptor_fragmented={} descriptor_receive_error={} descriptor_frame_too_long={} descriptor_other={}",
                    diagnostics.observed,
                    diagnostics.arp,
                    diagnostics.arp_requests,
                    diagnostics.arp_replies,
                    diagnostics.arp_replies_to_us,
                    diagnostics.ipv4_other,
                    diagnostics.tcp_syn,
                    diagnostics.tcp_syn_ack,
                    diagnostics.tcp_other,
                    diagnostics.other,
                    diagnostics.malformed,
                    diagnostics.descriptor_fragmented,
                    diagnostics.descriptor_receive_error,
                    diagnostics.descriptor_frame_too_long,
                    diagnostics.descriptor_other,
                );
                ostd::debug!(
                    "ASTERINAS_GMAC_TX_CLASS observed={} arp={} ipv4_other={} tcp_syn={} tcp_ack_only={} tcp_data={} tcp_other={} other={} malformed={}",
                    tx_diagnostics.observed,
                    tx_diagnostics.arp,
                    tx_diagnostics.ipv4_other,
                    tx_diagnostics.tcp_syn,
                    tx_diagnostics.tcp_ack_only,
                    tx_diagnostics.tcp_data,
                    tx_diagnostics.tcp_other,
                    tx_diagnostics.other,
                    tx_diagnostics.malformed,
                );
            }
        }
    }
}

impl fmt::Debug for DwmacDevice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DwmacDevice")
            .field("alias_index", &self.selected.alias_index)
            .field("version", &self.selected.version)
            .field("mac_address", &self.selected.mac_address)
            .field("link_state", &self.selected.link_state)
            .field("fatal", &self.fatal)
            .finish_non_exhaustive()
    }
}

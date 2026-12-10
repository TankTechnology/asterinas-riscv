// SPDX-License-Identifier: MPL-2.0

//! Synopsys DesignWare APB UART (`snps,dw-apb-uart`) console support.

use alloc::{string::ToString, sync::Arc};
use core::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};

use aster_softirq::Taskless;
use fdt::node::FdtNode;
use ostd::{
    arch::irq::{self as arch_irq, MappedIrqLine},
    io::IoMem,
    irq::IrqLine,
    mm::VmIoOnce,
};
use spin::Once;

use super::ExplicitInterruptSourceError;
use crate::console::{Uart, UartConsole};

pub(super) const FDT_COMPATIBLES: [&str; 1] = ["snps,dw-apb-uart"];

const REGISTER_SHIFT: usize = 2;
const REGISTER_IO_WIDTH: usize = size_of::<u32>();
const RBR_OFFSET: usize = 0 << REGISTER_SHIFT;
const THR_OFFSET: usize = 0 << REGISTER_SHIFT;
const IER_OFFSET: usize = 1 << REGISTER_SHIFT;
const IIR_OFFSET: usize = 2 << REGISTER_SHIFT;
const LSR_OFFSET: usize = 5 << REGISTER_SHIFT;
const USR_OFFSET: usize = 31 << REGISTER_SHIFT;
const REQUIRED_MMIO_SIZE: usize = USR_OFFSET + REGISTER_IO_WIDTH;

const IER_RDI: u32 = 1 << 0;
const IER_UNHANDLED_STANDARD_SOURCES: u32 = 0b1110;
const IIR_ID_MASK: u32 = 0x0f;
const IIR_NO_INTERRUPT: u32 = 0x01;
const IIR_RDI: u32 = 0x04;
const IIR_RLSI: u32 = 0x06;
const IIR_BUSY: u32 = 0x07;
const IIR_CTI: u32 = 0x0c;
const LSR_DR: u32 = 1 << 0;
const LSR_THRE: u32 = 1 << 5;

const TX_POLL_BUDGET: usize = 100_000;
const RX_FLUSH_BUDGET: usize = 64;
const RX_BATCH_BUDGET: usize = 4;
const RX_QUIESCE_CAUSE_BUDGET: usize = 4;

static IRQ_LINE: Once<MappedIrqLine> = Once::new();
static RX_TASKLESS: Once<Arc<Taskless>> = Once::new();

struct IoMemAccess {
    io_mem: IoMem,
}

impl IoMemAccess {
    fn read32(&self, offset: usize) -> Result<u32, ()> {
        self.io_mem.read_once::<u32>(offset).map_err(|_| ())
    }

    fn write32(&self, offset: usize, value: u32) -> Result<(), ()> {
        self.io_mem.write_once(offset, &value).map_err(|_| ())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TxError {
    Busy,
    Mmio,
    TimedOut,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RxEnableError {
    Mmio,
    UnsupportedInterruptSources,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PreparedRxInterrupt(u32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RxInterruptCause {
    None,
    Receive,
    BusyCleared,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RxServiceError {
    Mmio,
    UnsupportedCause(u32),
    StillPending,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RxDeferError {
    Service(RxServiceError),
    Mask(RxEnableError),
}

struct TxOwnerGuard<'a> {
    tx_owned: &'a AtomicBool,
}

impl Drop for TxOwnerGuard<'_> {
    fn drop(&mut self) {
        self.tx_owned.store(false, Ordering::Release);
    }
}

pub(super) struct DwApbUart {
    access: IoMemAccess,
    tx_owned: AtomicBool,
}

impl DwApbUart {
    fn new(access: IoMemAccess) -> Self {
        Self {
            access,
            tx_owned: AtomicBool::new(false),
        }
    }

    fn try_send_with_budget(&self, buf: &[u8], poll_budget: usize) -> Result<(), TxError> {
        let _owner = self.try_claim_tx()?;
        let mut remaining_polls = poll_budget;

        for &byte in buf {
            if byte == b'\n' {
                self.send_byte(b'\r', &mut remaining_polls)?;
            }
            self.send_byte(byte, &mut remaining_polls)?;
        }

        Ok(())
    }

    fn try_claim_tx(&self) -> Result<TxOwnerGuard<'_>, TxError> {
        self.tx_owned
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| TxError::Busy)?;
        Ok(TxOwnerGuard {
            tx_owned: &self.tx_owned,
        })
    }

    fn send_byte(&self, byte: u8, remaining_polls: &mut usize) -> Result<(), TxError> {
        wait_ready(&self.access, remaining_polls)?;
        self.access
            .write32(THR_OFFSET, u32::from(byte))
            .map_err(|_| TxError::Mmio)
    }

    fn receive_available(&self, buf: &mut [u8]) -> usize {
        for (index, byte) in buf.iter_mut().enumerate() {
            let Ok(line_status) = self.access.read32(LSR_OFFSET) else {
                return index;
            };
            if line_status & LSR_DR == 0 {
                return index;
            }

            let Ok(data) = self.access.read32(RBR_OFFSET) else {
                return index;
            };
            *byte = data.to_le_bytes()[0];
        }

        buf.len()
    }

    fn prepare_rx_interrupt(&self) -> Result<PreparedRxInterrupt, RxEnableError> {
        let interrupt_enable = self
            .access
            .read32(IER_OFFSET)
            .map_err(|_| RxEnableError::Mmio)?;
        if interrupt_enable & IER_UNHANDLED_STANDARD_SOURCES != 0 {
            return Err(RxEnableError::UnsupportedInterruptSources);
        }

        Ok(PreparedRxInterrupt(interrupt_enable | IER_RDI))
    }

    fn enable_rx_interrupt(&self, prepared: PreparedRxInterrupt) -> Result<(), RxEnableError> {
        self.access
            .write32(IER_OFFSET, prepared.0)
            .map_err(|_| RxEnableError::Mmio)
    }

    fn disable_rx_interrupt(&self) -> Result<(), RxEnableError> {
        let interrupt_enable = self
            .access
            .read32(IER_OFFSET)
            .map_err(|_| RxEnableError::Mmio)?;
        self.access
            .write32(IER_OFFSET, interrupt_enable & !IER_RDI)
            .map_err(|_| RxEnableError::Mmio)
    }

    fn acknowledge_interrupt_cause(&self) -> Result<RxInterruptCause, RxServiceError> {
        let interrupt_id = self
            .access
            .read32(IIR_OFFSET)
            .map_err(|_| RxServiceError::Mmio)?
            & IIR_ID_MASK;

        match interrupt_id {
            IIR_NO_INTERRUPT => Ok(RxInterruptCause::None),
            IIR_RDI | IIR_CTI => Ok(RxInterruptCause::Receive),
            IIR_RLSI => {
                self.access
                    .read32(LSR_OFFSET)
                    .map_err(|_| RxServiceError::Mmio)?;
                Ok(RxInterruptCause::Receive)
            }
            IIR_BUSY => {
                self.access
                    .read32(USR_OFFSET)
                    .map_err(|_| RxServiceError::Mmio)?;
                Ok(RxInterruptCause::BusyCleared)
            }
            _ => Err(RxServiceError::UnsupportedCause(interrupt_id)),
        }
    }

    fn quiesce_rx_interrupt(&self) -> Result<(), RxServiceError> {
        let mut discarded = [0; RX_FLUSH_BUDGET];
        let mut receive_budget_available = true;

        for _ in 0..RX_QUIESCE_CAUSE_BUDGET {
            match self.acknowledge_interrupt_cause()? {
                RxInterruptCause::None => return Ok(()),
                RxInterruptCause::BusyCleared => {}
                RxInterruptCause::Receive if receive_budget_available => {
                    self.receive_available(&mut discarded);
                    receive_budget_available = false;
                }
                RxInterruptCause::Receive => return Err(RxServiceError::StillPending),
            }
        }

        Err(RxServiceError::StillPending)
    }

    fn prepare_deferred_rx(&self) -> Result<bool, RxDeferError> {
        if self
            .acknowledge_interrupt_cause()
            .map_err(RxDeferError::Service)?
            != RxInterruptCause::Receive
        {
            return Ok(false);
        }

        self.disable_rx_interrupt().map_err(RxDeferError::Mask)?;
        Ok(true)
    }
}

impl Uart for DwApbUart {
    fn send(&self, buf: &[u8]) {
        let _ = self.try_send_with_budget(buf, TX_POLL_BUDGET);
    }

    fn recv(&self, buf: &mut [u8]) -> usize {
        self.receive_available(buf)
    }

    fn flush(&self) {
        let mut discarded = [0; RX_FLUSH_BUDGET];
        let _ = self.receive_available(&mut discarded);
    }
}

fn wait_ready(access: &IoMemAccess, remaining_polls: &mut usize) -> Result<(), TxError> {
    while *remaining_polls > 0 {
        *remaining_polls -= 1;
        let line_status = access.read32(LSR_OFFSET).map_err(|_| TxError::Mmio)?;
        if line_status & LSR_THRE != 0 {
            return Ok(());
        }
    }

    Err(TxError::TimedOut)
}

pub(super) fn init(fdt_node: FdtNode) {
    let config = match DwApbConfig::from_node(fdt_node) {
        Ok(config) => config,
        Err(error) => {
            ostd::warn!("failed to validate DW APB UART: {:?}", error);
            return;
        }
    };
    let Ok(io_mem) = IoMem::acquire(config.mmio_range()) else {
        ostd::error!("I/O memory is not available for DW APB UART");
        return;
    };
    let access = IoMemAccess { io_mem };
    let mut probe_budget = TX_POLL_BUDGET;
    if let Err(error) = wait_ready(&access, &mut probe_budget) {
        ostd::error!("DW APB UART readiness probe failed: {:?}", error);
        return;
    }

    let uart_console = UartConsole::new(DwApbUart::new(access));
    aster_console::register_device(
        aster_console::UART_CONSOLE_NAME.to_string(),
        uart_console.clone(),
    );

    ostd::info!("Registered DW APB UART as a console");

    match try_initialize_rx_path(fdt_node, uart_console) {
        Ok(()) => ostd::info!("Enabled DW APB UART receive interrupt"),
        Err(error) => ostd::warn!(
            "failed to initialize DW APB UART receive path; TX remains available: {:?}",
            error
        ),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DwApbConfigError {
    Disabled,
    InvalidStatus,
    MissingReg,
    MissingRegSize,
    UnsupportedRegShift,
    UnsupportedRegIoWidth,
    MmioRangeTooSmall,
    MmioRangeOverflow,
}

struct DwApbConfig {
    mmio_range: Range<usize>,
}

impl DwApbConfig {
    fn from_node(fdt_node: FdtNode) -> Result<Self, DwApbConfigError> {
        if let Some(property) = fdt_node.property("status") {
            let status = property.as_str().ok_or(DwApbConfigError::InvalidStatus)?;
            if !matches!(status, "ok" | "okay") {
                return Err(DwApbConfigError::Disabled);
            }
        }
        if let Some(shift) = fdt_node
            .property("reg-shift")
            .and_then(|prop| prop.as_usize())
            && shift != REGISTER_SHIFT
        {
            return Err(DwApbConfigError::UnsupportedRegShift);
        }
        if let Some(width) = fdt_node
            .property("reg-io-width")
            .and_then(|prop| prop.as_usize())
            && width != REGISTER_IO_WIDTH
        {
            return Err(DwApbConfigError::UnsupportedRegIoWidth);
        }

        let reg = fdt_node
            .reg()
            .and_then(|mut regs| regs.next())
            .ok_or(DwApbConfigError::MissingReg)?;
        let reg_size = reg.size.ok_or(DwApbConfigError::MissingRegSize)?;
        if reg_size < REQUIRED_MMIO_SIZE {
            return Err(DwApbConfigError::MmioRangeTooSmall);
        }
        let reg_base = reg.starting_address as usize;
        let reg_end = reg_base
            .checked_add(reg_size)
            .ok_or(DwApbConfigError::MmioRangeOverflow)?;

        Ok(Self {
            mmio_range: reg_base..reg_end,
        })
    }

    fn mmio_range(&self) -> Range<usize> {
        self.mmio_range.clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RxInitError {
    InvalidConfig(ExplicitInterruptSourceError),
    IrqLineUnavailable,
    IrqChipUnavailable,
    QuiesceFailed(RxServiceError),
    MapFailed,
    EnableFailed(RxEnableError),
}

fn try_initialize_rx_path(
    fdt_node: FdtNode,
    uart_console: Arc<UartConsole<DwApbUart>>,
) -> Result<(), RxInitError> {
    let interrupt_source =
        super::parse_explicit_interrupt_source(fdt_node).map_err(RxInitError::InvalidConfig)?;
    let prepared = uart_console
        .uart()
        .prepare_rx_interrupt()
        .map_err(RxInitError::EnableFailed)?;
    uart_console
        .uart()
        .quiesce_rx_interrupt()
        .map_err(RxInitError::QuiesceFailed)?;
    let mut irq_line = IrqLine::alloc().map_err(|_| RxInitError::IrqLineUnavailable)?;

    let taskless_console = uart_console.clone();
    RX_TASKLESS.call_once(|| {
        Taskless::new(move || {
            if taskless_console.trigger_input_callbacks_bounded(RX_BATCH_BUDGET) {
                RX_TASKLESS.get().unwrap().schedule_urgent();
                return;
            }
            if let Ok(prepared) = taskless_console.uart().prepare_rx_interrupt() {
                let _ = taskless_console.uart().enable_rx_interrupt(prepared);
            }
        })
    });
    let callback_console = uart_console.clone();
    irq_line.on_active(move |_| {
        if callback_console.uart().prepare_deferred_rx() == Ok(true) {
            RX_TASKLESS.get().unwrap().schedule_urgent();
        }
    });

    let irq_chip = arch_irq::IRQ_CHIP
        .get()
        .ok_or(RxInitError::IrqChipUnavailable)?;
    let mapped_irq_line = irq_chip
        .map_fdt_pin_to(interrupt_source, irq_line)
        .map_err(|_| RxInitError::MapFailed)?;

    uart_console
        .uart()
        .enable_rx_interrupt(prepared)
        .map_err(RxInitError::EnableFailed)?;
    IRQ_LINE.call_once(move || mapped_irq_line);

    Ok(())
}

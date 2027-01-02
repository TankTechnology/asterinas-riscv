// SPDX-License-Identifier: MPL-2.0

//! Synopsys DesignWare APB I2C (`snps,designware-i2c`) polling master driver
//! for EIC7700 / Milk-V Megrez.
//!
//! Probes and registers the 3 key Megrez I2C buses into `aster-i2c`:
//! - Bus 0 (`d0_i2c0 @ 0x5095_0000`): ES8388 3.5mm audio codec (`0x10`)
//! - Bus 10 (`d0_aon_i2c0 @ 0x5183_0000`): PCF8563 battery-backed RTC (`0x51`)
//! - Bus 11 (`d0_aon_i2c1 @ 0x5183_8000`): 4x TI INA226 power monitors (`0x41/0x44/0x45/0x48`)

use alloc::{sync::Arc, vec::Vec};
use core::fmt;

use aster_i2c::{I2cBus, I2cError, register_bus};
use ostd::{
    arch::{boot::DEVICE_TREE, read_tsc},
    io::IoMem,
    mm::VmIoOnce,
    sync::Mutex,
    task::Task,
};

use crate::platform::{delay_us, fdt_node_is_okay, ms_to_tsc_ticks, platform};

// Synopsys DesignWare APB I2C register offsets (`i2c-designware-core.h`)
const DW_I2C_MMIO_WINDOW: usize = 0x100;
const DW_IC_CON: usize = 0x00;
const DW_IC_TAR: usize = 0x04;
const DW_IC_DATA_CMD: usize = 0x10;
const DW_IC_SS_SCL_HCNT: usize = 0x14;
const DW_IC_SS_SCL_LCNT: usize = 0x18;
const DW_IC_INTR_MASK: usize = 0x30;
const DW_IC_RAW_INTR_STAT: usize = 0x34;
const DW_IC_CLR_INTR: usize = 0x40;
const DW_IC_CLR_TX_ABRT: usize = 0x54;
const DW_IC_ENABLE: usize = 0x6c;
const DW_IC_STATUS: usize = 0x70;
const DW_IC_TXFLR: usize = 0x74;
const DW_IC_SDA_HOLD: usize = 0x7c;
const DW_IC_TX_ABRT_SOURCE: usize = 0x80;
const DW_IC_ENABLE_STATUS: usize = 0x9c;
const DW_IC_COMP_PARAM_1: usize = 0xf4;
const DW_IC_COMP_VERSION: usize = 0xf8;
const DW_IC_COMP_TYPE: usize = 0xfc;

const DW_IC_COMP_TYPE_VALUE: u32 = 0x4457_0140;
const DW_IC_SDA_HOLD_RX_SHIFT: u32 = 16;
const DEFAULT_SDA_HOLD_NS: u64 = 300;

// `DW_IC_CON` bits
const DW_IC_CON_MASTER: u32 = 1 << 0;
const DW_IC_CON_SPEED_STD: u32 = 1 << 1;
const DW_IC_CON_RESTART_EN: u32 = 1 << 5;
const DW_IC_CON_SLAVE_DISABLE: u32 = 1 << 6;

// `DW_IC_DATA_CMD` command bits
const DW_IC_CMD_READ: u32 = 1 << 8;
const DW_IC_CMD_STOP: u32 = 1 << 9;
const DW_IC_CMD_RESTART: u32 = 1 << 10;

// `DW_IC_STATUS` bits
const DW_IC_STATUS_TFNF: u32 = 1 << 1; // TX FIFO Not Full
const DW_IC_STATUS_TFE: u32 = 1 << 2; // TX FIFO Completely Empty
const DW_IC_STATUS_RFNE: u32 = 1 << 3; // RX FIFO Not Empty
const DW_IC_STATUS_MST_ACTIVITY: u32 = 1 << 5;

// `DW_IC_RAW_INTR_STAT` & `DW_IC_TX_ABRT_SOURCE`
const DW_IC_INTR_TX_ABRT: u32 = 1 << 6;
const DW_IC_TX_ARB_LOST: u32 = 1 << 12;

const I2C_XFER_TIMEOUT_MS: u64 = 30;

/// Bus IDs matching Megrez Linux numbering.
pub(crate) const BUS_ID_LSP_I2C0: u32 = 0;
pub(crate) const BUS_ID_LSP_I2C1: u32 = 1;
pub(crate) const BUS_ID_AON_I2C0: u32 = 10;
pub(crate) const BUS_ID_AON_I2C1: u32 = 11;

struct BusSpec {
    bus_id: u32,
    name: &'static str,
    base: usize,
}

const MEGREZ_I2C_BUSES: &[BusSpec] = &[
    BusSpec {
        bus_id: BUS_ID_LSP_I2C0,
        name: "d0_i2c0",
        base: 0x5095_0000,
    },
    BusSpec {
        bus_id: BUS_ID_LSP_I2C1,
        name: "d0_i2c1",
        base: 0x5096_0000,
    },
    BusSpec {
        bus_id: BUS_ID_AON_I2C0,
        name: "d0_aon_i2c0",
        base: 0x5183_0000,
    },
    BusSpec {
        bus_id: BUS_ID_AON_I2C1,
        name: "d0_aon_i2c1",
        base: 0x5183_8000,
    },
];

/// Synopsys DesignWare APB I2C master adapter.
pub(crate) struct DwI2cBus {
    bus_id: u32,
    name: &'static str,
    io: IoMem,
    tx_fifo_depth: usize,
    rx_fifo_depth: usize,
    lock: Mutex<()>,
}

impl fmt::Debug for DwI2cBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DwI2cBus")
            .field("bus_id", &self.bus_id)
            .field("name", &self.name)
            .finish()
    }
}

/// Probes and registers all enabled Megrez DesignWare I2C adapters.
pub(crate) fn probe_all() {
    let Some(tree) = DEVICE_TREE.get() else {
        return;
    };
    let plat = platform();
    let ic_clk_hz = plat.syscfg_clk_hz();

    for spec in MEGREZ_I2C_BUSES {
        let Some(node) = tree.all_nodes().find(|n| {
            n.compatible()
                .is_some_and(|c| c.all().any(|s| s == "snps,designware-i2c"))
                && n.reg()
                    .and_then(|mut regs| regs.next())
                    .is_some_and(|r| r.starting_address as usize == spec.base)
        }) else {
            continue;
        };
        if !fdt_node_is_okay(&node) {
            continue;
        }

        let enabled = match spec.bus_id {
            BUS_ID_LSP_I2C0 => plat.enable_lsp_i2c0(),
            BUS_ID_LSP_I2C1 => plat.enable_lsp_i2c1(),
            BUS_ID_AON_I2C0 => plat.enable_aon_i2c0(),
            BUS_ID_AON_I2C1 => plat.enable_aon_i2c1(),
            _ => false,
        };
        if !enabled {
            ostd::warn!("i2c: failed to enable clock/reset for {}", spec.name);
        }

        let Ok(io) = IoMem::acquire(spec.base..spec.base + DW_I2C_MMIO_WINDOW) else {
            ostd::warn!(
                "i2c: failed to acquire MMIO for {} @ {:#x}",
                spec.name,
                spec.base
            );
            continue;
        };

        let comp_type = io.read_once::<u32>(DW_IC_COMP_TYPE).unwrap_or(0);
        if comp_type != DW_IC_COMP_TYPE_VALUE {
            ostd::warn!(
                "i2c: {} @ {:#x} unexpected DW_IC_COMP_TYPE={:#010x}",
                spec.name,
                spec.base,
                comp_type
            );
            continue;
        }
        let comp_param1 = io.read_once::<u32>(DW_IC_COMP_PARAM_1).unwrap_or(0);
        let comp_ver = io.read_once::<u32>(DW_IC_COMP_VERSION).unwrap_or(0);
        let rx_fifo_depth = (((comp_param1 >> 8) & 0xff) as usize + 1).clamp(2, 256);
        let tx_fifo_depth = (((comp_param1 >> 16) & 0xff) as usize + 1).clamp(2, 256);
        let sda_hold_ns = node
            .property("i2c-sda-hold-time-ns")
            .and_then(|p| p.as_usize())
            .map(|v| v as u64)
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_SDA_HOLD_NS);

        let bus = Arc::new(DwI2cBus {
            bus_id: spec.bus_id,
            name: spec.name,
            io,
            tx_fifo_depth,
            rx_fifo_depth,
            lock: Mutex::new(()),
        });
        if let Err(err) = bus.configure_standard_100khz(ic_clk_hz, sda_hold_ns) {
            ostd::warn!("i2c: failed to configure {}: {:?}", spec.name, err);
            continue;
        }

        let detected = bus.scan_7bit_addrs();
        ostd::info!(
            "i2c: probed {} (bus={}, base={:#x}, ver={:#x}, fifo={}/{}, ic_clk={}MHz, sda_hold={}ns, addrs={:02x?})",
            spec.name,
            spec.bus_id,
            spec.base,
            comp_ver,
            tx_fifo_depth,
            rx_fifo_depth,
            ic_clk_hz / 1_000_000,
            sda_hold_ns,
            detected
        );
        register_bus(bus);
    }
}

impl DwI2cBus {
    fn set_enable(&self, enable: bool) -> Result<(), I2cError> {
        let target = u32::from(enable);
        self.io
            .write_once(DW_IC_ENABLE, &target)
            .map_err(|_| I2cError::IoError)?;
        for _ in 0..200 {
            let st = self
                .io
                .read_once::<u32>(DW_IC_ENABLE_STATUS)
                .map_err(|_| I2cError::IoError)?;
            if (st & 1) == target {
                return Ok(());
            }
            delay_us(25);
        }
        Err(I2cError::Timeout)
    }

    fn configure_standard_100khz(&self, ic_clk_hz: u64, sda_hold_ns: u64) -> Result<(), I2cError> {
        let _guard = self.lock.lock();
        self.set_enable(false)?;

        // Standard mode 100 kHz: tHIGH >= 4.0 us, tLOW >= 4.7 us -> 4.5 / 5.5 us.
        let clk_khz = (ic_clk_hz / 1_000).max(1_000);
        let ss_hcnt = ((clk_khz * 45) / 10_000).clamp(8, 0xffff) as u32;
        let ss_lcnt = ((clk_khz * 55) / 10_000).clamp(8, 0xffff) as u32;
        // Match Linux `i2c-designware-common.c::i2c_dw_set_sda_hold`: always
        // enable non-zero SDA RX hold (`1 << 16`) to avoid TX_ARB_LOST when a
        // fast slave pulls SDA low immediately after SCL falling edge.
        let tx_hold = ((clk_khz * sda_hold_ns).div_ceil(1_000_000)).clamp(1, 0xffff) as u32;
        let sda_hold = tx_hold | (1 << DW_IC_SDA_HOLD_RX_SHIFT);

        let con =
            DW_IC_CON_MASTER | DW_IC_CON_SPEED_STD | DW_IC_CON_RESTART_EN | DW_IC_CON_SLAVE_DISABLE;
        self.io
            .write_once(DW_IC_CON, &con)
            .map_err(|_| I2cError::IoError)?;
        self.io
            .write_once(DW_IC_SS_SCL_HCNT, &ss_hcnt)
            .map_err(|_| I2cError::IoError)?;
        self.io
            .write_once(DW_IC_SS_SCL_LCNT, &ss_lcnt)
            .map_err(|_| I2cError::IoError)?;
        self.io
            .write_once(DW_IC_SDA_HOLD, &sda_hold)
            .map_err(|_| I2cError::IoError)?;
        self.io
            .write_once(DW_IC_INTR_MASK, &0u32)
            .map_err(|_| I2cError::IoError)?;
        let _ = self.io.read_once::<u32>(DW_IC_CLR_INTR);
        Ok(())
    }

    fn check_abort(&self, addr: u16, log_abort: bool) -> Result<(), I2cError> {
        let raw = self
            .io
            .read_once::<u32>(DW_IC_RAW_INTR_STAT)
            .map_err(|_| I2cError::IoError)?;
        if raw & DW_IC_INTR_TX_ABRT != 0 {
            let src = self.io.read_once::<u32>(DW_IC_TX_ABRT_SOURCE).unwrap_or(0);
            let _ = self.io.read_once::<u32>(DW_IC_CLR_TX_ABRT);
            if log_abort {
                ostd::debug!(
                    "i2c: {} addr={:#x} tx_abrt={:#x} raw_intr={:#x}",
                    self.name,
                    addr,
                    src,
                    raw
                );
            }
            if src & DW_IC_TX_ARB_LOST != 0 {
                return Err(I2cError::ArbitrationLost);
            }
            return Err(I2cError::Nack);
        }
        Ok(())
    }

    fn scan_7bit_addrs(&self) -> Vec<u16> {
        let _guard = self.lock.lock();
        let mut found = Vec::new();
        let mut byte = [0u8; 1];
        for addr in 0x08u16..=0x77 {
            if self.transfer_locked(addr, &[], &mut byte, false).is_ok() {
                found.push(addr);
            }
        }
        found
    }

    fn drain_rx_ready(
        &self,
        read_buf: &mut [u8],
        rx_idx: &mut usize,
        rx_outstanding: &mut usize,
    ) -> Result<(), I2cError> {
        while *rx_idx < read_buf.len() {
            let st = self
                .io
                .read_once::<u32>(DW_IC_STATUS)
                .map_err(|_| I2cError::IoError)?;
            if st & DW_IC_STATUS_RFNE == 0 {
                break;
            }
            let v = self
                .io
                .read_once::<u32>(DW_IC_DATA_CMD)
                .map_err(|_| I2cError::IoError)?;
            read_buf[*rx_idx] = (v & 0xff) as u8;
            *rx_idx += 1;
            *rx_outstanding = rx_outstanding.saturating_sub(1);
        }
        Ok(())
    }

    fn wait_bus_idle(
        &self,
        addr: u16,
        deadline_start: u64,
        timeout_ticks: u64,
        log_abort: bool,
    ) -> Result<(), I2cError> {
        while read_tsc().wrapping_sub(deadline_start) < timeout_ticks {
            self.check_abort(addr, log_abort)?;
            let st = self
                .io
                .read_once::<u32>(DW_IC_STATUS)
                .map_err(|_| I2cError::IoError)?;
            if (st & DW_IC_STATUS_TFE != 0) && (st & DW_IC_STATUS_MST_ACTIVITY == 0) {
                return Ok(());
            }
            Task::yield_now();
        }
        Err(I2cError::Timeout)
    }

    fn transfer_locked(
        &self,
        addr: u16,
        write_data: &[u8],
        read_buf: &mut [u8],
        log_abort: bool,
    ) -> Result<(), I2cError> {
        if addr > 0x7f || (write_data.is_empty() && read_buf.is_empty()) {
            return Err(I2cError::InvalidArgument);
        }

        self.set_enable(false)?;
        self.io
            .write_once(DW_IC_TAR, &u32::from(addr))
            .map_err(|_| I2cError::IoError)?;
        let _ = self.io.read_once::<u32>(DW_IC_CLR_INTR);
        self.set_enable(true)?;

        let start = read_tsc();
        let timeout_ticks = ms_to_tsc_ticks(I2C_XFER_TIMEOUT_MS);
        let total_cmds = write_data.len() + read_buf.len();
        let had_write = !write_data.is_empty();

        // Pipelined TX/RX FIFO loop (matches Linux `i2c_dw_xfer_msg`): keep
        // the TX FIFO continuously fed across the entire write+read command
        // sequence so the DesignWare master never sees an empty TX FIFO and
        // emits a premature STOP between bytes.
        let result = (|| -> Result<(), I2cError> {
            let mut cmd_idx = 0usize;
            let mut rx_idx = 0usize;
            let mut rx_outstanding = 0usize;

            while cmd_idx < total_cmds || rx_idx < read_buf.len() {
                if read_tsc().wrapping_sub(start) >= timeout_ticks {
                    return Err(I2cError::Timeout);
                }
                self.check_abort(addr, log_abort)?;
                self.drain_rx_ready(read_buf, &mut rx_idx, &mut rx_outstanding)?;

                let mut pushed = false;
                while cmd_idx < total_cmds {
                    let txflr = self
                        .io
                        .read_once::<u32>(DW_IC_TXFLR)
                        .map_err(|_| I2cError::IoError)? as usize;
                    let st = self
                        .io
                        .read_once::<u32>(DW_IC_STATUS)
                        .map_err(|_| I2cError::IoError)?;
                    if (st & DW_IC_STATUS_TFNF == 0) || txflr >= self.tx_fifo_depth {
                        break;
                    }

                    let is_read = cmd_idx >= write_data.len();
                    if is_read && rx_outstanding >= self.rx_fifo_depth {
                        break;
                    }

                    let mut cmd = if is_read {
                        let rd_pos = cmd_idx - write_data.len();
                        let mut c = DW_IC_CMD_READ;
                        if had_write && rd_pos == 0 {
                            c |= DW_IC_CMD_RESTART;
                        }
                        rx_outstanding += 1;
                        c
                    } else {
                        u32::from(write_data[cmd_idx])
                    };

                    if cmd_idx + 1 == total_cmds {
                        cmd |= DW_IC_CMD_STOP;
                    }
                    self.io
                        .write_once(DW_IC_DATA_CMD, &cmd)
                        .map_err(|_| I2cError::IoError)?;
                    cmd_idx += 1;
                    pushed = true;
                }

                self.drain_rx_ready(read_buf, &mut rx_idx, &mut rx_outstanding)?;
                if !pushed && (cmd_idx < total_cmds || rx_idx < read_buf.len()) {
                    Task::yield_now();
                }
            }

            self.wait_bus_idle(addr, start, timeout_ticks, log_abort)?;
            self.check_abort(addr, log_abort)?;
            Ok(())
        })();

        // Always disable controller after transaction so TX/RX FIFOs reset cleanly.
        let _ = self.set_enable(false);
        result
    }
}

impl I2cBus for DwI2cBus {
    fn bus_id(&self) -> u32 {
        self.bus_id
    }

    fn name(&self) -> &str {
        self.name
    }

    fn write(&self, addr: u16, data: &[u8]) -> Result<(), I2cError> {
        let _guard = self.lock.lock();
        self.transfer_locked(addr, data, &mut [], true)
    }

    fn read(&self, addr: u16, buf: &mut [u8]) -> Result<(), I2cError> {
        let _guard = self.lock.lock();
        self.transfer_locked(addr, &[], buf, true)
    }

    fn write_read(
        &self,
        addr: u16,
        write_data: &[u8],
        read_buf: &mut [u8],
    ) -> Result<(), I2cError> {
        let _guard = self.lock.lock();
        self.transfer_locked(addr, write_data, read_buf, true)
    }
}

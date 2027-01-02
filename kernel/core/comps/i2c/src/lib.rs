// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic I2C master bus trait and global bus registry.
//!
//! Lives in Asterinas Layer 4 (`kernel/core/comps/`) with zero SoC or
//! architecture dependencies. Concrete controller drivers in Layer 2 (such as
//! Synopsys DesignWare APB I2C in `aster-soc-eic7700`) implement [`I2cBus`]
//! and register their adapters here; peripheral drivers (RTC, power monitors,
//! audio codecs, sensors) operate solely through [`I2cBus`].

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

#[cfg(ktest)]
mod tests;

use alloc::{sync::Arc, vec::Vec};
use core::fmt;

use ostd::sync::Mutex;

/// Error returned by an I2C bus transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum I2cError {
    /// Target device did not acknowledge its address or a data byte.
    Nack,
    /// Multi-master arbitration was lost on the bus.
    ArbitrationLost,
    /// Controller or bus did not complete within the bounded timeout.
    Timeout,
    /// Bus remained busy before starting a transfer.
    BusBusy,
    /// Caller passed an invalid 7-bit address or empty/oversized buffer.
    InvalidArgument,
    /// Underlying MMIO or transport error.
    IoError,
}

/// Hardware-agnostic 7-bit addressing I2C master bus interface.
pub trait I2cBus: Send + Sync + fmt::Debug + 'static {
    /// Numeric bus identifier (e.g., `0`, `10`, `11`).
    fn bus_id(&self) -> u32;

    /// Human-readable adapter name (e.g., `"d0_aon_i2c0"`).
    fn name(&self) -> &str;

    /// Writes `data` to 7-bit slave `addr` followed by STOP.
    fn write(&self, addr: u16, data: &[u8]) -> Result<(), I2cError>;

    /// Reads `buf.len()` bytes from 7-bit slave `addr` followed by STOP.
    fn read(&self, addr: u16, buf: &mut [u8]) -> Result<(), I2cError>;

    /// Writes `write_data`, issues a repeated START, then reads into `read_buf`
    /// followed by STOP.
    fn write_read(&self, addr: u16, write_data: &[u8], read_buf: &mut [u8])
    -> Result<(), I2cError>;

    /// Reads a single 8-bit register at `reg`.
    fn read_reg_u8(&self, addr: u16, reg: u8) -> Result<u8, I2cError> {
        let mut out = [0u8; 1];
        self.write_read(addr, &[reg], &mut out)?;
        Ok(out[0])
    }

    /// Writes a single 8-bit register at `reg`.
    fn write_reg_u8(&self, addr: u16, reg: u8, val: u8) -> Result<(), I2cError> {
        self.write(addr, &[reg, val])
    }

    /// Reads a contiguous block of registers starting at `start_reg`.
    fn read_regs(&self, addr: u16, start_reg: u8, buf: &mut [u8]) -> Result<(), I2cError> {
        self.write_read(addr, &[start_reg], buf)
    }

    /// Reads a big-endian 16-bit register (e.g., TI INA226).
    fn read_reg_be16(&self, addr: u16, reg: u8) -> Result<u16, I2cError> {
        let mut out = [0u8; 2];
        self.write_read(addr, &[reg], &mut out)?;
        Ok(u16::from_be_bytes(out))
    }

    /// Writes a big-endian 16-bit register (e.g., TI INA226).
    fn write_reg_be16(&self, addr: u16, reg: u8, val: u16) -> Result<(), I2cError> {
        let bytes = val.to_be_bytes();
        self.write(addr, &[reg, bytes[0], bytes[1]])
    }
}

static BUSES: Mutex<Vec<Arc<dyn I2cBus>>> = Mutex::new(Vec::new());

/// Registers an I2C bus adapter in the global registry.
pub fn register_bus(bus: Arc<dyn I2cBus>) {
    BUSES.lock().push(bus);
}

/// Returns a snapshot of all registered I2C buses.
pub fn buses() -> Vec<Arc<dyn I2cBus>> {
    BUSES.lock().clone()
}

/// Looks up a registered I2C bus by numeric `bus_id`.
pub fn find_bus(bus_id: u32) -> Option<Arc<dyn I2cBus>> {
    BUSES.lock().iter().find(|b| b.bus_id() == bus_id).cloned()
}

/// Looks up a registered I2C bus by adapter `name`.
pub fn find_bus_by_name(name: &str) -> Option<Arc<dyn I2cBus>> {
    BUSES.lock().iter().find(|b| b.name() == name).cloned()
}

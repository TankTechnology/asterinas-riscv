// SPDX-License-Identifier: MPL-2.0

//! Hardware-independent kernel unit tests for `aster-i2c`.

use alloc::{collections::BTreeMap, sync::Arc};

use ostd::{prelude::ktest, sync::Mutex};

use crate::{I2cBus, I2cError};

#[derive(Debug)]
struct MockI2cBus {
    id: u32,
    name: &'static str,
    // (addr, reg) -> byte
    regs: Mutex<BTreeMap<(u16, u8), u8>>,
    present_addrs: &'static [u16],
}

impl MockI2cBus {
    fn new(id: u32, name: &'static str, present_addrs: &'static [u16]) -> Arc<Self> {
        Arc::new(Self {
            id,
            name,
            regs: Mutex::new(BTreeMap::new()),
            present_addrs,
        })
    }
}

impl I2cBus for MockI2cBus {
    fn bus_id(&self) -> u32 {
        self.id
    }

    fn name(&self) -> &str {
        self.name
    }

    fn write(&self, addr: u16, data: &[u8]) -> Result<(), I2cError> {
        if !self.present_addrs.contains(&addr) {
            return Err(I2cError::Nack);
        }
        if data.is_empty() {
            return Err(I2cError::InvalidArgument);
        }
        let mut regs = self.regs.lock();
        let start = data[0];
        for (i, &b) in data[1..].iter().enumerate() {
            regs.insert((addr, start.wrapping_add(i as u8)), b);
        }
        Ok(())
    }

    fn read(&self, addr: u16, buf: &mut [u8]) -> Result<(), I2cError> {
        if !self.present_addrs.contains(&addr) {
            return Err(I2cError::Nack);
        }
        let regs = self.regs.lock();
        for (i, slot) in buf.iter_mut().enumerate() {
            *slot = regs.get(&(addr, i as u8)).copied().unwrap_or(0);
        }
        Ok(())
    }

    fn write_read(
        &self,
        addr: u16,
        write_data: &[u8],
        read_buf: &mut [u8],
    ) -> Result<(), I2cError> {
        if !self.present_addrs.contains(&addr) {
            return Err(I2cError::Nack);
        }
        if write_data.is_empty() || read_buf.is_empty() {
            return Err(I2cError::InvalidArgument);
        }
        let regs = self.regs.lock();
        let start = write_data[0];
        for (i, slot) in read_buf.iter_mut().enumerate() {
            *slot = regs
                .get(&(addr, start.wrapping_add(i as u8)))
                .copied()
                .unwrap_or(0);
        }
        Ok(())
    }
}

#[ktest]
fn mock_i2c_reg_u8_and_be16_roundtrip() {
    let bus = MockI2cBus::new(11, "mock-aon-i2c1", &[0x45, 0x51]);

    bus.write_reg_u8(0x51, 0x02, 0x35).unwrap();
    assert_eq!(bus.read_reg_u8(0x51, 0x02), Ok(0x35));

    bus.write_reg_be16(0x45, 0x00, 0x4527).unwrap();
    assert_eq!(bus.read_reg_be16(0x45, 0x00), Ok(0x4527));

    // Missing slave must return NACK.
    assert_eq!(bus.read_reg_u8(0x49, 0x00), Err(I2cError::Nack));
}

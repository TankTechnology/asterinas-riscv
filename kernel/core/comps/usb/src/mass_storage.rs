// SPDX-License-Identifier: MPL-2.0

//! USB Mass Storage Bulk-Only Transport (BOT) and SCSI SBC-3 protocol layer.
//!
//! Reference:
//! - USB Mass Storage Class – Bulk-Only Transport (Rev 1.0)
//! - SCSI Block Commands – 3 (SBC-3)

#[cfg(ktest)]
use alloc::{vec, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};

/// Command Block Wrapper (`CBW`) signature: `"USBC"` in little-endian.
pub const CBW_SIGNATURE: u32 = 0x4342_5355;
/// Command Status Wrapper (`CSW`) signature: `"USBS"` in little-endian.
pub const CSW_SIGNATURE: u32 = 0x5342_5355;

pub const CBW_SIZE: usize = 31;
pub const CSW_SIZE: usize = 13;

/// USB Mass Storage interface class/subclass/protocol tuple (BOT + SCSI transparent).
pub const USB_CLASS_MASS_STORAGE: u8 = 0x08;
pub const USB_SUBCLASS_SCSI_TRANSPARENT: u8 = 0x06;
pub const USB_PROTOCOL_BULK_ONLY: u8 = 0x50;

const CBW_FLAG_DATA_OUT: u8 = 0x00;
const CBW_FLAG_DATA_IN: u8 = 0x80;

// SCSI opcodes.
const SCSI_TEST_UNIT_READY: u8 = 0x00;
const SCSI_REQUEST_SENSE: u8 = 0x03;
const SCSI_INQUIRY: u8 = 0x12;
const SCSI_READ_CAPACITY_10: u8 = 0x25;
const SCSI_READ_10: u8 = 0x28;
const SCSI_WRITE_10: u8 = 0x2A;
const SCSI_SYNCHRONIZE_CACHE_10: u8 = 0x35;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MassStorageError {
    Transport,
    InvalidCswSignature,
    TagMismatch,
    CommandFailed,
    PhaseError,
    ShortTransfer,
    InvalidCapacity,
    OutOfRange,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CswStatus {
    Passed = 0x00,
    Failed = 0x01,
    PhaseError = 0x02,
}

/// 31-byte USB BOT Command Block Wrapper.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandBlockWrapper {
    pub tag: u32,
    pub data_transfer_length: u32,
    pub flags: u8,
    pub lun: u8,
    pub cb_length: u8,
    pub cb: [u8; 16],
}

impl CommandBlockWrapper {
    pub fn to_bytes(&self) -> [u8; CBW_SIZE] {
        let mut out = [0u8; CBW_SIZE];
        out[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        out[4..8].copy_from_slice(&self.tag.to_le_bytes());
        out[8..12].copy_from_slice(&self.data_transfer_length.to_le_bytes());
        out[12] = self.flags;
        out[13] = self.lun & 0x0f;
        out[14] = self.cb_length & 0x1f;
        out[15..31].copy_from_slice(&self.cb);
        out
    }
}

/// 13-byte USB BOT Command Status Wrapper.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandStatusWrapper {
    pub tag: u32,
    pub data_residue: u32,
    pub status: CswStatus,
}

impl CommandStatusWrapper {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MassStorageError> {
        if bytes.len() < CSW_SIZE {
            return Err(MassStorageError::ShortTransfer);
        }
        let sig = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if sig != CSW_SIGNATURE {
            return Err(MassStorageError::InvalidCswSignature);
        }
        let tag = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let data_residue = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let status = match bytes[12] {
            0x00 => CswStatus::Passed,
            0x01 => CswStatus::Failed,
            0x02 => CswStatus::PhaseError,
            _ => return Err(MassStorageError::PhaseError),
        };
        Ok(Self {
            tag,
            data_residue,
            status,
        })
    }
}

/// Decoded SCSI `READ CAPACITY (10)` geometry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiskCapacity {
    pub block_count: u64,
    pub block_size: u32,
}

/// Bulk-endpoint transport abstraction (implemented by xHCI Bulk endpoints or tests).
pub trait BulkTransport: Send + Sync {
    fn bulk_out(&self, data: &[u8]) -> Result<usize, MassStorageError>;
    fn bulk_in(&self, buf: &mut [u8]) -> Result<usize, MassStorageError>;
}

/// A USB Mass Storage (BOT/SCSI) logical unit.
pub struct UsbMassStorageDevice<T: BulkTransport> {
    transport: T,
    lun: u8,
    next_tag: AtomicU32,
    capacity: DiskCapacity,
}

impl<T: BulkTransport> UsbMassStorageDevice<T> {
    /// Probes the device via `INQUIRY`, `TEST UNIT READY`, and `READ CAPACITY (10)`.
    pub fn probe(transport: T, lun: u8) -> Result<Self, MassStorageError> {
        let mut dev = Self {
            transport,
            lun,
            next_tag: AtomicU32::new(1),
            capacity: DiskCapacity {
                block_count: 0,
                block_size: 512,
            },
        };
        let mut inquiry = [0u8; 36];
        dev.execute_in(&cdb_inquiry(36), 6, &mut inquiry)?;
        let _ = dev.execute_nodata(&cdb_test_unit_ready(), 6);
        dev.capacity = dev.read_capacity()?;
        Ok(dev)
    }

    pub fn capacity(&self) -> DiskCapacity {
        self.capacity
    }

    pub fn read_capacity(&self) -> Result<DiskCapacity, MassStorageError> {
        let mut buf = [0u8; 8];
        self.execute_in(&cdb_read_capacity_10(), 10, &mut buf)?;
        let last_lba = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let block_size = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if block_size == 0 || !block_size.is_power_of_two() {
            return Err(MassStorageError::InvalidCapacity);
        }
        Ok(DiskCapacity {
            block_count: u64::from(last_lba) + 1,
            block_size,
        })
    }

    pub fn read_blocks(
        &self,
        lba: u32,
        count: u16,
        dst: &mut [u8],
    ) -> Result<(), MassStorageError> {
        let expected = (count as usize)
            .checked_mul(self.capacity.block_size as usize)
            .ok_or(MassStorageError::OutOfRange)?;
        if dst.len() < expected || u64::from(lba) + u64::from(count) > self.capacity.block_count {
            return Err(MassStorageError::OutOfRange);
        }
        self.execute_in(&cdb_read_10(lba, count), 10, &mut dst[..expected])
    }

    pub fn write_blocks(&self, lba: u32, count: u16, src: &[u8]) -> Result<(), MassStorageError> {
        let expected = (count as usize)
            .checked_mul(self.capacity.block_size as usize)
            .ok_or(MassStorageError::OutOfRange)?;
        if src.len() < expected || u64::from(lba) + u64::from(count) > self.capacity.block_count {
            return Err(MassStorageError::OutOfRange);
        }
        self.execute_out(&cdb_write_10(lba, count), 10, &src[..expected])
    }

    pub fn sync_cache(&self) -> Result<(), MassStorageError> {
        self.execute_nodata(&cdb_sync_cache_10(), 10)
    }

    pub fn request_sense(&self) -> Result<[u8; 18], MassStorageError> {
        let mut sense = [0u8; 18];
        self.execute_in(&cdb_request_sense(18), 6, &mut sense)?;
        Ok(sense)
    }

    fn alloc_tag(&self) -> u32 {
        self.next_tag.fetch_add(1, Ordering::Relaxed)
    }

    fn send_cbw(
        &self,
        tag: u32,
        len: u32,
        flags: u8,
        cdb: &[u8; 16],
        cb_len: u8,
    ) -> Result<(), MassStorageError> {
        let cbw = CommandBlockWrapper {
            tag,
            data_transfer_length: len,
            flags,
            lun: self.lun,
            cb_length: cb_len,
            cb: *cdb,
        };
        let written = self.transport.bulk_out(&cbw.to_bytes())?;
        if written != CBW_SIZE {
            return Err(MassStorageError::ShortTransfer);
        }
        Ok(())
    }

    fn recv_csw(&self, expected_tag: u32) -> Result<CommandStatusWrapper, MassStorageError> {
        let mut raw = [0u8; CSW_SIZE];
        let n = self.transport.bulk_in(&mut raw)?;
        if n < CSW_SIZE {
            return Err(MassStorageError::ShortTransfer);
        }
        let csw = CommandStatusWrapper::from_bytes(&raw)?;
        if csw.tag != expected_tag {
            return Err(MassStorageError::TagMismatch);
        }
        match csw.status {
            CswStatus::Passed => Ok(csw),
            CswStatus::Failed => Err(MassStorageError::CommandFailed),
            CswStatus::PhaseError => Err(MassStorageError::PhaseError),
        }
    }

    fn execute_nodata(&self, cdb: &[u8; 16], cb_len: u8) -> Result<(), MassStorageError> {
        let tag = self.alloc_tag();
        self.send_cbw(tag, 0, CBW_FLAG_DATA_OUT, cdb, cb_len)?;
        self.recv_csw(tag)?;
        Ok(())
    }

    fn execute_in(
        &self,
        cdb: &[u8; 16],
        cb_len: u8,
        dst: &mut [u8],
    ) -> Result<(), MassStorageError> {
        let tag = self.alloc_tag();
        self.send_cbw(tag, dst.len() as u32, CBW_FLAG_DATA_IN, cdb, cb_len)?;
        let mut offset = 0usize;
        while offset < dst.len() {
            let n = self.transport.bulk_in(&mut dst[offset..])?;
            if n == 0 {
                return Err(MassStorageError::ShortTransfer);
            }
            offset += n;
        }
        self.recv_csw(tag)?;
        Ok(())
    }

    fn execute_out(&self, cdb: &[u8; 16], cb_len: u8, src: &[u8]) -> Result<(), MassStorageError> {
        let tag = self.alloc_tag();
        self.send_cbw(tag, src.len() as u32, CBW_FLAG_DATA_OUT, cdb, cb_len)?;
        let mut offset = 0usize;
        while offset < src.len() {
            let n = self.transport.bulk_out(&src[offset..])?;
            if n == 0 {
                return Err(MassStorageError::ShortTransfer);
            }
            offset += n;
        }
        self.recv_csw(tag)?;
        Ok(())
    }
}

fn cdb_test_unit_ready() -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = SCSI_TEST_UNIT_READY;
    cdb
}

fn cdb_request_sense(alloc_len: u8) -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = SCSI_REQUEST_SENSE;
    cdb[4] = alloc_len;
    cdb
}

fn cdb_inquiry(alloc_len: u8) -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = SCSI_INQUIRY;
    cdb[4] = alloc_len;
    cdb
}

fn cdb_read_capacity_10() -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = SCSI_READ_CAPACITY_10;
    cdb
}

fn cdb_read_10(lba: u32, count: u16) -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = SCSI_READ_10;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&count.to_be_bytes());
    cdb
}

fn cdb_write_10(lba: u32, count: u16) -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = SCSI_WRITE_10;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&count.to_be_bytes());
    cdb
}

fn cdb_sync_cache_10() -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = SCSI_SYNCHRONIZE_CACHE_10;
    cdb
}

#[cfg(ktest)]
mod tests {
    use ostd::{prelude::ktest, sync::SpinLock};

    use super::*;

    struct MockBotDisk {
        state: SpinLock<MockBotState>,
    }

    struct MockBotState {
        sectors: Vec<u8>,
        pending_write: Option<(u32, usize, u32)>,
        rx_queue: Vec<u8>,
    }

    impl MockBotDisk {
        fn new(num_sectors: usize) -> Self {
            Self {
                state: SpinLock::new(MockBotState {
                    sectors: vec![0u8; num_sectors * 512],
                    pending_write: None,
                    rx_queue: Vec::new(),
                }),
            }
        }

        fn push_csw(rx: &mut Vec<u8>, tag: u32, status: u8) {
            rx.extend_from_slice(&CSW_SIGNATURE.to_le_bytes());
            rx.extend_from_slice(&tag.to_le_bytes());
            rx.extend_from_slice(&0u32.to_le_bytes());
            rx.push(status);
        }
    }

    impl BulkTransport for MockBotDisk {
        fn bulk_out(&self, data: &[u8]) -> Result<usize, MassStorageError> {
            let mut st = self.state.lock();
            if let Some((lba, len, tag)) = st.pending_write.take() {
                let start = (lba as usize) * 512;
                st.sectors[start..start + len].copy_from_slice(&data[..len]);
                Self::push_csw(&mut st.rx_queue, tag, 0);
                return Ok(data.len());
            }
            assert_eq!(data.len(), CBW_SIZE);
            assert_eq!(
                u32::from_le_bytes(data[0..4].try_into().unwrap()),
                CBW_SIGNATURE
            );
            let tag = u32::from_le_bytes(data[4..8].try_into().unwrap());
            let opcode = data[15];
            match opcode {
                SCSI_INQUIRY => {
                    let mut inq = [0u8; 36];
                    inq[8..16].copy_from_slice(b"ASTER   ");
                    st.rx_queue.extend_from_slice(&inq);
                    Self::push_csw(&mut st.rx_queue, tag, 0);
                }
                SCSI_TEST_UNIT_READY | SCSI_SYNCHRONIZE_CACHE_10 => {
                    Self::push_csw(&mut st.rx_queue, tag, 0);
                }
                SCSI_READ_CAPACITY_10 => {
                    let last_lba = ((st.sectors.len() / 512) - 1) as u32;
                    st.rx_queue.extend_from_slice(&last_lba.to_be_bytes());
                    st.rx_queue.extend_from_slice(&512u32.to_be_bytes());
                    Self::push_csw(&mut st.rx_queue, tag, 0);
                }
                SCSI_READ_10 => {
                    let lba = u32::from_be_bytes(data[17..21].try_into().unwrap()) as usize;
                    let cnt = u16::from_be_bytes(data[22..24].try_into().unwrap()) as usize;
                    let start = lba * 512;
                    let end = start + cnt * 512;
                    let copy = st.sectors[start..end].to_vec();
                    st.rx_queue.extend_from_slice(&copy);
                    Self::push_csw(&mut st.rx_queue, tag, 0);
                }
                SCSI_WRITE_10 => {
                    let lba = u32::from_be_bytes(data[17..21].try_into().unwrap());
                    let cnt = u16::from_be_bytes(data[22..24].try_into().unwrap()) as usize;
                    st.pending_write = Some((lba, cnt * 512, tag));
                }
                _ => Self::push_csw(&mut st.rx_queue, tag, 1),
            }
            Ok(data.len())
        }

        fn bulk_in(&self, buf: &mut [u8]) -> Result<usize, MassStorageError> {
            let mut st = self.state.lock();
            let n = buf.len().min(st.rx_queue.len());
            buf[..n].copy_from_slice(&st.rx_queue[..n]);
            st.rx_queue.drain(..n);
            Ok(n)
        }
    }

    #[ktest]
    fn bot_cbw_csw_wire_format_and_scsi_roundtrip() {
        let dev = UsbMassStorageDevice::probe(MockBotDisk::new(16), 0).unwrap();
        assert_eq!(
            dev.capacity(),
            DiskCapacity {
                block_count: 16,
                block_size: 512,
            }
        );

        let mut payload = [0u8; 512];
        payload[0..16].copy_from_slice(b"ASTERINAS_USB_MS");
        payload[511] = 0xA5;
        dev.write_blocks(3, 1, &payload).unwrap();
        dev.sync_cache().unwrap();

        let mut readback = [0u8; 512];
        dev.read_blocks(3, 1, &mut readback).unwrap();
        assert_eq!(readback, payload);

        // Out-of-range LBA must fail cleanly.
        assert_eq!(
            dev.read_blocks(16, 1, &mut readback),
            Err(MassStorageError::OutOfRange)
        );
    }
}

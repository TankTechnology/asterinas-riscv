// SPDX-License-Identifier: MPL-2.0

//! Uncached queue-zero DMA rings and their bounded cursor state.

extern crate alloc;

use alloc::{sync::Arc, vec::Vec};

use aster_bigtcp::packet::{
    ApplicationLayer, FreshTxPacket, Layer, LinkLayer, RxBuffer, RxPacket, TxBuffer, TxPacket,
};
use dma_pool::DmaPool;
use ostd::mm::{
    HasDaddr, HasPaddr, PAGE_SIZE, VmIo, VmIoOnce, VmWriter,
    dma::{DmaCoherent, FromDevice, ToDevice},
};
use spin::Once;

use crate::{
    arch::{dma_read_barrier, dma_write_barrier},
    descriptor::{Descriptor, DescriptorError, DmaAddress, TxChecksumControl},
};

pub const QUEUE_SIZE: usize = 256;
pub const BUFFER_SIZE: usize = 2048;
pub const POLL_BUDGET: usize = 128;
const TX_RING_OFFSET: usize = 0;
const RX_RING_OFFSET: usize = QUEUE_SIZE * size_of::<Descriptor>();
const RING_BYTES: usize = RX_RING_OFFSET + QUEUE_SIZE * size_of::<Descriptor>();
const RING_PAGES: usize = RING_BYTES.div_ceil(PAGE_SIZE);
const MAX_FRAME_SIZE: usize = 1514;
const POOL_INIT_PAGES: usize = 256;
const POOL_HIGH_WATERMARK: usize = 512;

static RX_POOL: Once<Arc<DmaPool<FromDevice>>> = Once::new();
static TX_POOL: Once<Arc<DmaPool<ToDevice>>> = Once::new();

/// Allocates a TX packet directly from the pre-mapped DMA pool when the payload
/// fits inside a pooled buffer, eliminating per-packet page allocation and copy.
pub(super) fn alloc_tx_buffer(payload_len: usize) -> Result<FreshTxPacket, ostd::Error> {
    if payload_len + ApplicationLayer::HEAD_ROOM_SIZE <= BUFFER_SIZE
        && let Some(pool) = TX_POOL.get()
        && let Ok(packet) = FreshTxPacket::alloc_from_pool(pool)
    {
        return Ok(packet);
    }
    FreshTxPacket::alloc(payload_len)
}

fn tx_checksum_for_frame(packet: &TxPacket<LinkLayer>) -> TxChecksumControl {
    let mut header = [0u8; 24];
    let mut reader = packet.reader();
    let probe_len = reader.remain().min(header.len());
    if probe_len < 14 {
        return TxChecksumControl::Disabled;
    }
    reader.limit(probe_len);
    let copied = reader.read(&mut VmWriter::from(&mut header[..probe_len]));
    if copied < 14 {
        return TxChecksumControl::Disabled;
    }
    let ethertype = u16::from_be_bytes([header[12], header[13]]);
    match ethertype {
        0x0800 if copied >= 24 => {
            // IPv4: protocol byte is at Ethernet(14) + 9 = 23.
            let proto = header[23];
            if proto == 6 || proto == 17 {
                TxChecksumControl::Full
            } else {
                TxChecksumControl::IpHeaderOnly
            }
        }
        0x86dd if copied >= 21 => {
            // IPv6: next-header byte is at Ethernet(14) + 6 = 20.
            let next_hdr = header[20];
            if next_hdr == 6 || next_hdr == 17 {
                TxChecksumControl::Full
            } else {
                TxChecksumControl::Disabled
            }
        }
        _ => TxChecksumControl::Disabled,
    }
}

/// A bounded queue-state failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueError {
    Allocation,
    Descriptor(DescriptorError),
    DmaAccess,
    Full,
    InvalidFrame,
    InvalidCapacity,
    NotReady,
}

impl From<DescriptorError> for QueueError {
    fn from(error: DescriptorError) -> Self {
        Self::Descriptor(error)
    }
}

/// Result of one bounded completion scan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PollResult {
    pub processed: usize,
    pub more_pending: bool,
}

/// Producer/consumer state shared by the hardware-backed TX and RX rings.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RingState {
    capacity: usize,
    producer: usize,
    consumer: usize,
    used: usize,
}

impl RingState {
    /// Creates an empty ring with a nonzero capacity.
    pub const fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            capacity,
            producer: 0,
            consumer: 0,
            used: 0,
        }
    }

    /// Reserves the next producer slot without overwriting live work.
    pub fn reserve(&mut self) -> Result<usize, QueueError> {
        if self.used == self.capacity {
            return Err(QueueError::Full);
        }
        let slot = self.producer;
        self.producer = (self.producer + 1) % self.capacity;
        self.used += 1;
        Ok(slot)
    }

    /// Reclaims the oldest outstanding slot.
    pub fn reclaim_one(&mut self) -> Option<usize> {
        if self.used == 0 {
            return None;
        }
        let slot = self.consumer;
        self.consumer = (self.consumer + 1) % self.capacity;
        self.used -= 1;
        Some(slot)
    }

    /// Returns the oldest outstanding slot without reclaiming it.
    pub const fn consumer(&self) -> Option<usize> {
        if self.used == 0 {
            None
        } else {
            Some(self.consumer)
        }
    }

    /// Reclaims completed slots up to an explicit work budget.
    pub fn reclaim_bounded(
        &mut self,
        budget: usize,
        mut is_complete: impl FnMut(usize) -> bool,
    ) -> PollResult {
        let mut processed = 0;
        while processed < budget && self.used > 0 && is_complete(self.consumer) {
            self.reclaim_one();
            processed += 1;
        }
        PollResult {
            processed,
            more_pending: self.used > 0 && is_complete(self.consumer),
        }
    }

    /// Returns the number of outstanding slots.
    pub const fn used(&self) -> usize {
        self.used
    }
}

/// DMA addresses used to program DWMAC queue zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct QueueAddresses {
    pub ring_paddr: usize,
    pub ring_daddr: usize,
    pub ring_cpu_alias: Option<usize>,
    pub tx_ring: usize,
    pub rx_ring: usize,
    pub initial_tx_tail: usize,
    pub initial_rx_tail: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct QueueProgress {
    pub tx_submitted: u64,
    pub tx_reclaimed: u64,
    pub tx_outstanding: usize,
    pub rx_head: usize,
    pub rx_tail: usize,
}

/// One fresh 256-entry receive/transmit queue pair.
pub(super) struct DmaQueue {
    ring: DmaCoherent,
    rx_buffers: Vec<Option<RxBuffer>>,
    tx_buffers: Vec<Option<TxBuffer>>,
    rx_head: usize,
    rx_resume_tail: usize,
    rx_tail_to_write: Option<usize>,
    tx: RingState,
    tx_submitted: u64,
    tx_reclaimed: u64,
}

impl DmaQueue {
    pub(super) fn new() -> Result<Self, QueueError> {
        const { assert!(RING_BYTES <= RING_PAGES * PAGE_SIZE) };
        RX_POOL
            .call_once(|| DmaPool::new(BUFFER_SIZE, POOL_INIT_PAGES, POOL_HIGH_WATERMARK, false));
        TX_POOL
            .call_once(|| DmaPool::new(BUFFER_SIZE, POOL_INIT_PAGES, POOL_HIGH_WATERMARK, false));
        let rx_pool = RX_POOL.get().unwrap();
        // Hardware and the CPU update adjacent 16-byte descriptors independently.
        // An uncached mapping prevents one side from writing back a stale sibling
        // descriptor while synchronizing their shared 64-byte cache line.
        let ring = DmaCoherent::alloc(RING_PAGES, false)
            .and_then(DmaCoherent::into_uncached)
            .map_err(|_| QueueError::Allocation)?;
        let rx_ring = ring.daddr() + RX_RING_OFFSET;
        let mut queue = Self {
            ring,
            rx_buffers: (0..QUEUE_SIZE).map(|_| None).collect(),
            tx_buffers: (0..QUEUE_SIZE).map(|_| None).collect(),
            rx_head: 0,
            rx_resume_tail: rx_ring + QUEUE_SIZE * size_of::<Descriptor>(),
            rx_tail_to_write: None,
            tx: RingState::new(QUEUE_SIZE),
            tx_submitted: 0,
            tx_reclaimed: 0,
        };
        for slot in 0..QUEUE_SIZE {
            let buffer = RxBuffer::alloc(rx_pool).map_err(|_| QueueError::Allocation)?;
            let mut descriptor = Descriptor::zeroed();
            descriptor.publish_rx(DmaAddress::new(buffer.daddr() as u64), BUFFER_SIZE)?;
            queue.write_descriptor(false, slot, &descriptor)?;
            queue.rx_buffers[slot] = Some(buffer);
        }
        Ok(queue)
    }

    pub(super) fn addresses(&self) -> QueueAddresses {
        let ring_daddr = self.ring.daddr();
        let tx_ring = ring_daddr + TX_RING_OFFSET;
        let rx_ring = ring_daddr + RX_RING_OFFSET;
        QueueAddresses {
            ring_paddr: self.ring.paddr(),
            ring_daddr,
            ring_cpu_alias: self.ring.uncached_alias_paddr(),
            tx_ring,
            rx_ring,
            initial_tx_tail: tx_ring,
            initial_rx_tail: rx_ring + QUEUE_SIZE * size_of::<Descriptor>(),
        }
    }

    pub(super) fn can_send(&self) -> bool {
        self.tx.used() < QUEUE_SIZE
    }

    pub(super) fn can_receive(&self) -> bool {
        self.read_descriptor(false, self.rx_head)
            .is_ok_and(|descriptor| !descriptor.is_owned_by_dma())
    }

    pub(super) fn send(
        &mut self,
        packet: TxPacket<LinkLayer>,
        tx_coe: bool,
    ) -> Result<usize, QueueError> {
        let packet_len = packet.len();
        if packet_len == 0 || packet_len > MAX_FRAME_SIZE {
            return Err(QueueError::InvalidFrame);
        }
        // Amortize uncached descriptor reads: only reclaim proactively once the
        // ring is half full instead of polling the ring on every single packet.
        if self.tx.used() >= QUEUE_SIZE / 2 {
            self.reclaim_tx(POLL_BUDGET)?;
        }
        let checksum = if tx_coe {
            tx_checksum_for_frame(&packet)
        } else {
            TxChecksumControl::Disabled
        };
        let device_pkt = packet.pack(0);
        let buffer = device_pkt
            .map_dma(false)
            .map_err(|_| QueueError::DmaAccess)?;
        let slot = self.tx.reserve()?;
        if self.tx_buffers[slot].is_some() {
            return Err(QueueError::Full);
        }
        let mut descriptor = Descriptor::zeroed();
        descriptor.publish_tx_with_checksum(
            DmaAddress::new(buffer.daddr() as u64),
            packet_len,
            checksum,
        )?;
        self.write_descriptor(true, slot, &descriptor)?;
        self.tx_buffers[slot] = Some(buffer);
        self.tx_submitted = self.tx_submitted.saturating_add(1);
        let next = (slot + 1) % QUEUE_SIZE;
        Ok(self.addresses().tx_ring + next * size_of::<Descriptor>())
    }

    pub(super) fn receive(&mut self, rx_coe: bool) -> Result<RxPacket<LinkLayer>, QueueError> {
        let slot = self.rx_head;
        let mut descriptor = self.read_descriptor(false, slot)?;
        let length = match descriptor.take_completed_rx_checked(BUFFER_SIZE, rx_coe) {
            Ok(Some(length)) => length,
            Ok(None) => return Err(QueueError::NotReady),
            Err(error) => {
                let address = self.rx_buffers[slot]
                    .as_ref()
                    .ok_or(QueueError::DmaAccess)?
                    .daddr();
                let mut replacement = Descriptor::zeroed();
                replacement.publish_rx(DmaAddress::new(address as u64), BUFFER_SIZE)?;
                self.write_descriptor(false, slot, &replacement)?;
                self.advance_rx();
                return Err(QueueError::Descriptor(error));
            }
        };
        let rx_pool = RX_POOL.get().ok_or(QueueError::Allocation)?;
        let replacement = RxBuffer::alloc(rx_pool).map_err(|_| QueueError::Allocation)?;
        descriptor.publish_rx(DmaAddress::new(replacement.daddr() as u64), BUFFER_SIZE)?;
        self.write_descriptor(false, slot, &descriptor)?;
        let completed = self.rx_buffers[slot]
            .replace(replacement)
            .ok_or(QueueError::DmaAccess)?;
        self.advance_rx();
        Ok(completed.finish_dma(length).peel::<LinkLayer>(0))
    }

    pub(super) fn reclaim_tx(&mut self, budget: usize) -> Result<PollResult, QueueError> {
        let mut processed = 0;
        while processed < budget {
            let Some(slot) = self.tx.consumer() else {
                break;
            };
            let mut descriptor = self.read_descriptor(true, slot)?;
            if !descriptor.reclaim_completed_tx()? {
                break;
            }
            self.write_descriptor(true, slot, &descriptor)?;
            self.tx_buffers[slot].take().ok_or(QueueError::DmaAccess)?;
            self.tx.reclaim_one();
            self.tx_reclaimed = self.tx_reclaimed.saturating_add(1);
            processed += 1;
        }
        let more_pending = self.tx.consumer().is_some_and(|slot| {
            self.read_descriptor(true, slot)
                .is_ok_and(|descriptor| !descriptor.is_owned_by_dma())
        });
        Ok(PollResult {
            processed,
            more_pending,
        })
    }

    pub(super) fn take_rx_tail(&mut self) -> Option<usize> {
        self.rx_tail_to_write.take()
    }

    pub(super) fn rx_resume_tail(&self) -> usize {
        self.rx_resume_tail
    }

    pub(super) fn progress(&self) -> QueueProgress {
        QueueProgress {
            tx_submitted: self.tx_submitted,
            tx_reclaimed: self.tx_reclaimed,
            tx_outstanding: self.tx.used(),
            rx_head: self.rx_head,
            rx_tail: self.rx_resume_tail,
        }
    }

    fn advance_rx(&mut self) {
        (self.rx_head, self.rx_resume_tail) =
            next_rx_position(self.addresses().rx_ring, self.rx_head);
        self.rx_tail_to_write = Some(self.rx_resume_tail);
    }

    fn descriptor_offset(is_tx: bool, slot: usize) -> usize {
        let base = if is_tx {
            TX_RING_OFFSET
        } else {
            RX_RING_OFFSET
        };
        base + slot * size_of::<Descriptor>()
    }

    fn read_descriptor(&self, is_tx: bool, slot: usize) -> Result<Descriptor, QueueError> {
        let control = self.read_descriptor_control(is_tx, slot)?;
        if Descriptor::control_owned_by_dma(control) {
            return Ok(Descriptor::from_parts([0; 3], control));
        }
        dma_read_barrier();
        let body = self.read_descriptor_body(is_tx, slot)?;
        Ok(Descriptor::from_parts(body, control))
    }

    fn read_descriptor_body(&self, is_tx: bool, slot: usize) -> Result<[u32; 3], QueueError> {
        let offset = Self::descriptor_offset(is_tx, slot);
        self.ring
            .read_val(offset)
            .map_err(|_| QueueError::DmaAccess)
    }

    fn read_descriptor_control(&self, is_tx: bool, slot: usize) -> Result<u32, QueueError> {
        let control_offset = Self::descriptor_offset(is_tx, slot) + 3 * size_of::<u32>();
        self.ring
            .read_once(control_offset)
            .map_err(|_| QueueError::DmaAccess)
    }

    fn write_descriptor(
        &self,
        is_tx: bool,
        slot: usize,
        descriptor: &Descriptor,
    ) -> Result<(), QueueError> {
        self.write_descriptor_body(is_tx, slot, &descriptor.body_words())?;
        dma_write_barrier();
        self.write_descriptor_control(is_tx, slot, &descriptor.control_word())
    }

    fn write_descriptor_body(
        &self,
        is_tx: bool,
        slot: usize,
        body: &[u32; 3],
    ) -> Result<(), QueueError> {
        let offset = Self::descriptor_offset(is_tx, slot);
        self.ring
            .write_val(offset, body)
            .map_err(|_| QueueError::DmaAccess)
    }

    fn write_descriptor_control(
        &self,
        is_tx: bool,
        slot: usize,
        control: &u32,
    ) -> Result<(), QueueError> {
        let control_offset = Self::descriptor_offset(is_tx, slot) + 3 * size_of::<u32>();
        self.ring
            .write_once(control_offset, control)
            .map_err(|_| QueueError::DmaAccess)
    }
}

fn next_rx_position(rx_ring: usize, current_head: usize) -> (usize, usize) {
    let next_head = (current_head + 1) % QUEUE_SIZE;
    let tail = rx_ring + next_head * size_of::<Descriptor>();
    (next_head, tail)
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn ring_wraps_and_reports_full_without_overwrite() {
        let mut ring = RingState::new(64);
        for expected in 0..64 {
            assert_eq!(ring.reserve().unwrap(), expected);
        }
        assert_eq!(ring.reserve(), Err(QueueError::Full));
        for expected in 0..64 {
            assert_eq!(ring.reclaim_one(), Some(expected));
        }
        assert_eq!(ring.reclaim_one(), None);
        assert_eq!(ring.reserve().unwrap(), 0);
    }

    #[ktest]
    fn polling_never_exceeds_its_budget() {
        let mut ring = RingState::new(64);
        for _ in 0..40 {
            ring.reserve().unwrap();
        }

        let result = ring.reclaim_bounded(32, |_| true);

        assert_eq!(result.processed, 32);
        assert!(result.more_pending);
        assert_eq!(ring.used(), 8);
    }

    #[ktest]
    fn receive_tail_wraps_across_three_complete_rings() {
        let rx_ring = 0x8000_0000;
        let mut head = 0;

        for completed in 1..=QUEUE_SIZE * 3 {
            let (next_head, tail) = next_rx_position(rx_ring, head);
            head = next_head;

            assert_eq!(head, completed % QUEUE_SIZE);
            assert_eq!(tail, rx_ring + head * size_of::<Descriptor>());
        }
    }

    #[ktest]
    fn tx_progress_matches_outstanding_across_wrap() {
        let mut ring = RingState::new(4);
        let mut submitted = 0u64;
        let mut reclaimed = 0u64;

        for _ in 0..3 {
            ring.reserve().unwrap();
            submitted += 1;
        }
        for _ in 0..2 {
            ring.reclaim_one().unwrap();
            reclaimed += 1;
        }
        for _ in 0..3 {
            ring.reserve().unwrap();
            submitted += 1;
        }
        for _ in 0..4 {
            assert_eq!(submitted - reclaimed, ring.used() as u64);
            ring.reclaim_one().unwrap();
            reclaimed += 1;
        }
        assert_eq!(submitted, reclaimed);
        assert_eq!(ring.used(), 0);
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Zero-packetization, 100% safe-Rust loopback TCP fast path.
//!
//! When both endpoints of an established TCP connection live on the same
//! loopback interface (`127.0.0.1` / `::1`, `local != remote`), payload bytes
//! flow directly through a pair of chunked queues backed by recycled 128 KiB
//! buffers. Large user-space copies happen *outside* the queue spinlock so
//! sender and receiver run concurrently on separate CPU cores.

use alloc::collections::{BTreeMap, VecDeque};
use core::sync::atomic::{AtomicBool, Ordering};

use aster_bigtcp::{
    iface::InterfaceType,
    wire::{IpAddress, IpEndpoint},
};

use super::copy::CopyCursor;
use crate::{
    events::IoEvents,
    net::{
        iface::TcpConnection,
        socket::util::{RecvFlags, SockShutdownCmd},
    },
    prelude::*,
    process::signal::Pollee,
    util::{MultiRead, MultiWrite},
};

const CHUNK_CAP: usize = 128 * 1024;
const LOOPBACK_RING_CAP: usize = 1024 * 1024;
const SMALL_WRITE_THRESHOLD: usize = 4096;
const MAX_POOLED_CHUNKS: usize = 64;
const MAX_UNPAIRED_CHANNELS: usize = 256;

static CHUNK_POOL: SpinLock<Vec<Vec<u8>>> = SpinLock::new(Vec::new());

fn alloc_chunk_buf() -> Vec<u8> {
    if let Some(buf) = CHUNK_POOL.lock().pop() {
        return buf;
    }
    vec![0u8; CHUNK_CAP]
}

fn recycle_chunk_buf(buf: Vec<u8>) {
    if buf.len() != CHUNK_CAP {
        return;
    }
    let mut pool = CHUNK_POOL.lock();
    if pool.len() < MAX_POOLED_CHUNKS {
        pool.push(buf);
    }
}

struct Chunk {
    buf: Vec<u8>,
    read_pos: usize,
    write_pos: usize,
}

impl Chunk {
    fn new(buf: Vec<u8>, write_pos: usize) -> Self {
        Self {
            buf,
            read_pos: 0,
            write_pos,
        }
    }

    fn len(&self) -> usize {
        self.write_pos - self.read_pos
    }

    fn tail_space(&self) -> usize {
        self.buf.len() - self.write_pos
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        let buf = core::mem::take(&mut self.buf);
        recycle_chunk_buf(buf);
    }
}

struct DirQueue {
    chunks: VecDeque<Chunk>,
    len: usize,
    /// Writer closed (`SHUT_WR` or `close()`).
    writer_closed: bool,
    /// Reader closed (`SHUT_RD` or `close()`).
    reader_closed: bool,
    /// Connection reset (`SO_LINGER(0)` or close with unread data).
    rst: bool,
}

impl DirQueue {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            len: 0,
            writer_closed: false,
            reader_closed: false,
            rst: false,
        }
    }

    fn free_space(&self) -> usize {
        LOOPBACK_RING_CAP.saturating_sub(self.len)
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn is_full(&self) -> bool {
        self.len >= LOOPBACK_RING_CAP
    }
}

struct LoopbackChannel {
    /// Direction 0 -> 1 (`side == 0` writes, `side == 1` reads).
    ring_0_to_1: SpinLock<DirQueue>,
    /// Direction 1 -> 0 (`side == 1` writes, `side == 0` reads).
    ring_1_to_0: SpinLock<DirQueue>,
    pollees: [SpinLock<Option<Pollee>>; 2],
    /// Sticky `ECONNRESET` reported once per side.
    rst_pending: [AtomicBool; 2],
}

impl LoopbackChannel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ring_0_to_1: SpinLock::new(DirQueue::new()),
            ring_1_to_0: SpinLock::new(DirQueue::new()),
            pollees: [SpinLock::new(None), SpinLock::new(None)],
            rst_pending: [AtomicBool::new(false), AtomicBool::new(false)],
        })
    }

    fn tx_ring(&self, side: usize) -> &SpinLock<DirQueue> {
        if side == 0 {
            &self.ring_0_to_1
        } else {
            &self.ring_1_to_0
        }
    }

    fn rx_ring(&self, side: usize) -> &SpinLock<DirQueue> {
        if side == 0 {
            &self.ring_1_to_0
        } else {
            &self.ring_0_to_1
        }
    }

    fn notify_peer(&self, side: usize, events: IoEvents) {
        if let Some(pollee) = self.pollees[1 - side].lock().clone() {
            pollee.notify(events);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct EndpointKey {
    addr: [u8; 16],
    port: u16,
}

impl From<IpEndpoint> for EndpointKey {
    fn from(ep: IpEndpoint) -> Self {
        let addr = match ep.addr {
            IpAddress::Ipv4(v4) => v4.to_ipv6_mapped().octets(),
            IpAddress::Ipv6(v6) => v6.octets(),
        };
        Self {
            addr,
            port: ep.port,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PairKey {
    iface_ptr: usize,
    ep0: EndpointKey,
    ep1: EndpointKey,
}

static PENDING_PAIRS: SpinLock<BTreeMap<PairKey, Arc<LoopbackChannel>>> =
    SpinLock::new(BTreeMap::new());

pub(super) struct LoopbackEnd {
    channel: Arc<LoopbackChannel>,
    side: usize,
    key: PairKey,
    closed: AtomicBool,
}

impl LoopbackEnd {
    /// Attaches or creates the shared loopback channel for an established
    /// loopback TCP connection. Returns `None` for non-loopback or self-connect.
    pub(super) fn attach(tcp_conn: &TcpConnection, remote_endpoint: IpEndpoint) -> Option<Self> {
        if tcp_conn.iface().type_() != InterfaceType::LOOPBACK {
            return None;
        }
        let local_ep = EndpointKey::from(tcp_conn.connected_local_endpoint());
        let remote_ep = EndpointKey::from(remote_endpoint);
        if local_ep == remote_ep {
            return None;
        }
        let iface_ptr = Arc::as_ptr(tcp_conn.iface()).cast::<()>() as usize;
        let (ep0, ep1, side) = if local_ep < remote_ep {
            (local_ep, remote_ep, 0)
        } else {
            (remote_ep, local_ep, 1)
        };
        let key = PairKey {
            iface_ptr,
            ep0,
            ep1,
        };

        let channel = {
            let mut pairs = PENDING_PAIRS.lock();
            if let Some(existing) = pairs.remove(&key) {
                existing
            } else {
                if pairs.len() >= MAX_UNPAIRED_CHANNELS {
                    pairs.retain(|_, ch| {
                        let r0 = ch.ring_0_to_1.lock();
                        let r1 = ch.ring_1_to_0.lock();
                        !(r0.writer_closed && r1.reader_closed)
                            && !(r1.writer_closed && r0.reader_closed)
                    });
                }
                let ch = LoopbackChannel::new();
                pairs.insert(key, ch.clone());
                ch
            }
        };

        Some(Self {
            channel,
            side,
            key,
            closed: AtomicBool::new(false),
        })
    }

    pub(super) fn set_pollee(&self, pollee: Pollee) {
        *self.channel.pollees[self.side].lock() = Some(pollee);
    }

    pub(super) fn try_send(
        &self,
        reader: &mut dyn MultiRead,
        cursor: &mut CopyCursor,
    ) -> Result<usize> {
        if self.channel.rst_pending[self.side].swap(false, Ordering::AcqRel) {
            return Err(errno!(ECONNRESET, "the connection is reset"));
        }

        let want = reader.sum_lens();
        if want == 0 {
            let ring = self.channel.tx_ring(self.side).lock();
            if ring.rst {
                return Err(errno!(ECONNRESET, "the connection is reset"));
            }
            if ring.writer_closed || ring.reader_closed {
                return Err(errno!(EPIPE, "the connection is closed"));
            }
            return Ok(0);
        }

        // Small-write fast path (e.g. Redis commands): coalesce directly into
        // the back chunk when space is available, avoiding a chunk-pool trip.
        if want <= SMALL_WRITE_THRESHOLD {
            let mut ring = self.channel.tx_ring(self.side).lock();
            if ring.rst {
                return Err(errno!(ECONNRESET, "the connection is reset"));
            }
            if ring.writer_closed || ring.reader_closed {
                return Err(errno!(EPIPE, "the connection is closed"));
            }
            let free = ring.free_space();
            if free == 0 {
                return Err(errno!(EAGAIN, "the send buffer is full"));
            }
            let to_copy = want.min(free);
            let was_empty = ring.is_empty();
            if let Some(back) = ring.chunks.back_mut()
                && back.tail_space() >= to_copy
            {
                let wp = back.write_pos;
                let n = match cursor.send(reader, &mut back.buf[wp..wp + to_copy]) {
                    Ok(n) => n,
                    Err((err, _)) => return Err(err.into()),
                };
                back.write_pos += n;
                ring.len += n;
                drop(ring);
                reader.skip_some(n);
                if was_empty && n > 0 {
                    self.channel.notify_peer(self.side, IoEvents::IN);
                }
                return Ok(n);
            }
        }

        // Lock-free copy path: check space under lock, copy user bytes into a
        // pooled 128 KiB chunk WITHOUT holding the channel lock, then enqueue.
        let max_copy = {
            let ring = self.channel.tx_ring(self.side).lock();
            if ring.rst {
                return Err(errno!(ECONNRESET, "the connection is reset"));
            }
            if ring.writer_closed || ring.reader_closed {
                return Err(errno!(EPIPE, "the connection is closed"));
            }
            let free = ring.free_space();
            if free == 0 {
                return Err(errno!(EAGAIN, "the send buffer is full"));
            }
            want.min(free).min(CHUNK_CAP)
        };

        let mut buf = alloc_chunk_buf();
        let copied = match cursor.send(reader, &mut buf[..max_copy]) {
            Ok(n) => n,
            Err((err, _)) => {
                recycle_chunk_buf(buf);
                return Err(err.into());
            }
        };
        if copied == 0 {
            recycle_chunk_buf(buf);
            return Ok(0);
        }

        let was_empty = {
            let mut ring = self.channel.tx_ring(self.side).lock();
            if ring.rst {
                drop(ring);
                recycle_chunk_buf(buf);
                return Err(errno!(ECONNRESET, "the connection is reset"));
            }
            if ring.writer_closed || ring.reader_closed {
                drop(ring);
                recycle_chunk_buf(buf);
                return Err(errno!(EPIPE, "the connection is closed"));
            }
            let was_empty = ring.is_empty();
            ring.chunks.push_back(Chunk::new(buf, copied));
            ring.len += copied;
            was_empty
        };

        reader.skip_some(copied);
        if was_empty {
            self.channel.notify_peer(self.side, IoEvents::IN);
        }
        Ok(copied)
    }

    pub(super) fn try_recv(
        &self,
        writer: &mut dyn MultiWrite,
        flags: RecvFlags,
        cursor: &mut CopyCursor,
    ) -> Result<usize> {
        let peek = flags.contains(RecvFlags::MSG_PEEK);
        let trunc = flags.contains(RecvFlags::MSG_TRUNC);
        let want = writer.sum_lens();

        // Fast path: non-peek, non-trunc — pop one or more whole chunks under
        // the lock and copy to user space WITHOUT holding the channel lock.
        if !peek && !trunc {
            let (popped, was_full) = {
                let mut ring = self.channel.rx_ring(self.side).lock();
                if ring.is_empty() {
                    if self.channel.rst_pending[self.side].swap(false, Ordering::AcqRel) {
                        return Err(errno!(ECONNRESET, "the connection is reset"));
                    }
                    if ring.reader_closed || ring.writer_closed || ring.rst {
                        return Ok(0);
                    }
                    return Err(errno!(EAGAIN, "the receive buffer is empty"));
                }

                let was_full = ring.is_full();
                if let Some(front) = ring.chunks.front()
                    && front.len() <= want
                {
                    let chunk = ring.chunks.pop_front().unwrap();
                    ring.len -= chunk.len();
                    (Some(chunk), was_full)
                } else {
                    (None, was_full)
                }
            };

            if let Some(mut chunk) = popped {
                let total = match cursor.recv(writer, &chunk.buf[chunk.read_pos..chunk.write_pos]) {
                    Ok(n) => {
                        chunk.read_pos += n;
                        n
                    }
                    Err((err, _)) => {
                        // Put the uncopied chunk back at the front.
                        let mut ring = self.channel.rx_ring(self.side).lock();
                        ring.len += chunk.len();
                        ring.chunks.push_front(chunk);
                        return Err(err.into());
                    }
                };
                if chunk.len() > 0 {
                    let mut ring = self.channel.rx_ring(self.side).lock();
                    ring.len += chunk.len();
                    ring.chunks.push_front(chunk);
                }
                writer.skip_some(total);
                if was_full && total > 0 {
                    self.channel.notify_peer(self.side, IoEvents::OUT);
                }
                return Ok(total);
            }
        }

        // Slow/partial/peek/trunc path: operate under the lock.
        let (received, was_full) = {
            let mut ring = self.channel.rx_ring(self.side).lock();
            if ring.is_empty() {
                if self.channel.rst_pending[self.side].swap(false, Ordering::AcqRel) {
                    return Err(errno!(ECONNRESET, "the connection is reset"));
                }
                if ring.reader_closed || ring.writer_closed || ring.rst {
                    return Ok(0);
                }
                return Err(errno!(EAGAIN, "the receive buffer is empty"));
            }

            let was_full = ring.is_full();
            let mut total = 0usize;
            if trunc {
                let mut rem = want.min(ring.len);
                total = rem;
                if !peek {
                    ring.len -= rem;
                    while rem > 0 {
                        let front = ring.chunks.front_mut().unwrap();
                        let take = rem.min(front.len());
                        front.read_pos += take;
                        rem -= take;
                        if front.len() == 0 {
                            ring.chunks.pop_front();
                        }
                    }
                }
            } else if peek {
                let mut rem = want;
                for chunk in &ring.chunks {
                    if rem == 0 {
                        break;
                    }
                    let slice = &chunk.buf[chunk.read_pos..chunk.write_pos];
                    let take = rem.min(slice.len());
                    match cursor.recv(writer, &slice[..take]) {
                        Ok(n) => {
                            total += n;
                            rem -= n;
                            if n < take {
                                break;
                            }
                        }
                        Err((err, _)) if total == 0 => return Err(err.into()),
                        Err(_) => break,
                    }
                }
            } else {
                // Partial read from the front chunk (`want < front.len()`).
                let (n, empty_after) = {
                    let front = ring.chunks.front_mut().unwrap();
                    let take = want.min(front.len());
                    match cursor.recv(writer, &front.buf[front.read_pos..front.read_pos + take]) {
                        Ok(n) => {
                            front.read_pos += n;
                            (n, front.len() == 0)
                        }
                        Err((err, _)) => return Err(err.into()),
                    }
                };
                total = n;
                ring.len -= n;
                if empty_after {
                    ring.chunks.pop_front();
                }
            }
            (total, was_full)
        };

        writer.skip_some(received);
        if !peek && was_full && received > 0 {
            self.channel.notify_peer(self.side, IoEvents::OUT);
        }
        Ok(received)
    }

    pub(super) fn shutdown(&self, cmd: SockShutdownCmd) {
        if cmd.shut_read() {
            let mut rx = self.channel.rx_ring(self.side).lock();
            rx.reader_closed = true;
            drop(rx);
            self.channel
                .notify_peer(self.side, IoEvents::OUT | IoEvents::HUP);
        }
        if cmd.shut_write() {
            let mut tx = self.channel.tx_ring(self.side).lock();
            tx.writer_closed = true;
            drop(tx);
            self.channel
                .notify_peer(self.side, IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP);
        }
    }

    pub(super) fn close(&self, force_rst: bool) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let had_unread = {
            let mut rx = self.channel.rx_ring(self.side).lock();
            rx.reader_closed = true;
            let unread = !rx.is_empty();
            if force_rst || unread {
                rx.rst = true;
            }
            unread
        };
        let send_rst = force_rst || had_unread;
        {
            let mut tx = self.channel.tx_ring(self.side).lock();
            tx.writer_closed = true;
            if send_rst {
                tx.rst = true;
            }
        }
        if send_rst {
            self.channel.rst_pending[1 - self.side].store(true, Ordering::Release);
            self.channel.notify_peer(
                self.side,
                IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP | IoEvents::HUP | IoEvents::ERR,
            );
        } else {
            self.channel.notify_peer(
                self.side,
                IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP | IoEvents::HUP,
            );
        }
        *self.channel.pollees[self.side].lock() = None;
    }

    pub(super) fn check_io_events(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        {
            let rx = self.channel.rx_ring(self.side).lock();
            let rx_closed = rx.reader_closed || rx.writer_closed || rx.rst;
            if rx_closed {
                events |= IoEvents::IN | IoEvents::RDHUP;
            } else if !rx.is_empty() {
                events |= IoEvents::IN;
            }
            if rx.rst {
                events |= IoEvents::ERR;
            }
        }
        {
            let tx = self.channel.tx_ring(self.side).lock();
            let tx_closed = tx.writer_closed || tx.reader_closed || tx.rst;
            if tx_closed || !tx.is_full() {
                events |= IoEvents::OUT;
            }
            if tx_closed && events.contains(IoEvents::RDHUP) {
                events |= IoEvents::HUP;
            }
            if tx.rst {
                events |= IoEvents::ERR;
            }
        }
        if self.channel.rst_pending[self.side].load(Ordering::Relaxed) {
            events |= IoEvents::ERR;
        }
        events
    }

    pub(super) fn test_and_clear_error(&self) -> Option<Error> {
        if self.channel.rst_pending[self.side].swap(false, Ordering::AcqRel) {
            Some(errno!(ECONNRESET, "the connection is reset"))
        } else {
            None
        }
    }
}

impl Drop for LoopbackEnd {
    fn drop(&mut self) {
        self.close(false);
        let mut pairs = PENDING_PAIRS.lock();
        if let Some(existing) = pairs.get(&self.key)
            && Arc::ptr_eq(existing, &self.channel)
            && Arc::strong_count(&self.channel) == 2
        {
            let has_buffered = !self.channel.tx_ring(self.side).lock().is_empty();
            if !has_buffered {
                pairs.remove(&self.key);
            }
        }
    }
}

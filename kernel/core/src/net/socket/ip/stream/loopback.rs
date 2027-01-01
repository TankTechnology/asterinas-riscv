// SPDX-License-Identifier: MPL-2.0

//! Zero-packetization, 100% safe-Rust loopback TCP fast path.
//!
//! When both endpoints of an established TCP connection live on the same
//! loopback interface (`127.0.0.1` / `::1`, `local != remote`), payload bytes
//! flow directly through a pair of chunked queues backed by recycled 128 KiB
//! buffers. Large user-space copies happen *outside* the queue spinlock so
//! sender and receiver run concurrently on separate CPU cores.

use alloc::collections::{BTreeMap, VecDeque};
use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use aster_bigtcp::{
    iface::InterfaceType,
    wire::{IpAddress, IpEndpoint, Ipv4Address, Ipv6Address},
};
use ostd::mm::io::util::HasVmReaderWriter;

use super::copy::CopyCursor;
use crate::{
    events::IoEvents,
    fs::file::{FileLike, InodeHandle},
    net::{
        iface::TcpConnection,
        net_ns::NetNamespace,
        socket::util::{RecvFlags, SockShutdownCmd},
    },
    prelude::*,
    process::signal::Pollee,
    util::{MultiRead, MultiWrite},
    vm::page_cache::CachePage,
};

const CHUNK_CAP: usize = 72 * 1024;
const LOOPBACK_RING_CAP: usize = 1024 * 1024;
const SMALL_WRITE_THRESHOLD: usize = 4096;
const MAX_POOLED_CHUNKS: usize = 128;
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

enum ChunkData {
    Owned(Vec<u8>),
    /// Zero-copy page-cache frames (used by loopback `sendfile` for files > 4 KiB).
    ZeroCopy {
        pages: Vec<CachePage>,
        base_offset: usize,
    },
}

struct Chunk {
    data: ChunkData,
    read_pos: usize,
    write_pos: usize,
}

impl Chunk {
    fn new(buf: Vec<u8>, write_pos: usize) -> Self {
        Self {
            data: ChunkData::Owned(buf),
            read_pos: 0,
            write_pos,
        }
    }

    fn new_zero_copy(pages: Vec<CachePage>, base_offset: usize, len: usize) -> Self {
        Self {
            data: ChunkData::ZeroCopy { pages, base_offset },
            read_pos: 0,
            write_pos: len,
        }
    }

    fn len(&self) -> usize {
        self.write_pos - self.read_pos
    }

    fn tail_space(&self) -> usize {
        match &self.data {
            ChunkData::Owned(buf) => buf.len() - self.write_pos,
            ChunkData::ZeroCopy { .. } => 0,
        }
    }

    fn owned_buf_mut(&mut self) -> Option<&mut Vec<u8>> {
        match &mut self.data {
            ChunkData::Owned(buf) => Some(buf),
            ChunkData::ZeroCopy { .. } => None,
        }
    }

    /// Copies up to `max_len` bytes starting at `offset` (relative to `read_pos`)
    /// directly into `writer` via `cursor`.
    fn copy_out_at(
        &self,
        rel_offset: usize,
        max_len: usize,
        writer: &mut dyn MultiWrite,
        cursor: &mut CopyCursor,
    ) -> Result<usize, (ostd::Error, usize)> {
        let start = self.read_pos + rel_offset;
        let avail = self.write_pos.saturating_sub(start).min(max_len);
        if avail == 0 {
            return Ok(0);
        }
        match &self.data {
            ChunkData::Owned(buf) => cursor.recv(writer, &buf[start..start + avail]),
            ChunkData::ZeroCopy { pages, base_offset } => {
                let mut copied = 0usize;
                while copied < avail {
                    let abs = base_offset + start + copied;
                    let page_idx = abs / PAGE_SIZE;
                    let in_page = abs % PAGE_SIZE;
                    let step = (avail - copied).min(PAGE_SIZE - in_page);
                    let mut reader = pages[page_idx].reader();
                    reader.skip(in_page);
                    reader.limit(step);
                    match cursor.recv_reader(writer, &mut reader) {
                        Ok(n) => {
                            copied += n;
                            if n < step {
                                break;
                            }
                        }
                        Err((err, n)) => return Err((err, copied + n)),
                    }
                }
                Ok(copied)
            }
        }
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        if let ChunkData::Owned(buf) = &mut self.data {
            let owned = core::mem::take(buf);
            recycle_chunk_buf(owned);
        }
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
    /// Receiver-private active front chunk per side. Lock order: `rx_fronts[side]`
    /// BEFORE `rx_ring(side)`. Senders never touch `rx_fronts`, so large or
    /// partial user-space reads run concurrently with sends without spinlock
    /// contention.
    rx_fronts: [SpinLock<Option<Chunk>>; 2],
    pollees: [SpinLock<Option<Pollee>>; 2],
    /// Sticky `ECONNRESET` reported once per side.
    rst_pending: [AtomicBool; 2],
}

impl LoopbackChannel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ring_0_to_1: SpinLock::new(DirQueue::new()),
            ring_1_to_0: SpinLock::new(DirQueue::new()),
            rx_fronts: [SpinLock::new(None), SpinLock::new(None)],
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

static NEXT_DIRECT_PORT: AtomicU16 = AtomicU16::new(49152);

fn alloc_direct_ephemeral_port() -> u16 {
    loop {
        let p = NEXT_DIRECT_PORT.fetch_add(1, Ordering::Relaxed);
        if p >= 49152 {
            return p;
        }
        let _ = NEXT_DIRECT_PORT.compare_exchange(
            p.wrapping_add(1),
            49152,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

fn is_loopback_ip(addr: IpAddress) -> bool {
    match addr {
        IpAddress::Ipv4(v4) => v4.is_loopback(),
        IpAddress::Ipv6(v6) => v6.is_loopback(),
    }
}

fn is_unspecified_ip(addr: IpAddress) -> bool {
    match addr {
        IpAddress::Ipv4(v4) => v4.is_unspecified(),
        IpAddress::Ipv6(v6) => v6.is_unspecified(),
    }
}

fn unspecified_for(addr: IpAddress) -> IpAddress {
    match addr {
        IpAddress::Ipv4(_) => IpAddress::Ipv4(Ipv4Address::UNSPECIFIED),
        IpAddress::Ipv6(_) => IpAddress::Ipv6(Ipv6Address::UNSPECIFIED),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DirectListenerKey {
    net_ns_ptr: usize,
    ep: EndpointKey,
}

pub(super) struct DirectPendingConn {
    pub(super) loopback: LoopbackEnd,
    pub(super) local_endpoint: IpEndpoint,
    pub(super) remote_endpoint: IpEndpoint,
}

struct DirectListenerEntry {
    queue: SpinLock<VecDeque<DirectPendingConn>>,
    backlog: usize,
    pollee: Pollee,
    closed: AtomicBool,
}

static DIRECT_LISTENERS: SpinLock<BTreeMap<DirectListenerKey, Arc<DirectListenerEntry>>> =
    SpinLock::new(BTreeMap::new());

pub(super) struct DirectListenerGuard {
    key: DirectListenerKey,
    entry: Arc<DirectListenerEntry>,
}

impl DirectListenerGuard {
    pub(super) fn try_pop(&self) -> Option<DirectPendingConn> {
        self.entry.queue.lock().pop_front()
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.entry.queue.lock().is_empty()
    }
}

impl Drop for DirectListenerGuard {
    fn drop(&mut self) {
        self.entry.closed.store(true, Ordering::Release);
        {
            let mut map = DIRECT_LISTENERS.lock();
            if let Some(existing) = map.get(&self.key)
                && Arc::ptr_eq(existing, &self.entry)
            {
                map.remove(&self.key);
            }
        }
        let mut q = self.entry.queue.lock();
        while let Some(pending) = q.pop_front() {
            pending.loopback.close(true);
        }
    }
}

pub(super) fn register_direct_listener(
    net_ns: &Arc<NetNamespace>,
    local_ep: IpEndpoint,
    backlog: usize,
    pollee: Pollee,
) -> Option<DirectListenerGuard> {
    if !is_loopback_ip(local_ep.addr) && !is_unspecified_ip(local_ep.addr) {
        return None;
    }
    let key = DirectListenerKey {
        net_ns_ptr: Arc::as_ptr(net_ns) as usize,
        ep: EndpointKey::from(local_ep),
    };
    let entry = Arc::new(DirectListenerEntry {
        queue: SpinLock::new(VecDeque::new()),
        backlog: backlog.max(1),
        pollee,
        closed: AtomicBool::new(false),
    });
    DIRECT_LISTENERS.lock().insert(key, entry.clone());
    Some(DirectListenerGuard { key, entry })
}

/// Directly pairs a loopback `connect()` with a registered local `ListenStream`,
/// bypassing `smoltcp` socket buffer allocation (512 KiB/conn), 3-way SYN/ACK
/// packetization, and `TIME_WAIT` teardown.
pub(super) fn try_direct_connect(
    net_ns: &Arc<NetNamespace>,
    remote_ep: IpEndpoint,
    explicit_local_ep: Option<IpEndpoint>,
) -> Option<(LoopbackEnd, IpEndpoint, IpEndpoint)> {
    if !is_loopback_ip(remote_ep.addr) || remote_ep.port == 0 {
        return None;
    }
    if let Some(local) = explicit_local_ep
        && !is_loopback_ip(local.addr)
        && !is_unspecified_ip(local.addr)
    {
        return None;
    }
    let net_ns_ptr = Arc::as_ptr(net_ns) as usize;
    let exact_key = DirectListenerKey {
        net_ns_ptr,
        ep: EndpointKey::from(remote_ep),
    };
    let wild_key = DirectListenerKey {
        net_ns_ptr,
        ep: EndpointKey::from(IpEndpoint::new(
            unspecified_for(remote_ep.addr),
            remote_ep.port,
        )),
    };
    let entry = {
        let map = DIRECT_LISTENERS.lock();
        map.get(&exact_key)
            .or_else(|| map.get(&wild_key))
            .cloned()?
    };
    if entry.closed.load(Ordering::Acquire) {
        return None;
    }
    let client_port = explicit_local_ep
        .map(|ep| ep.port)
        .filter(|&p| p != 0)
        .unwrap_or_else(alloc_direct_ephemeral_port);
    let client_ep = IpEndpoint::new(remote_ep.addr, client_port);
    let (client_lb, server_lb) = LoopbackEnd::new_pair();
    {
        let mut q = entry.queue.lock();
        if entry.closed.load(Ordering::Acquire) || q.len() >= entry.backlog {
            return None;
        }
        q.push_back(DirectPendingConn {
            loopback: server_lb,
            local_endpoint: remote_ep,
            remote_endpoint: client_ep,
        });
    }
    entry.pollee.notify(IoEvents::IN);
    Some((client_lb, client_ep, remote_ep))
}

pub(super) struct LoopbackEnd {
    channel: Arc<LoopbackChannel>,
    side: usize,
    key: Option<PairKey>,
    closed: AtomicBool,
}

pub(super) struct LoopbackTxHandle {
    channel: Arc<LoopbackChannel>,
    side: usize,
}

impl LoopbackTxHandle {
    /// Zero-bounce `sendfile` fast path: reads directly from `in_file` into a
    /// recycled 128 KiB loopback chunk (1 copy instead of 2).
    ///
    /// Called with preemption enabled (after dropping `StreamSocket::state`) so
    /// `in_file.read_bytes_at` may safely acquire sleeping VFS/page-cache locks.
    pub(super) fn try_sendfile_from(
        &self,
        in_file: &dyn FileLike,
        offset: Option<usize>,
        count: usize,
    ) -> Result<usize> {
        if self.channel.rst_pending[self.side].swap(false, Ordering::AcqRel) {
            return Err(errno!(ECONNRESET, "the connection is reset"));
        }
        if count == 0 {
            let ring = self.channel.tx_ring(self.side).lock();
            if ring.rst {
                return Err(errno!(ECONNRESET, "the connection is reset"));
            }
            if ring.writer_closed || ring.reader_closed {
                return Err(errno!(EPIPE, "the connection is closed"));
            }
            return Ok(0);
        }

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
            count.min(free).min(CHUNK_CAP)
        };

        // Small-file fast path (e.g. Nginx 4 KiB responses): read into a stack
        // buffer and coalesce directly behind the HTTP response header in the
        // existing back chunk, avoiding a 128 KiB chunk-pool trip and letting
        // the peer receive header + body in a single `read()` syscall.
        if max_copy <= SMALL_WRITE_THRESHOLD {
            let mut stack_buf = [0u8; SMALL_WRITE_THRESHOLD];
            let read_res = if let Some(off) = offset {
                in_file.read_bytes_at(off, &mut stack_buf[..max_copy])
            } else {
                in_file.read_bytes(&mut stack_buf[..max_copy])
            };
            let read_len = match read_res {
                Ok(0) => return Ok(0),
                Ok(n) => n,
                Err(e) => return Err(e),
            };

            let was_empty = {
                let mut ring = self.channel.tx_ring(self.side).lock();
                if ring.rst {
                    return Err(errno!(ECONNRESET, "the connection is reset"));
                }
                if ring.writer_closed || ring.reader_closed {
                    return Err(errno!(EPIPE, "the connection is closed"));
                }
                let was_empty = ring.is_empty();
                if let Some(back) = ring.chunks.back_mut()
                    && back.tail_space() >= read_len
                {
                    let wp = back.write_pos;
                    back.owned_buf_mut().unwrap()[wp..wp + read_len]
                        .copy_from_slice(&stack_buf[..read_len]);
                    back.write_pos += read_len;
                    ring.len += read_len;
                } else {
                    let mut buf = alloc_chunk_buf();
                    buf[..read_len].copy_from_slice(&stack_buf[..read_len]);
                    ring.chunks.push_back(Chunk::new(buf, read_len));
                    ring.len += read_len;
                }
                was_empty
            };

            if was_empty {
                self.channel.notify_peer(self.side, IoEvents::IN);
            }
            return Ok(read_len);
        }

        // True zero-copy page-cache fast path (for files > 4 KiB, e.g. Nginx
        // 64 KiB `sendfile`): attaches refcounted `CachePage` frames directly
        // into the loopback ring without copying payload bytes in `sendfile`.
        if let Some(off) = offset
            && let Some(inode_handle) = in_file.downcast_ref::<InodeHandle>()
        {
            let inode = inode_handle.path().inode();
            if let Some(vmo) = inode.page_cache() {
                let file_size = inode.size();
                let avail = file_size.saturating_sub(off).min(max_copy);
                if avail == 0 {
                    return Ok(0);
                }
                let start_page = off / PAGE_SIZE;
                let end_page = (off + avail).div_ceil(PAGE_SIZE);
                let num_pages = end_page - start_page;
                let pages = vmo.collect_pages_for_zero_copy(start_page, num_pages)?;
                let was_empty = {
                    let mut ring = self.channel.tx_ring(self.side).lock();
                    if ring.rst {
                        return Err(errno!(ECONNRESET, "the connection is reset"));
                    }
                    if ring.writer_closed || ring.reader_closed {
                        return Err(errno!(EPIPE, "the connection is closed"));
                    }
                    let was_empty = ring.is_empty();
                    ring.chunks
                        .push_back(Chunk::new_zero_copy(pages, off % PAGE_SIZE, avail));
                    ring.len += avail;
                    was_empty
                };
                if was_empty {
                    self.channel.notify_peer(self.side, IoEvents::IN);
                }
                return Ok(avail);
            }
        }

        let mut buf = alloc_chunk_buf();
        let read_res = if let Some(off) = offset {
            in_file.read_bytes_at(off, &mut buf[..max_copy])
        } else {
            in_file.read_bytes(&mut buf[..max_copy])
        };
        let read_len = match read_res {
            Ok(0) => {
                recycle_chunk_buf(buf);
                return Ok(0);
            }
            Ok(n) => n,
            Err(e) => {
                recycle_chunk_buf(buf);
                return Err(e);
            }
        };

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
            ring.chunks.push_back(Chunk::new(buf, read_len));
            ring.len += read_len;
            was_empty
        };

        if was_empty {
            self.channel.notify_peer(self.side, IoEvents::IN);
        }
        Ok(read_len)
    }
}

impl LoopbackEnd {
    pub(super) fn tx_handle(&self) -> LoopbackTxHandle {
        LoopbackTxHandle {
            channel: self.channel.clone(),
            side: self.side,
        }
    }

    pub(super) fn new_pair() -> (Self, Self) {
        let channel = LoopbackChannel::new();
        (
            Self {
                channel: channel.clone(),
                side: 0,
                key: None,
                closed: AtomicBool::new(false),
            },
            Self {
                channel,
                side: 1,
                key: None,
                closed: AtomicBool::new(false),
            },
        )
    }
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
            key: Some(key),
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
                let n = match cursor
                    .send(reader, &mut back.owned_buf_mut().unwrap()[wp..wp + to_copy])
                {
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

        // Fast path: non-peek, non-trunc — drain from the receiver-private
        // `rx_fronts[side]` slot WITHOUT holding `rx_ring(side)` during
        // `copy_to_user`, popping whole chunks from `rx_ring(side)` only when
        // `rx_front` becomes empty (20 ns lock once per 64–128 KiB chunk!).
        // Also seamlessly drains consecutive chunks (e.g. HTTP header + 64 KiB
        // sendfile body) in a single `read()` syscall.
        if !peek && !trunc {
            let mut rx_front = self.channel.rx_fronts[self.side].lock();
            let mut total = 0usize;
            let mut rem = want;
            let mut notify_out = false;

            while rem > 0 {
                if rx_front.is_none() {
                    let mut ring = self.channel.rx_ring(self.side).lock();
                    if let Some(chunk) = ring.chunks.pop_front() {
                        let was_full = ring.is_full();
                        ring.len -= chunk.len();
                        if was_full {
                            notify_out = true;
                        }
                        *rx_front = Some(chunk);
                    } else {
                        if total > 0 {
                            break;
                        }
                        if self.channel.rst_pending[self.side].swap(false, Ordering::AcqRel) {
                            return Err(errno!(ECONNRESET, "the connection is reset"));
                        }
                        if ring.reader_closed || ring.writer_closed || ring.rst {
                            return Ok(0);
                        }
                        return Err(errno!(EAGAIN, "the receive buffer is empty"));
                    }
                }

                let chunk = rx_front.as_mut().unwrap();
                let take = rem.min(chunk.len());
                match chunk.copy_out_at(0, take, writer, cursor) {
                    Ok(n) => {
                        chunk.read_pos += n;
                        total += n;
                        rem -= n;
                        if chunk.len() == 0 {
                            *rx_front = None;
                        }
                        if n < take {
                            break;
                        }
                    }
                    Err((err, _)) => {
                        if total > 0 {
                            break;
                        }
                        return Err(err.into());
                    }
                }
            }

            drop(rx_front);
            writer.skip_some(total);
            if notify_out && total > 0 {
                self.channel.notify_peer(self.side, IoEvents::OUT);
            }
            return Ok(total);
        }

        // Slow/peek/trunc path: lock `rx_front` first, then `rx_ring` (same lock order).
        let mut rx_front = self.channel.rx_fronts[self.side].lock();
        let (received, was_full) = {
            let mut ring = self.channel.rx_ring(self.side).lock();
            if rx_front.is_none() && ring.is_empty() {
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
                let front_len = rx_front.as_ref().map_or(0, Chunk::len);
                let mut rem = want.min(front_len + ring.len);
                total = rem;
                if !peek {
                    if let Some(front) = rx_front.as_mut() {
                        let take = rem.min(front.len());
                        front.read_pos += take;
                        rem -= take;
                        if front.len() == 0 {
                            *rx_front = None;
                        }
                    }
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
                if let Some(front) = rx_front.as_ref() {
                    let take = rem.min(front.len());
                    match front.copy_out_at(0, take, writer, cursor) {
                        Ok(n) => {
                            total += n;
                            rem -= n;
                        }
                        Err((err, _)) => return Err(err.into()),
                    }
                }
                for chunk in &ring.chunks {
                    if rem == 0 {
                        break;
                    }
                    let take = rem.min(chunk.len());
                    match chunk.copy_out_at(0, take, writer, cursor) {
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
                    match front.copy_out_at(0, take, writer, cursor) {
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
        drop(rx_front);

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
            let mut rx_front = self.channel.rx_fronts[self.side].lock();
            let front_unread = rx_front.take().is_some_and(|c| c.len() > 0);
            let mut rx = self.channel.rx_ring(self.side).lock();
            rx.reader_closed = true;
            let unread = front_unread || !rx.is_empty();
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
            let rx_front = self.channel.rx_fronts[self.side].lock();
            let has_front = rx_front.as_ref().is_some_and(|c| c.len() > 0);
            let rx = self.channel.rx_ring(self.side).lock();
            let rx_closed = rx.reader_closed || rx.writer_closed || rx.rst;
            if rx_closed {
                events |= IoEvents::IN | IoEvents::RDHUP;
            } else if has_front || !rx.is_empty() {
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
        let Some(key) = self.key else {
            return;
        };
        let mut pairs = PENDING_PAIRS.lock();
        if let Some(existing) = pairs.get(&key)
            && Arc::ptr_eq(existing, &self.channel)
            && Arc::strong_count(&self.channel) == 2
        {
            let has_buffered = !self.channel.tx_ring(self.side).lock().is_empty();
            if !has_buffered {
                pairs.remove(&key);
            }
        }
    }
}

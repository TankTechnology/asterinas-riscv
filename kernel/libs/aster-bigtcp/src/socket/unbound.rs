// SPDX-License-Identifier: MPL-2.0

use alloc::{boxed::Box, vec::Vec};

use aster_softirq::BottomHalfDisabled;
use ostd::sync::SpinLock;

pub(super) type RawTcpSocket = smoltcp::socket::tcp::Socket<'static>;

const MAX_POOLED_TCP_BUFFERS: usize = 64;

static TCP_BUF_POOL: SpinLock<Vec<Vec<u8>>, BottomHalfDisabled> = SpinLock::new(Vec::new());

fn alloc_tcp_buffer(len: usize) -> Option<smoltcp::socket::tcp::SocketBuffer<'static>> {
    {
        let mut pool = TCP_BUF_POOL.lock();
        if let Some(pos) = pool.iter().rposition(|b| b.len() == len) {
            let bytes = pool.swap_remove(pos);
            return Some(smoltcp::socket::tcp::SocketBuffer::new(bytes));
        }
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).ok()?;
    bytes.resize(len, 0);
    Some(smoltcp::socket::tcp::SocketBuffer::new(bytes))
}

pub(super) fn new_tcp_socket() -> Option<Box<RawTcpSocket>> {
    // These buffers require large allocations. A fragmented heap can run
    // out of contiguous frames even while it has free memory.
    Box::try_new(RawTcpSocket::new(
        alloc_tcp_buffer(TCP_RECV_BUF_LEN)?,
        alloc_tcp_buffer(TCP_SEND_BUF_LEN)?,
    ))
    .ok()
}

pub(super) fn recycle_tcp_buffers(bufs: (Option<Vec<u8>>, Option<Vec<u8>>)) {
    let (rx, tx) = bufs;
    if rx.is_none() && tx.is_none() {
        return;
    }
    let mut pool = TCP_BUF_POOL.lock();
    for buf in [rx, tx].into_iter().flatten() {
        if pool.len() < MAX_POOLED_TCP_BUFFERS
            && (buf.len() == TCP_RECV_BUF_LEN || buf.len() == TCP_SEND_BUF_LEN)
        {
            pool.push(buf);
        }
    }
}

// TCP socket buffer sizes:
//
// According to
// <https://github.com/torvalds/linux/blob/9852d85ec9d492ebef56dc5f229416c925758edc/include/net/sock.h#L2798-L2806>
// and
// <https://github.com/torvalds/linux/blob/9852d85ec9d492ebef56dc5f229416c925758edc/net/core/sock.c#L286-L287>,
// it seems that the socket buffer should be 256 packets * 256 bytes/packet = 65536 bytes by
// default. However, the loopback MTU is also 65536 bytes, and having the same size for the socket
// buffer and the MTU will cause the implementation of Nagle's algorithm in smoltcp to behave
// abnormally (see <https://github.com/asterinas/asterinas/pull/1396>). So the socket buffer size
// is increased from 64K to 128K.
//
// TODO: Consider allowing user programs to set the socket buffer length via `setsockopt` system calls.
pub const TCP_RECV_BUF_LEN: usize = 65536 * 2;
pub const TCP_SEND_BUF_LEN: usize = 65536 * 2;

// UDP socket memory limits:
pub const UDP_SEND_MEM_LIMIT: usize = 65536;
pub const UDP_RECV_MEM_LIMIT: usize = 65536;

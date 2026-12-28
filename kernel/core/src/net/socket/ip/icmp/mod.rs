// SPDX-License-Identifier: MPL-2.0

//! IPv4 ping sockets. Use the owning network namespace's identifier table
//! and routes. No raw IP, arbitrary ICMP types or caller-supplied identifiers.

use core::sync::atomic::{AtomicU16, Ordering};

use aster_bigtcp::wire::{IpAddress, IpEndpoint, Ipv4Address};

use super::DatagramObserver;
use crate::{
    events::IoEvents,
    fs::file::FileCommon,
    net::{
        iface::IcmpSocketHandle,
        net_ns::{NetNamespace, current_net_ns},
        route,
        socket::{
            Socket, new_socket_common,
            options::SocketOption,
            private::SocketPrivate,
            util::{
                MessageHeader, RecvFlags, RecvOutput, SendFlags, SocketAddr,
                options::{
                    GetSocketLevelOption, SetSocketLevelOption, SocketOptionSet, SocketTimeouts,
                },
            },
        },
    },
    prelude::*,
    process::{
        credentials::capabilities::CapSet,
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable, Pollee},
    },
    security::lsm::hooks as lsm_hooks,
    util::{MultiRead, MultiWrite, net::SockType},
};

static NEXT_IDENT: AtomicU16 = AtomicU16::new(0x8000);

pub(crate) struct IcmpSocket {
    inner: IcmpSocketHandle,

    options: RwLock<SocketOptionSet>,
    timeouts: SocketTimeouts,
    pollee: Pollee,
    net_ns: Arc<NetNamespace>,
    common: FileCommon,
}

impl IcmpSocket {
    pub(crate) fn new(nonblocking: bool) -> Result<Arc<Self>> {
        let net_ns = current_net_ns();
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            net_ns.owner(),
            current_thread!().as_posix_thread().unwrap(),
            CapSet::NET_RAW,
        ))?;
        let pollee = Pollee::new();
        for _ in 0..=u16::MAX {
            let ident = NEXT_IDENT.fetch_add(1, Ordering::Relaxed);
            if ident == 0 {
                continue;
            }
            if let Ok(inner) = IcmpSocketHandle::bind(
                net_ns.loopback().clone(),
                ident,
                DatagramObserver::new(pollee.clone()),
            ) {
                return Ok(Arc::new(Self {
                    inner,
                    options: RwLock::new(SocketOptionSet::new_udp()),
                    timeouts: SocketTimeouts::new(),
                    pollee,
                    net_ns,
                    common: new_socket_common(nonblocking),
                }));
            }
        }
        Err(Error::new(Errno::EAGAIN))
    }

    fn destination(&self, addr: SocketAddr) -> Result<Ipv4Address> {
        let IpAddress::Ipv4(ip) = IpEndpoint::try_from(addr)?.addr else {
            return Err(Error::new(Errno::EAFNOSUPPORT));
        };
        if ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
            || route::is_broadcast_endpoint(&self.net_ns, &IpEndpoint::new(ip.into(), 0))
        {
            return Err(Error::new(Errno::EACCES));
        }
        Ok(ip)
    }
}

impl Pollable for IcmpSocket {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.pollee.poll_with(mask, poller, || {
            if self.inner.can_recv() {
                IoEvents::OUT | IoEvents::IN
            } else {
                IoEvents::OUT
            }
        })
    }
}

impl SocketPrivate for IcmpSocket {
    fn is_nonblocking(&self) -> bool {
        self.common.is_nonblocking()
    }
}

impl Socket for IcmpSocket {
    fn net_ns(&self) -> &NetNamespace {
        &self.net_ns
    }
    fn bind(&self, addr: SocketAddr) -> Result<()> {
        let ep = IpEndpoint::try_from(addr)?;
        if ep.addr != IpAddress::Ipv4(Ipv4Address::UNSPECIFIED) {
            return Err(Error::new(Errno::EADDRNOTAVAIL));
        }
        if ep.port != 0 && ep.port != self.inner.ident() {
            return Err(Error::new(Errno::EADDRINUSE));
        }
        Ok(())
    }
    fn addr(&self) -> Result<SocketAddr> {
        Ok(SocketAddr::IPv4(
            Ipv4Address::UNSPECIFIED,
            self.inner.ident(),
        ))
    }
    fn peer_addr(&self) -> Result<SocketAddr> {
        Ok(SocketAddr::IPv4(
            self.inner.peer().ok_or(Error::new(Errno::ENOTCONN))?,
            0,
        ))
    }
    fn connect(&self, addr: SocketAddr) -> Result<()> {
        let remote = self.destination(addr)?;
        route::lookup_iface(&self.net_ns, remote.into())?;
        self.inner.connect(remote);
        Ok(())
    }
    fn sendmsg(
        &self,
        reader: &mut dyn MultiRead,
        header: MessageHeader,
        flags: SendFlags,
    ) -> Result<usize> {
        if flags.contains(SendFlags::MSG_OOB) || !header.control_messages.is_empty() {
            return Err(Error::new(Errno::EOPNOTSUPP));
        }
        let remote = match header.addr {
            Some(addr) => self.destination(addr)?,
            None => self.inner.peer().ok_or(Error::new(Errno::EDESTADDRREQ))?,
        };
        let iface = route::lookup_iface(&self.net_ns, remote.into())?;
        let size = reader.sum_lens();
        if size < 8 {
            return Err(Error::new(Errno::EINVAL));
        }
        if size > 1480 || size + 20 > iface.mtu() {
            return Err(Error::new(Errno::EMSGSIZE));
        }
        let mut data = vec![0; size];
        if reader.read(&mut VmWriter::from(data.as_mut_slice()))? != size {
            return Err(Error::new(Errno::EFAULT));
        }
        if data[..2] != [8, 0] {
            return Err(Error::new(Errno::EINVAL));
        }
        if !self.inner.send(&iface, remote, data) {
            return Err(Error::new(Errno::ENOBUFS));
        }
        Ok(size)
    }

    fn recvmsg(
        &self,
        writer: &mut dyn MultiWrite,
        flags: RecvFlags,
    ) -> Result<(RecvOutput, MessageHeader)> {
        if flags.contains(RecvFlags::MSG_ERRQUEUE) {
            return Err(Error::new(Errno::EAGAIN));
        }
        let receive = || {
            let reply = self.inner.recv(flags.contains(RecvFlags::MSG_PEEK));
            self.pollee.invalidate();
            reply.ok_or(Error::new(Errno::EAGAIN))
        };
        let (src, data) = if flags.contains(RecvFlags::MSG_DONTWAIT) {
            receive()?
        } else {
            self.block_on(IoEvents::IN, self.timeouts.recv_timeout(), receive)?
        };
        let n = writer.write(&mut VmReader::from(data.as_slice()))?;
        Ok((
            RecvOutput::new_for_packet(flags, n, data.len()),
            MessageHeader::new(Some(SocketAddr::IPv4(src, 0)), Vec::new()),
        ))
    }
    fn get_option(&self, o: &mut dyn SocketOption) -> Result<()> {
        self.options.read().get_option(o, self)
    }
    fn set_option(&self, o: &dyn SocketOption) -> Result<()> {
        let _ = self.options.write().set_option(o, self)?;
        Ok(())
    }
    fn common(&self) -> &FileCommon {
        &self.common
    }
}

impl GetSocketLevelOption for IcmpSocket {
    fn socket_type(&self) -> SockType {
        SockType::SOCK_DGRAM
    }
    fn socket_protocol(&self) -> Option<i32> {
        Some(1)
    }
    fn is_listening(&self) -> bool {
        false
    }
    fn socket_timeouts(&self) -> Option<&SocketTimeouts> {
        Some(&self.timeouts)
    }
}
impl SetSocketLevelOption for IcmpSocket {
    fn socket_timeouts(&self) -> Option<&SocketTimeouts> {
        Some(&self.timeouts)
    }
}
impl Debug for IcmpSocket {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("IcmpSocket")
            .field("ident", &self.inner.ident())
            .finish_non_exhaustive()
    }
}

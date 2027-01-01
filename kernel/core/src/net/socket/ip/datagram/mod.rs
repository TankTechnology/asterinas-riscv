// SPDX-License-Identifier: MPL-2.0

use aster_bigtcp::{socket::NeedIfacePoll, wire::IpEndpoint};
use bound::BoundDatagram;
use unbound::{BindOptions, UnboundDatagram};

use super::{addr::IpAddressFamily, ioctl::ipv4_ioctl};
use crate::{
    events::IoEvents,
    fs::file::FileCommon,
    net::{
        route::is_broadcast_endpoint,
        socket::{
            Socket,
            ip::{
                common::map_unspecified_to_localhost,
                options::{IpOptionSet, Ipv6OptionSet, SetIpLevelOption},
            },
            new_socket_common,
            options::{Error as SocketError, SocketOption, macros::sock_option_mut},
            private::SocketPrivate,
            util::{
                CTimespec, CTimeval, ControlMessage, MessageHeader, RecvFlags, RecvOutput,
                SendFlags, SocketAddr, SocketControlMessage,
                datagram_common::{Inner, select_remote_and_bind_mut},
                options::{
                    GetSocketLevelOption, SetSocketLevelOption, SocketOptionSet, SocketTimeouts,
                },
            },
        },
    },
    prelude::*,
    process::signal::{PollHandle, Pollable, Pollee},
    time::clocks::RealTimeClock,
    util::{MultiRead, MultiWrite, ioctl::RawIoctl, net::SockType},
};

mod bound;
pub(super) mod observer;
mod unbound;

pub(crate) struct DatagramSocket {
    net_ns: Arc<crate::net::net_ns::NetNamespace>,
    // Lock order: `inner` first, `options` second
    inner: Mutex<Inner<UnboundDatagram, BoundDatagram>>,
    family: IpAddressFamily,
    options: RwLock<OptionSet>,
    timeouts: SocketTimeouts,

    pollee: Pollee,
    common: FileCommon,
}

#[derive(Clone, Debug)]
struct OptionSet {
    socket: SocketOptionSet,
    ip: IpOptionSet,
    ipv6: Ipv6OptionSet,
    // TODO: UDP option set
}

impl OptionSet {
    fn new() -> Self {
        let socket = SocketOptionSet::new_udp();
        let ip = IpOptionSet::new_udp();
        let ipv6 = Ipv6OptionSet::new();
        OptionSet { socket, ip, ipv6 }
    }
}

impl DatagramSocket {
    pub(crate) fn new(is_nonblocking: bool, family: IpAddressFamily) -> Arc<Self> {
        let net_ns = crate::net::net_ns::current_net_ns();
        let unbound_datagram = UnboundDatagram::new(net_ns.clone());
        Arc::new(Self {
            net_ns,
            inner: Mutex::new(Inner::Unbound(unbound_datagram)),
            family,
            options: RwLock::new(OptionSet::new()),
            timeouts: SocketTimeouts::new(),
            pollee: Pollee::new(),
            common: new_socket_common(is_nonblocking),
        })
    }

    fn try_recv(
        &self,
        writer: &mut dyn MultiWrite,
        flags: RecvFlags,
    ) -> Result<(RecvOutput, SocketAddr)> {
        let result = {
            let mut inner = self.inner.lock();
            let Inner::Bound(bound_datagram) = &mut *inner else {
                return Err(errno!(EAGAIN, "the socket is not bound"));
            };

            bound_datagram
                .try_recv(writer, flags)
                .map(|(output, remote_endpoint)| {
                    (output, self.family.socket_addr(remote_endpoint))
                })?
        };
        self.pollee.invalidate();

        Ok(result)
    }

    fn try_send(
        &self,
        reader: &mut dyn MultiRead,
        remote: Option<&IpEndpoint>,
        flags: SendFlags,
    ) -> Result<usize> {
        let (sent_bytes, iface_to_poll) = select_remote_and_bind_mut(
            &mut *self.inner.lock(),
            remote,
            |inner| {
                let remote_endpoint = remote.ok_or_else(|| {
                    errno!(EDESTADDRREQ, "the destination address is not specified",)
                })?;
                // Recheck under the binding lock, since setsockopt may have
                // enabled V6ONLY since sendmsg resolved the destination.
                if self.family == IpAddressFamily::IPv6
                    && IpAddressFamily::from(remote_endpoint.addr) == IpAddressFamily::IPv4
                    && self.options.read().ipv6.v6only()
                {
                    return Err(errno!(EAFNOSUPPORT, "IPv4 is disabled on this socket"));
                }
                inner.bind_ephemeral(remote_endpoint, &self.pollee)
            },
            |bound_datagram, remote_endpoint| {
                bound_datagram.check_destination(remote_endpoint)?;
                let sent_bytes = bound_datagram.try_send(reader, remote_endpoint, flags)?;
                let iface_to_poll = bound_datagram.iface().clone();
                Ok((sent_bytes, iface_to_poll))
            },
        )?;

        self.pollee.invalidate();
        iface_to_poll.poll();

        Ok(sent_bytes)
    }
}

impl Pollable for DatagramSocket {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.pollee
            .poll_with(mask, poller, || self.inner.lock().check_io_events())
    }
}

impl SocketPrivate for DatagramSocket {
    fn is_nonblocking(&self) -> bool {
        self.common.is_nonblocking()
    }

    fn protocol_ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        use crate::{dispatch_ioctl, util::ioctl::common_defs::GetNumBytesToRead};

        dispatch_ioctl!(match raw_ioctl {
            cmd @ GetNumBytesToRead => {
                let len = match &mut *self.inner.lock() {
                    Inner::Bound(bound) => bound.peek_len(),
                    Inner::Unbound(_) => 0,
                };
                cmd.write(&(len as i32))?;
                Ok(0)
            }
            // Handle common IPv4/IPv6 ioctl commands.
            // TODO: Handle IPv6 ioctls once UDP sockets support IPv6.
            _ => ipv4_ioctl(&self.net_ns, raw_ioctl),
        })
    }
}

impl Socket for DatagramSocket {
    fn net_ns(&self) -> &crate::net::net_ns::NetNamespace {
        &self.net_ns
    }
    fn bind(&self, socket_addr: SocketAddr) -> Result<()> {
        let endpoint = socket_addr.try_into()?;
        let mut inner = self.inner.lock();
        let options = self.options.read();
        let v6only = options.ipv6.v6only();
        let endpoint = self.family.transport_endpoint(endpoint, v6only)?;
        inner.bind(
            &endpoint,
            &self.pollee,
            BindOptions {
                can_reuse: options.socket.reuse_addr(),
                dual_stack: !v6only,
            },
        )
    }

    fn connect(&self, socket_addr: SocketAddr) -> Result<()> {
        let raw_endpoint = socket_addr.try_into()?;
        let mut inner = self.inner.lock();
        let raw_endpoint = self
            .family
            .transport_endpoint(raw_endpoint, self.options.read().ipv6.v6only())?;
        let endpoint = map_unspecified_to_localhost(raw_endpoint);
        let can_broadcast = self.options.read().socket.broadcast();
        if !can_broadcast && is_broadcast_endpoint(&self.net_ns, &endpoint) {
            return Err(errno!(
                EACCES,
                "connecting to a broadcast address without SO_BROADCAST is not allowed"
            ));
        }

        let target_iface = crate::net::route::lookup_iface(&self.net_ns, endpoint.addr)?;
        let need_rebind = if let Inner::Bound(bound) = &*inner {
            bound.check_destination(&endpoint)?;
            if bound.bound_port().addr().is_unspecified()
                && !Arc::ptr_eq(&target_iface, bound.iface())
            {
                Some(bound.bound_port().port())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(saved_port) = need_rebind {
            // POSIX/Linux: if a UDP socket was bound to INADDR_ANY (0.0.0.0 / ::)
            // before `connect(127.0.0.1)` (e.g. `netperf -t UDP_RR`), re-bind
            // onto the routed output interface (`lo`) so datagrams are routed
            // over loopback instead of the default NIC.
            let can_reuse = self.options.read().socket.reuse_addr();
            let mut ep = super::common::get_ephemeral_endpoint(&self.net_ns, &endpoint)?;
            *inner = Inner::Unbound(UnboundDatagram::new(self.net_ns.clone()));
            ep.port = saved_port;
            if inner
                .bind(
                    &ep,
                    &self.pollee,
                    BindOptions {
                        can_reuse,
                        dual_stack: false,
                    },
                )
                .is_err()
            {
                ep.port = 0;
                inner.bind(
                    &ep,
                    &self.pollee,
                    BindOptions {
                        can_reuse,
                        dual_stack: false,
                    },
                )?;
            }
        }
        inner.connect(&endpoint, &self.pollee)
    }

    fn addr(&self) -> Result<SocketAddr> {
        let endpoint = self
            .inner
            .lock()
            .addr()
            .unwrap_or_else(|| self.family.unspecified_endpoint());

        Ok(self.family.socket_addr(endpoint))
    }

    fn peer_addr(&self) -> Result<SocketAddr> {
        let endpoint = *self
            .inner
            .lock()
            .peer_addr()
            .ok_or_else(|| errno!(ENOTCONN, "the socket is not connected"))?;

        Ok(self.family.socket_addr(endpoint))
    }

    fn sendmsg(
        &self,
        reader: &mut dyn MultiRead,
        message_header: MessageHeader,
        flags: SendFlags,
    ) -> Result<usize> {
        if reader.sum_lens() > u16::MAX as usize {
            return Err(errno!(EMSGSIZE, "the message is too large"));
        }
        if flags.contains(SendFlags::MSG_OOB) {
            return Err(errno!(EOPNOTSUPP, "UDP does not support urgent data"));
        }
        // TODO: Deal with flags
        if !flags.is_all_supported() {
            warn!("unsupported flags: {:?}", flags);
        }

        let MessageHeader {
            addr,
            control_messages,
        } = message_header;

        let endpoint = match addr {
            Some(addr) => Some(
                self.family
                    .transport_endpoint(addr.try_into()?, self.options.read().ipv6.v6only())?,
            ),
            None => None,
        };

        if let Some(endpoint) = endpoint.as_ref() {
            crate::net::route::lookup_iface(
                &self.net_ns,
                map_unspecified_to_localhost(*endpoint).addr,
            )?;
            let can_broadcast = self.options.read().socket.broadcast();
            if !can_broadcast && is_broadcast_endpoint(&self.net_ns, endpoint) {
                return Err(errno!(
                    EACCES,
                    "sending to a broadcast address without SO_BROADCAST is not allowed"
                ));
            }
        }

        if !control_messages.is_empty() {
            // TODO: Support sending control message
            warn!("sending control message is not supported");
        }

        self.block_on(IoEvents::OUT, self.timeouts.send_timeout(), || {
            self.try_send(reader, endpoint.as_ref(), flags)
        })
    }

    fn recvmsg(
        &self,
        writer: &mut dyn MultiWrite,
        flags: RecvFlags,
    ) -> Result<(RecvOutput, MessageHeader)> {
        // Never consume ordinary data when a separate queue is requested.
        if flags.contains(RecvFlags::MSG_ERRQUEUE) {
            return Err(errno!(EAGAIN, "the socket error queue is empty"));
        }
        // TODO: Deal with flags
        if !flags.is_all_supported() {
            warn!("unsupported flags: {:?}", flags);
        }

        let (output, peer_addr) = if flags.contains(RecvFlags::MSG_DONTWAIT) {
            self.try_recv(writer, flags)?
        } else {
            self.block_on(IoEvents::IN, self.timeouts.recv_timeout(), || {
                self.try_recv(writer, flags)
            })?
        };

        let control_messages = {
            let options = self.options.read();
            let socket = &options.socket;
            if socket.timestamp() || socket.timestamp_ns() {
                let elapsed = RealTimeClock::get().read_time();
                let sec = elapsed.as_secs() as i64;
                let nsec = elapsed.subsec_nanos() as i64;
                let mut messages = Vec::new();
                if socket.timestamp() {
                    messages.push(ControlMessage::Socket(SocketControlMessage::Timestamp(
                        CTimeval {
                            sec,
                            usec: nsec / 1000,
                        },
                    )));
                }
                if socket.timestamp_ns() {
                    messages.push(ControlMessage::Socket(SocketControlMessage::TimestampNs(
                        CTimespec { sec, nsec },
                    )));
                }
                messages
            } else {
                Vec::new()
            }
        };

        let message_header = MessageHeader::new(Some(peer_addr), control_messages);

        Ok((output, message_header))
    }

    fn get_option(&self, option: &mut dyn SocketOption) -> Result<()> {
        sock_option_mut!(match option {
            socket_errors @ SocketError => {
                // TODO: Support socket errors for UDP sockets
                socket_errors.set(None);
                return Ok(());
            }
            socket_domain @ crate::net::socket::options::SockDomain => {
                let domain = match self.family {
                    IpAddressFamily::IPv4 => 2,  // AF_INET
                    IpAddressFamily::IPv6 => 10, // AF_INET6
                };
                socket_domain.set(domain);
                return Ok(());
            }
            socket_protocol @ crate::net::socket::options::SockProtocol => {
                socket_protocol.set(17); // IPPROTO_UDP
                return Ok(());
            }
            _ => (),
        });

        let inner = self.inner.lock();
        let options = self.options.read();

        // Deal with socket-level options
        match options
            .socket
            .get_option(option, &(&*inner, &self.timeouts))
        {
            Err(err) if err.error() == Errno::ENOPROTOOPT => (),
            res => return res,
        }

        // Deal with IP-level options
        match options.ip.get_option(option) {
            Err(err) if err.error() == Errno::ENOPROTOOPT => {
                if self.family == IpAddressFamily::IPv6 {
                    options.ipv6.get_option(option)
                } else {
                    Err(err)
                }
            }
            res => res,
        }
    }

    fn set_option(&self, option: &dyn SocketOption) -> Result<()> {
        let inner = self.inner.lock();
        let mut options = self.options.write();

        // Deal with socket-level options
        let need_iface_poll = match options
            .socket
            .set_option(option, &(&*inner, &self.timeouts))
        {
            Err(err) if err.error() == Errno::ENOPROTOOPT => {
                // Deal with IP-level options
                match options.ip.set_option(option, &*inner) {
                    Err(err) if err.error() == Errno::ENOPROTOOPT => {
                        if self.family == IpAddressFamily::IPv6 {
                            let is_bound = matches!(&*inner, Inner::Bound(_));
                            options.ipv6.set_option(option, is_bound)?;
                            NeedIfacePoll::FALSE
                        } else {
                            return Err(err);
                        }
                    }
                    Err(err) => return Err(err),
                    Ok(need_iface_poll) => need_iface_poll,
                }
            }
            Err(err) => return Err(err),
            Ok(need_iface_poll) => need_iface_poll,
        };

        let iface_to_poll = need_iface_poll
            .then(|| match &*inner {
                Inner::Unbound(_) => None,
                Inner::Bound(bound_datagram) => Some(bound_datagram.iface().clone()),
            })
            .flatten();

        drop(inner);
        drop(options);

        if let Some(iface) = iface_to_poll {
            iface.poll();
        }

        Ok(())
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }
}

impl GetSocketLevelOption for (&Inner<UnboundDatagram, BoundDatagram>, &SocketTimeouts) {
    fn socket_type(&self) -> SockType {
        SockType::SOCK_DGRAM
    }

    fn socket_protocol(&self) -> Option<i32> {
        Some(crate::util::net::Protocol::IPPROTO_UDP as i32)
    }

    fn is_listening(&self) -> bool {
        false
    }

    fn socket_timeouts(&self) -> Option<&SocketTimeouts> {
        Some(self.1)
    }
}

impl SetSocketLevelOption for (&Inner<UnboundDatagram, BoundDatagram>, &SocketTimeouts) {
    fn set_reuse_addr(&self, reuse_addr: bool) {
        let Inner::Bound(bound) = self.0 else {
            return;
        };

        bound.bound_port().set_can_reuse(reuse_addr);
    }

    fn socket_timeouts(&self) -> Option<&SocketTimeouts> {
        Some(self.1)
    }
}

impl SetIpLevelOption for Inner<UnboundDatagram, BoundDatagram> {
    fn set_hdrincl(&self, _hdrincl: bool) -> Result<()> {
        Err(errno!(
            ENOPROTOOPT,
            "IP_HDRINCL cannot be set on UDP sockets"
        ))
    }
}

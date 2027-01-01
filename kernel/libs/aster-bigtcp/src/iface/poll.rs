// SPDX-License-Identifier: MPL-2.0

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use ostd::mm::{Infallible, VmReader};
use spin::Once;

/// Kernel callback invoked for incoming IPv4 packets before local delivery or unreachable drop.
///
/// Arguments: `(in_iface_index, is_local_dst, raw_ipv4_packet)`.
/// Returns `true` if the packet was forwarded/consumed by NAT and must not be delivered locally.
pub type Ipv4ForwardHook = fn(u32, bool, &[u8]) -> bool;

static IPV4_FORWARD_HOOK: Once<Ipv4ForwardHook> = Once::new();
static IPV4_FORWARD_ENABLED: AtomicBool = AtomicBool::new(false);

/// Registers the kernel IPv4 forwarding / NAT hook.
pub fn register_ipv4_forward_hook(hook: Ipv4ForwardHook) {
    IPV4_FORWARD_HOOK.call_once(|| hook);
}

/// Updates the fast-path flag indicating whether IPv4 forwarding is enabled.
pub fn set_ipv4_forward_enabled(enabled: bool) {
    IPV4_FORWARD_ENABLED.store(enabled, Ordering::Relaxed);
}
use smoltcp::{
    phy::ChecksumCapabilities,
    storage::SliceLike,
    wire::{
        IPV4_HEADER_LEN, IPV4_MIN_MTU, Icmpv4DstUnreachable, IpAddress, IpProtocol, IpRepr,
        Ipv4Address, Ipv4Repr, TcpControl, TcpRepr, UDP_HEADER_LEN, UdpRepr,
    },
};

use super::{
    common::{IfaceCommon, PhyProcessResult, PollPhy, TxPacketWithDst},
    packet_slice::PacketSlice,
    poll_iface::PollableIfaceMut,
    wire::{
        icmp,
        ip::{self, IpReprWithLen},
        tcp, udp,
    },
};
use crate::{
    define_boolean_value,
    device::{AnyNetworkDevice, NetError},
    ext::Ext,
    iface::poll_iface::IsUnicast,
    packet::{ApplicationLayer, LinkLayer, NetworkLayer, RxPacket, TransportLayer, TxPacket},
    socket::{TcpConnectionBg, TcpProcessResult, UdpProcessResult},
    socket_table::{ConnectionKey, ListenerKey, SocketTable},
};

pub(super) struct PollContext<'a, E: Ext> {
    iface: PollableIfaceMut<'a, E>,
    sockets: &'a SocketTable<E>,
    common: &'a IfaceCommon<E>,
    actions: &'a mut Vec<SocketTableAction<E>>,
}

/// Socket table actions such as adding or removing TCP connections.
///
/// Note that they must be performed in order. This is because the same connection key can occur
/// multiple times, but with different types of operations (e.g., add or remove).
pub(super) enum SocketTableAction<E: Ext> {
    AddTcpConn(Arc<TcpConnectionBg<E>>),
    DelTcpConn(ConnectionKey),
}

impl<'a, E: Ext> PollContext<'a, E> {
    pub(super) fn new(
        iface: PollableIfaceMut<'a, E>,
        sockets: &'a SocketTable<E>,
        common: &'a IfaceCommon<E>,
        actions: &'a mut Vec<SocketTableAction<E>>,
    ) -> Self {
        Self {
            iface,
            sockets,
            common,
            actions,
        }
    }
}

define_boolean_value!(
    /// Whether the budget to receive packets has been exhausted.
    #[must_use]
    pub(super) RxBudgetExhausted
);

impl<E: Ext> PollContext<'_, E> {
    fn send_packet(&self, device: &mut dyn AnyNetworkDevice, packet: TxPacket<LinkLayer>) -> bool {
        let bytes = packet.len();
        if let Err(err) = device.send(packet) {
            ostd::error!("failed to send a network packet: {:?}", err);
            return false;
        }
        self.common.stats_ref().record_tx(bytes);
        true
    }

    pub(super) fn poll_ingress(
        &mut self,
        device: &mut dyn AnyNetworkDevice,
        phy: &dyn PollPhy,
        mut rx_budget: usize,
    ) -> RxBudgetExhausted {
        while rx_budget > 0 {
            rx_budget -= 1;
            let rx_packet = match device.receive() {
                Ok(packet) => packet,
                Err(NetError::NotReady) => return RxBudgetExhausted::FALSE,
                Err(err) => {
                    ostd::error!("failed to receive a network packet: {:?}", err);
                    break;
                }
            };

            self.common.stats_ref().record_rx(rx_packet.len());

            let Some(processed) = phy.process(rx_packet, self.iface.context_mut()) else {
                continue;
            };
            let (packet, ip_version) = match processed {
                PhyProcessResult::Ip(packet) => (packet, None),
                PhyProcessResult::Ipv4(packet) => (packet, Some(ip::Version::V4)),
                PhyProcessResult::Ipv6(packet) => (packet, Some(ip::Version::V6)),
                PhyProcessResult::Tx(packet) => {
                    self.send_packet(device, packet);
                    continue;
                }
            };

            let checksum_caps = self.iface.context().checksum_caps();
            if let Some(reply) = self.parse_and_process_ip(phy, packet, ip_version, &checksum_caps)
                && let Some(tx_packet) = phy.dispatch(reply, self.iface.context_mut())
            {
                self.send_packet(device, tx_packet);
            }
        }

        if device.can_receive() {
            RxBudgetExhausted::TRUE
        } else {
            RxBudgetExhausted::FALSE
        }
    }

    fn parse_and_process_ip(
        &mut self,
        phy: &dyn PollPhy,
        packet: RxPacket<NetworkLayer>,
        ip_version: Option<ip::Version>,
        checksum_caps: &ChecksumCapabilities,
    ) -> Option<TxPacketWithDst> {
        // Parse the IP header. Ignore the packet if the header is ill-formed.
        let (packet, ip_repr) = ip::parse(packet, ip_version, checksum_caps.ipv4.rx())?;

        let can_process = {
            let cx = self.iface.context();
            let dst_addr = ip_repr.inner.dst_addr();
            cx.is_broadcast(&dst_addr)
                || cx.is_unicast_local(dst_addr)
                || match dst_addr {
                    IpAddress::Ipv4(v4) => v4.is_loopback(),
                    IpAddress::Ipv6(v6) => v6.is_loopback(),
                }
        };

        if IPV4_FORWARD_ENABLED.load(Ordering::Relaxed)
            && let (Some(hook), IpRepr::Ipv4(repr)) = (IPV4_FORWARD_HOOK.get(), &ip_repr.inner)
        {
            let total_len = ip_repr.header_len + repr.payload_len;
            if total_len <= 1600 {
                let mut raw = alloc::vec![0u8; total_len];
                let mut reader = packet.reader_with_header(ip_repr.header_len);
                if ostd::mm::VmWriter::from(raw.as_mut_slice()).write(&mut reader) == total_len
                    && hook(self.common.index(), can_process, &raw)
                {
                    return None;
                }
            }
        }

        if !can_process {
            return self.generate_icmp_unreachable(
                phy,
                &ip_repr.inner,
                packet.reader_with_header(ip_repr.header_len),
                Icmpv4DstUnreachable::HostUnreachable,
            );
        }

        match ip_repr.inner.next_header() {
            IpProtocol::Icmp => {
                let IpRepr::Ipv4(repr) = ip_repr.inner else {
                    return None;
                };
                if !(8..=1480).contains(&repr.payload_len) {
                    return None;
                }
                let mut bytes = alloc::vec![0;repr.payload_len];
                if ostd::mm::VmWriter::from(bytes.as_mut_slice()).write(&mut packet.reader())
                    != bytes.len()
                {
                    return None;
                }
                self.process_echo(phy, repr.src_addr, repr.dst_addr, bytes)
            }
            IpProtocol::Tcp => {
                self.parse_and_process_tcp(phy, &ip_repr.inner, packet, checksum_caps.tcp.rx())
            }
            IpProtocol::Udp => {
                self.parse_and_process_udp(phy, &ip_repr, packet, checksum_caps.udp.rx())
            }
            _ => None,
        }
    }

    fn emit_echo(
        &self,
        phy: &dyn PollPhy,
        src_addr: Ipv4Address,
        dst_addr: Ipv4Address,
        data: &[u8],
    ) -> Option<TxPacketWithDst> {
        let repr = IpRepr::Ipv4(Ipv4Repr {
            src_addr,
            dst_addr,
            next_header: IpProtocol::Icmp,
            payload_len: data.len(),
            hop_limit: 64,
        });
        let packet = Self::copy_payload(phy, data)?.pack(0);
        let packet = ip::emit(
            packet,
            &repr,
            self.iface.context().checksum_caps().ipv4.tx(),
        );
        Some(TxPacketWithDst {
            packet,
            dst_addr: repr.dst_addr(),
        })
    }

    fn process_echo(
        &self,
        phy: &dyn PollPhy,
        src: Ipv4Address,
        dst: Ipv4Address,
        mut data: Vec<u8>,
    ) -> Option<TxPacketWithDst> {
        use smoltcp::wire::{Icmpv4Message, Icmpv4Packet};
        let cx = self.iface.context();
        if !cx.is_unicast(src.into()) || !cx.is_unicast_local(dst.into()) {
            return None;
        }
        let mut packet = Icmpv4Packet::new_checked(&mut data[..]).ok()?;
        if packet.msg_code() != 0 || !packet.verify_checksum() {
            return None;
        }
        match packet.msg_type() {
            Icmpv4Message::EchoRequest => {
                packet.set_msg_type(Icmpv4Message::EchoReply);
                packet.fill_checksum();
                if !cx.is_unicast_local(src.into()) {
                    return self.emit_echo(phy, dst, src, &data);
                }
                self.deliver_echo(packet.echo_ident(), dst, data);
            }
            Icmpv4Message::EchoReply => self.deliver_echo(packet.echo_ident(), src, data),
            _ => (),
        }
        None
    }

    fn deliver_echo(&self, id: u16, src: Ipv4Address, data: Vec<u8>) {
        let socket = self.common.bindings.pings.lock().get(&id).cloned();
        if let Some(socket) = socket {
            socket.deliver((src, data));
        }
    }

    fn parse_and_process_tcp(
        &mut self,
        phy: &dyn PollPhy,
        ip_repr: &IpRepr,
        packet: RxPacket<TransportLayer>,
        verify_checksum: bool,
    ) -> Option<TxPacketWithDst> {
        // TCP connections can only be established between unicast addresses. Ignore the packet if
        // this is not the case. See
        // <https://datatracker.ietf.org/doc/html/rfc9293#section-3.9.2.3>.
        if !self.iface.context().is_unicast(ip_repr.src_addr())
            || !self.iface.context().is_unicast(ip_repr.dst_addr())
        {
            return None;
        }

        // Parse the TCP header. Ignore the packet if the header is ill-formed.
        let (packet, tcp_repr) = tcp::parse(packet, ip_repr, verify_checksum)?;

        let (ip_repr, tcp_repr) =
            self.process_tcp_until_outgoing(ip_repr, &tcp_repr, packet.reader().into())?;
        self.emit_tcp(phy, &ip_repr, &tcp_repr)
    }

    fn process_tcp_until_outgoing(
        &mut self,
        ip_repr: &IpRepr,
        tcp_repr: &TcpRepr,
        payload: PacketSlice<'_>,
    ) -> Option<(IpRepr, TcpRepr<'static>)> {
        let (mut ip_repr, mut tcp_repr) = self.process_tcp(ip_repr, tcp_repr, payload)?;

        loop {
            if !self.iface.context().is_unicast_local(ip_repr.dst_addr()) {
                return Some((ip_repr, tcp_repr));
            }

            let payload = PacketSlice::from(tcp_repr.payload);
            let (new_ip_repr, new_tcp_repr) = self.process_tcp(&ip_repr, &tcp_repr, payload)?;
            ip_repr = new_ip_repr;
            tcp_repr = new_tcp_repr;
        }
    }

    fn process_tcp(
        &mut self,
        ip_repr: &IpRepr,
        tcp_repr: &TcpRepr,
        payload: PacketSlice<'_>,
    ) -> Option<(IpRepr, TcpRepr<'static>)> {
        // Process packets belonging to existing connections first.
        // Note that we must do this first because SYN packets may match existing TIME-WAIT
        // sockets. See comments in `TcpConnectionBg::process` for details.
        let connection_key = ConnectionKey::new(
            ip_repr.dst_addr(),
            tcp_repr.dst_port,
            ip_repr.src_addr(),
            tcp_repr.src_port,
        );
        let mut connection_in_table = self.sockets.lookup_connection(&connection_key);

        loop {
            // First try the connection in the socket table, as this is the most common. If it
            // fails, it might mean that the connection is dead, the next step is to try the new
            // connections instead.
            let (should_break, connection) = if let Some(conn) = connection_in_table.take() {
                (false, Some(conn))
            } else {
                // Find in reverse order because old connections must have been dead.
                (
                    true,
                    self.actions
                        .iter()
                        .rev()
                        .flat_map(|action| match action {
                            SocketTableAction::AddTcpConn(conn) => Some(conn),
                            SocketTableAction::DelTcpConn(_) => None,
                        })
                        .find(|conn| conn.connection_key() == &connection_key),
                )
            };

            if let Some(connection) = connection {
                let (process_result, became_dead) =
                    connection.process(&mut self.iface, ip_repr, tcp_repr, payload.clone());
                if *became_dead {
                    self.actions
                        .push(SocketTableAction::DelTcpConn(*connection.connection_key()));
                }
                match process_result {
                    TcpProcessResult::NotProcessed => {}
                    TcpProcessResult::Processed => return None,
                    TcpProcessResult::ProcessedWithReply(ip_repr, tcp_repr) => {
                        return Some((ip_repr, tcp_repr));
                    }
                }
            }

            if should_break {
                break;
            }
        }

        // Process packets that request to create new connections second.
        if tcp_repr.control == TcpControl::Syn && tcp_repr.ack_number.is_none() {
            let listener_key = ListenerKey::new(ip_repr.dst_addr(), tcp_repr.dst_port);
            let listener = self
                .sockets
                .lookup_listener(&listener_key)
                .cloned()
                .or_else(|| {
                    self.common
                        .bindings
                        .wildcard(ip_repr.dst_addr(), tcp_repr.dst_port)
                });
            if let Some(listener) = listener {
                let (processed, new_tcp_conn) = listener.process(
                    &mut self.iface,
                    self.common
                        .owner
                        .upgrade()
                        .expect("the polled interface is live"),
                    ip_repr,
                    tcp_repr,
                    payload.clone(),
                );

                if let Some(tcp_conn) = new_tcp_conn {
                    self.actions.push(SocketTableAction::AddTcpConn(tcp_conn));
                }

                match processed {
                    TcpProcessResult::NotProcessed => {}
                    TcpProcessResult::Processed => return None,
                    TcpProcessResult::ProcessedWithReply(ip_repr, tcp_repr) => {
                        return Some((ip_repr, tcp_repr));
                    }
                }
            }
        }

        // "In no case does receipt of a segment containing RST give rise to a RST in response."
        // See <https://datatracker.ietf.org/doc/html/rfc9293#section-4-1.64>.
        if tcp_repr.control == TcpControl::Rst {
            return None;
        }

        let (ip_repr, mut reply_repr) = smoltcp::socket::tcp::Socket::rst_reply(ip_repr, tcp_repr);
        if reply_repr.ack_number.is_some() {
            // Fix the ACK number, as the payload is kept outside of `TcpRepr`.
            reply_repr.ack_number =
                Some(tcp_repr.seq_number + tcp_repr.control.len() + payload.len());
        }
        Some((ip_repr, reply_repr))
    }

    fn parse_and_process_udp(
        &mut self,
        phy: &dyn PollPhy,
        ip_repr: &IpReprWithLen,
        packet: RxPacket<TransportLayer>,
        verify_checksum: bool,
    ) -> Option<TxPacketWithDst> {
        // Parse the UDP header. Ignore the packet if the header is ill-formed.
        let (packet, udp_repr) = udp::parse(packet, &ip_repr.inner, verify_checksum)?;

        let result = self.process_udp(&ip_repr.inner, &udp_repr, packet);
        if let UdpProcessResult::NotProcessed(packet) = result {
            return self.generate_icmp_unreachable(
                phy,
                &ip_repr.inner,
                packet.reader_with_header(ip_repr.header_len + UDP_HEADER_LEN),
                Icmpv4DstUnreachable::PortUnreachable,
            );
        }

        None
    }

    fn process_udp(
        &mut self,
        ip_repr: &IpRepr,
        udp_repr: &UdpRepr,
        mut udp_payload: RxPacket<ApplicationLayer>,
    ) -> UdpProcessResult {
        let mut processed = false;

        // Snapshot the port before entering socket code. A concurrent close can
        // remove the registration while the receiver checks its open state.
        let Some(receivers) = self.common.bindings.receivers(udp_repr.dst_port) else {
            return UdpProcessResult::NotProcessed(udp_payload);
        };
        for socket in receivers.iter() {
            if !socket.can_process(udp_repr.dst_port) {
                continue;
            }

            let result = socket.process(self.iface.context_mut(), ip_repr, udp_repr, udp_payload);
            udp_payload = match result {
                UdpProcessResult::NotProcessed(packet) => packet,
                UdpProcessResult::Processed => return UdpProcessResult::Processed,
                UdpProcessResult::ProcessedContinue(packet) => {
                    processed = true;
                    packet
                }
            };
        }

        if processed {
            UdpProcessResult::Processed
        } else {
            UdpProcessResult::NotProcessed(udp_payload)
        }
    }

    fn generate_icmp_unreachable(
        &mut self,
        phy: &dyn PollPhy,
        ip_repr: &IpRepr,
        mut ip_buffer: VmReader<'_, Infallible>,
        reason: Icmpv4DstUnreachable,
    ) -> Option<TxPacketWithDst> {
        // "An ICMP error message MUST NOT be sent as the result of receiving [..] a datagram
        // destined to an IP broadcast or IP multicast address, or [..] a datagram whose source
        // address does not define a single host."
        // Reference: <https://datatracker.ietf.org/doc/html/rfc1122#page-39>.
        if !self.iface.context().is_unicast(ip_repr.src_addr())
            || !self.iface.context().is_unicast(ip_repr.dst_addr())
        {
            return None;
        }

        if self.iface.context().is_unicast_local(ip_repr.src_addr()) {
            // In this case, the generating ICMP message will have a local IP address as the
            // destination. However, since we don't have the ability to handle ICMP messages, we'll
            // just skip the generation.
            //
            // TODO: Generate the ICMP message here once we're able to handle incoming ICMP
            // messages.
            return None;
        }

        let IpRepr::Ipv4(ipv4_repr) = ip_repr else {
            // TODO: Generate an IPv6 ICMP unreachable message.
            return None;
        };

        // "[..] the ICMP datagram SHOULD contain as much of the original datagram as possible
        // without the length of the ICMP datagram exceeding 576 bytes". See
        // <https://datatracker.ietf.org/doc/html/rfc1812#section-4.3.2.3>.
        let quote_len = ip_buffer
            .remain()
            .min(IPV4_MIN_MTU - IPV4_HEADER_LEN - icmp::HEADER_LEN);
        let mut builder = match phy.alloc_tx_buffer(quote_len) {
            Ok(buffer) => buffer.to_builder(),
            Err(err) => {
                ostd::error!("failed to allocate a network packet: {:?}", err);
                return None;
            }
        };
        let written_len = builder.append_writer().write(&mut ip_buffer);
        debug_assert_eq!(written_len, quote_len);
        builder.commit(written_len);

        let reply_ip_repr = IpRepr::Ipv4(Ipv4Repr {
            src_addr: self
                .iface
                .context()
                .ipv4_addr()
                .unwrap_or(Ipv4Address::UNSPECIFIED),
            dst_addr: ipv4_repr.src_addr,
            next_header: IpProtocol::Icmp,
            payload_len: icmp::HEADER_LEN + quote_len,
            hop_limit: 64,
        });
        let checksum_caps = self.iface.context().checksum_caps();
        let packet = icmp::emit_dst_unreachable(builder.build(), reason, checksum_caps.icmpv4.tx());
        let packet = ip::emit(packet, &reply_ip_repr, checksum_caps.ipv4.tx());

        Some(TxPacketWithDst {
            packet,
            dst_addr: reply_ip_repr.dst_addr(),
        })
    }

    fn emit_tcp(
        &self,
        phy: &dyn PollPhy,
        ip_repr: &IpRepr,
        tcp_repr: &TcpRepr<'_>,
    ) -> Option<TxPacketWithDst> {
        let checksum_caps = self.iface.context().checksum_caps();

        let packet = Self::copy_payload(phy, tcp_repr.payload)?;
        let packet = tcp::emit(packet, ip_repr, tcp_repr, checksum_caps.tcp.tx());
        let packet = ip::emit(packet, ip_repr, checksum_caps.ipv4.tx());

        Some(TxPacketWithDst {
            packet,
            dst_addr: ip_repr.dst_addr(),
        })
    }

    fn copy_payload(phy: &dyn PollPhy, payload: &[u8]) -> Option<TxPacket<ApplicationLayer>> {
        let mut builder = match phy.alloc_tx_buffer(payload.len()) {
            Ok(buffer) => buffer.to_builder(),
            Err(err) => {
                ostd::error!("failed to allocate a network packet: {:?}", err);
                return None;
            }
        };

        let written_len = builder.append_writer().write(&mut VmReader::from(payload));
        debug_assert_eq!(written_len, payload.len());
        builder.commit(written_len);

        Some(builder.build())
    }
}

impl<E: Ext> PollContext<'_, E> {
    pub(super) fn poll_egress(&mut self, device: &mut dyn AnyNetworkDevice, phy: &dyn PollPhy) {
        self.dispatch_raw_ipv4(device, phy);

        self.dispatch_echo(device, phy);

        self.dispatch_tcp(device, phy);

        self.dispatch_udp_local(phy);

        self.dispatch_udp_out(device, phy);
    }

    fn dispatch_raw_ipv4(&mut self, device: &mut dyn AnyNetworkDevice, phy: &dyn PollPhy) {
        while device.can_send() {
            let Some((next_hop, raw)) = self.common.raw_ipv4_tx.lock().pop_front() else {
                break;
            };
            let Ok(fresh) = phy.alloc_tx_buffer(raw.len()) else {
                continue;
            };
            let mut builder = fresh.to_builder_at_layer::<NetworkLayer>();
            let written = builder
                .append_writer()
                .write(&mut VmReader::from(raw.as_slice()));
            if written != raw.len() {
                continue;
            }
            builder.commit(raw.len());
            let tx_with_dst = TxPacketWithDst {
                packet: builder.build(),
                dst_addr: IpAddress::Ipv4(next_hop),
            };
            if let Some(tx_packet) = phy.dispatch(tx_with_dst, self.iface.context_mut()) {
                self.send_packet(device, tx_packet);
            }
        }
    }

    fn dispatch_echo(&mut self, device: &mut dyn AnyNetworkDevice, phy: &dyn PollPhy) {
        while device.can_send() {
            let Some((dst, data)) = self.common.echo_tx.lock().pop_front() else {
                break;
            };
            let cx = self.iface.context();
            if self.common.loopback_down() {
                continue;
            }
            let packet = if cx.is_unicast_local(dst.into()) {
                self.process_echo(phy, dst, dst, data)
            } else if let Some(src) = cx.ipv4_addr() {
                self.emit_echo(phy, src, dst, &data)
            } else {
                None
            };
            if let Some(packet) = packet
                && let Some(tx_packet) = phy.dispatch(packet, self.iface.context_mut())
                && !self.send_packet(device, tx_packet)
            {
                break;
            }
        }
    }

    fn dispatch_tcp(&mut self, device: &mut dyn AnyNetworkDevice, phy: &dyn PollPhy) {
        while device.can_send() {
            let (did_something, packet) = self.do_dispatch_tcp(phy);

            if let Some(packet) = packet
                && let Some(tx_packet) = phy.dispatch(packet, self.iface.context_mut())
                && !self.send_packet(device, tx_packet)
            {
                break;
            }

            if !did_something {
                break;
            }
        }
    }

    fn do_dispatch_tcp(&mut self, phy: &dyn PollPhy) -> (bool, Option<TxPacketWithDst>) {
        let mut tx_packet = None;
        let mut did_something = false;

        loop {
            let Some(socket) = self.iface.pop_pending_tcp() else {
                break;
            };

            // We set `did_something` even if no packets are actually generated. This is because a
            // timer can expire, but no packets are actually generated.
            did_something = true;

            let mut deferred = None;

            let (reply, became_dead) =
                TcpConnectionBg::dispatch(&socket, &mut self.iface, |iface, ip_repr, tcp_repr| {
                    let mut this = PollContext::new(iface, self.sockets, self.common, self.actions);

                    if this.common.loopback_down() {
                        return None;
                    }
                    if !this.iface.context().is_unicast_local(ip_repr.dst_addr()) {
                        tx_packet = this.emit_tcp(phy, ip_repr, tcp_repr);
                        return None;
                    }

                    if !socket.can_process(tcp_repr.dst_port) {
                        return this.process_tcp(
                            ip_repr,
                            tcp_repr,
                            PacketSlice::from(tcp_repr.payload),
                        );
                    }

                    // We cannot call `process_tcp` now because it may cause deadlocks. We will copy
                    // the payload and call `process_tcp` after releasing the socket lock.
                    let repr: TcpRepr<'static> = TcpRepr {
                        payload: &[],
                        ..*tcp_repr
                    };
                    deferred = Some((ip_repr.clone(), repr, tcp_repr.payload.to_vec()));

                    None
                });

            if *became_dead {
                self.actions
                    .push(SocketTableAction::DelTcpConn(*socket.connection_key()));
            }

            match (deferred, reply) {
                (None, None) => (),
                (Some((ip_repr, tcp_repr, payload)), None) => {
                    if let Some((ip_repr, tcp_repr)) = self.process_tcp_until_outgoing(
                        &ip_repr,
                        &tcp_repr,
                        PacketSlice::from(payload.as_slice()),
                    ) {
                        tx_packet = self.emit_tcp(phy, &ip_repr, &tcp_repr);
                    }
                }
                (None, Some((ip_repr, tcp_repr)))
                    if !self.iface.context().is_unicast_local(ip_repr.dst_addr()) =>
                {
                    tx_packet = self.emit_tcp(phy, &ip_repr, &tcp_repr);
                }
                (None, Some((ip_repr, tcp_repr))) => {
                    if let Some((new_ip_repr, new_tcp_repr)) = self.process_tcp_until_outgoing(
                        &ip_repr,
                        &tcp_repr,
                        PacketSlice::from(tcp_repr.payload),
                    ) {
                        tx_packet = self.emit_tcp(phy, &new_ip_repr, &new_tcp_repr);
                    }
                }
                (Some(_), Some(_)) => unreachable!(),
            }

            if tx_packet.is_some() {
                break;
            }
        }

        (did_something, tx_packet)
    }

    fn dispatch_udp_local(&mut self, phy: &dyn PollPhy) {
        while let Some(packet) = self.iface.pop_pending_udp_local() {
            self.parse_and_process_ip(
                phy,
                // FIXME: This `unwrap()` will fail if a packet is initially allocated as outgoing
                // (i.e., with a DMA mapping) but later routed to a local socket.
                //
                // Currently, this should never happen because all routes are immutable. However, we
                // must exercise caution when supporting route mutation.
                packet.to_rx_packet().unwrap(),
                None,
                &ChecksumCapabilities::ignored(),
            );
        }
    }

    fn dispatch_udp_out(&mut self, device: &mut dyn AnyNetworkDevice, phy: &dyn PollPhy) {
        while device.can_send() {
            let Some(mut packet) = self.iface.pop_pending_udp_out() else {
                break;
            };

            if self.iface.context().is_broadcast(&packet.dst_addr)
                && let Ok(rx_packet) = packet.packet.clone_rx_packet()
            {
                self.parse_and_process_ip(phy, rx_packet, None, &ChecksumCapabilities::ignored());
            }

            if self.iface.context().is_broadcast(&packet.dst_addr) {
                // Force the link layer to emit a broadcast link-layer address.
                packet.dst_addr = IpAddress::Ipv4(Ipv4Address::BROADCAST);
            }

            if let Some(tx_packet) = phy.dispatch(packet, self.iface.context_mut())
                && let Err(err) = device.send(tx_packet)
            {
                ostd::error!("failed to send a network packet: {:?}", err);
                break;
            }
        }
    }
}

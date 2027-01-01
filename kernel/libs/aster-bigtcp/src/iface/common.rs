// SPDX-License-Identifier: MPL-2.0

use alloc::{
    collections::{
        BTreeSet,
        btree_map::{BTreeMap, Entry},
    },
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    ops::Deref,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use aster_softirq::BottomHalfDisabled;
use bitflags::bitflags;
use int_to_c_enum::TryFromInt;
use ostd::sync::{SpinLock, SpinLockGuard};
use smoltcp::{
    iface::{Context, Route},
    phy::ChecksumCapabilities,
    wire::{IpAddress, IpEndpoint, IpRepr, Ipv4Address, Ipv4Cidr, Ipv6Address, Ipv6Cidr, UdpRepr},
};

use super::{
    Iface, IfaceStats, IfaceStatsSnapshot, InterfaceName,
    poll::{PollContext, SocketTableAction},
    poll_iface::PollableIface,
    port::BindPortConfig,
    time::get_network_timestamp,
};
use crate::{
    device::{AnyNetworkDevice, WithDevice},
    errors::BindError,
    ext::Ext,
    iface::{
        ScheduleNextPoll,
        poll::RxBudgetExhausted,
        poll_iface::IsUnicast,
        wire::{ip, udp},
    },
    packet::{ApplicationLayer, FreshTxPacket, LinkLayer, NetworkLayer, RxPacket, TxPacket},
    socket::{TcpListenerBg, UdpSocketBg},
    socket_table::{SocketTable, TcpSocketSnapshot, UdpSocketSnapshot},
};

/// Bindings shared by the interfaces of a single network namespace.
/// TCP connections, device polling and transmit queues stay on their own interface.
/// Acquire interface and socket-table locks before the shared indexes.
/// Release the port lock before publishing or removing a listener.
pub struct SocketBindings<E: Ext> {
    next_index: AtomicU32,
    used_ports: SpinLock<PortTable, BottomHalfDisabled>,
    wildcards:
        SpinLock<BTreeMap<(NormalizedAddress, u16), Arc<TcpListenerBg<E>>>, BottomHalfDisabled>,
    pub(crate) pings:
        SpinLock<BTreeMap<u16, Arc<crate::socket::icmp::Receiver<E>>>, BottomHalfDisabled>,
    datagrams: SpinLock<BTreeMap<u16, Arc<Vec<Arc<UdpSocketBg<E>>>>>, BottomHalfDisabled>,
}

impl<E: Ext> SocketBindings<E> {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            next_index: AtomicU32::new(1),
            used_ports: SpinLock::new(PortTable::new()),
            wildcards: SpinLock::new(BTreeMap::new()),
            pings: SpinLock::new(BTreeMap::new()),
            datagrams: SpinLock::new(BTreeMap::new()),
        })
    }

    pub(super) fn wildcard(&self, addr: IpAddress, port: u16) -> Option<Arc<TcpListenerBg<E>>> {
        let any = match addr {
            IpAddress::Ipv4(_) => IpAddress::Ipv4(Ipv4Address::UNSPECIFIED),
            IpAddress::Ipv6(_) => IpAddress::Ipv6(Ipv6Address::UNSPECIFIED),
        };
        let listeners = self.wildcards.lock();
        let native = listeners.get(&(any.into(), port));
        native
            .or_else(|| {
                if !matches!(addr, IpAddress::Ipv4(_)) {
                    return None;
                }
                listeners
                    .get(&(IpAddress::Ipv6(Ipv6Address::UNSPECIFIED).into(), port))
                    .filter(|socket| socket.is_dual_stack())
            })
            .cloned()
    }

    pub(super) fn receivers(&self, port: u16) -> Option<Arc<Vec<Arc<UdpSocketBg<E>>>>> {
        self.datagrams.lock().get(&port).cloned()
    }
}

pub struct IfaceCommon<E: Ext> {
    index: u32,
    name: InterfaceName,
    type_: InterfaceType,
    flags: AtomicU32,
    // Linux assigns 127.0.0.1 when lo first comes up and keeps the address
    // when it goes down. The underlying stack has the CIDR from creation.
    ipv4_activated: AtomicBool,
    stats: IfaceStats,

    interface: SpinLock<PollableIface<E>, BottomHalfDisabled>,
    pub(crate) bindings: Arc<SocketBindings<E>>,
    pub(crate) echo_tx:
        SpinLock<alloc::collections::VecDeque<crate::socket::icmp::Echo>, BottomHalfDisabled>,
    pub(crate) raw_ipv4_tx:
        SpinLock<alloc::collections::VecDeque<(Ipv4Address, Vec<u8>)>, BottomHalfDisabled>,
    pub(super) owner: Weak<dyn Iface<E>>,
    sockets: SpinLock<SocketTable<E>, BottomHalfDisabled>,
    sched_poll: E::ScheduleNextPoll,
}

pub(super) struct TxPacketWithDst {
    pub(super) packet: TxPacket<NetworkLayer>,
    pub(super) dst_addr: IpAddress,
}

pub(super) enum PhyProcessResult {
    Ip(RxPacket<NetworkLayer>),
    Ipv4(RxPacket<NetworkLayer>),
    Ipv6(RxPacket<NetworkLayer>),
    Tx(TxPacket<LinkLayer>),
}

pub(super) trait PollPhy {
    fn process(
        &self,
        packet: RxPacket<LinkLayer>,
        iface_cx: &mut Context,
    ) -> Option<PhyProcessResult>;

    fn dispatch(
        &self,
        packet: TxPacketWithDst,
        iface_cx: &mut Context,
    ) -> Option<TxPacket<LinkLayer>>;

    fn alloc_tx_buffer(&self, payload_len: usize) -> Result<FreshTxPacket, ostd::Error>;
}

/// A normalized IP address for binding purposes.
///
/// IPv4 addresses are normalized to IPv4-mapped IPv6 addresses. IPv6 addresses
/// remain unchanged.
///
/// IPv4-mapped IPv6 addresses (`::ffff:x.x.x.x`) should be treated as equivalent
/// to their IPv4 counterparts for binding purposes. This ensures that binding
/// to `192.0.2.1:80` and `::ffff:192.0.2.1:80` are treated as the same.
///
/// The dual-stack wildcard is a distinct owner, even when a reusable
/// IPv6-only socket is bound to the same port.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct NormalizedAddress {
    addr: Ipv6Address,
    dual_stack: bool,
}

impl NormalizedAddress {
    fn new(addr: IpAddress, dual_stack: bool) -> Self {
        Self {
            dual_stack,
            ..addr.into()
        }
    }
}

impl From<IpAddress> for NormalizedAddress {
    fn from(value: IpAddress) -> Self {
        let addr = match value {
            IpAddress::Ipv4(ipv4) => ipv4.to_ipv6_mapped(),
            IpAddress::Ipv6(ipv6) => ipv6,
        };
        Self {
            addr,
            dual_stack: false,
        }
    }
}

impl<E: Ext> IfaceCommon<E> {
    pub(super) fn new_with_index(
        index: Option<u32>,
        name: InterfaceName,
        type_: InterfaceType,
        flags: InterfaceFlags,
        interface: smoltcp::iface::Interface,
        sched_poll: E::ScheduleNextPoll,
        bindings: Arc<SocketBindings<E>>,
        owner: Weak<dyn Iface<E>>,
    ) -> Self {
        let index = index.unwrap_or_else(|| bindings.next_index.fetch_add(1, Ordering::Relaxed));

        Self {
            index,
            name,
            type_,
            flags: AtomicU32::new(flags.bits()),
            ipv4_activated: AtomicBool::new(
                type_ != InterfaceType::LOOPBACK || flags.contains(InterfaceFlags::UP),
            ),
            stats: IfaceStats::default(),
            interface: SpinLock::new(PollableIface::new(interface)),
            echo_tx: SpinLock::new(alloc::collections::VecDeque::new()),
            raw_ipv4_tx: SpinLock::new(alloc::collections::VecDeque::new()),
            bindings,
            owner,
            sockets: SpinLock::new(SocketTable::new()),
            sched_poll,
        }
    }

    pub(super) fn new(
        name: InterfaceName,
        type_: InterfaceType,
        flags: InterfaceFlags,
        interface: smoltcp::iface::Interface,
        sched_poll: E::ScheduleNextPoll,
        bindings: Arc<SocketBindings<E>>,
        owner: Weak<dyn Iface<E>>,
    ) -> Self {
        Self::new_with_index(
            None, name, type_, flags, interface, sched_poll, bindings, owner,
        )
    }

    pub(super) fn index(&self) -> u32 {
        self.index
    }

    pub(super) fn name(&self) -> &InterfaceName {
        &self.name
    }

    pub(super) fn stats(&self) -> IfaceStatsSnapshot {
        self.stats.snapshot()
    }

    pub(super) fn stats_ref(&self) -> &IfaceStats {
        &self.stats
    }

    pub(super) fn type_(&self) -> InterfaceType {
        self.type_
    }

    pub(super) fn flags(&self) -> InterfaceFlags {
        InterfaceFlags::from_bits_truncate(self.flags.load(Ordering::Acquire))
    }

    pub(super) fn set_flags(&self, mut flags: InterfaceFlags) {
        // Loopback has no separate carrier. Keep ioctl and rtnetlink updates
        // consistent, including when the caller changes only IFF_UP.
        if self.type_ == InterfaceType::LOOPBACK {
            if flags.contains(InterfaceFlags::UP) {
                self.ipv4_activated.store(true, Ordering::Relaxed);
            }
            flags.insert(InterfaceFlags::LOOPBACK);
            flags.set(
                InterfaceFlags::RUNNING | InterfaceFlags::LOWER_UP,
                flags.contains(InterfaceFlags::UP),
            );
        }
        self.flags.store(flags.bits(), Ordering::Release);
    }

    pub(super) fn loopback_down(&self) -> bool {
        self.type_ == InterfaceType::LOOPBACK && !self.flags().contains(InterfaceFlags::UP)
    }

    pub(super) fn ipv4_activated(&self) -> bool {
        self.ipv4_activated.load(Ordering::Relaxed)
    }

    pub(super) fn ipv4_cidr(&self) -> Option<Ipv4Cidr> {
        self.interface.lock().ipv4_cidr()
    }

    pub(super) fn set_ipv4_cidr(&self, cidr: Ipv4Cidr) {
        self.interface.lock().set_ipv4_cidr(cidr);
        self.ipv4_activated.store(true, Ordering::Relaxed);
    }

    pub(super) fn add_ipv4_route(&self, cidr: Ipv4Cidr, gateway: Option<Ipv4Address>) {
        self.interface.lock().add_ipv4_route(cidr, gateway);
    }

    pub(super) fn ipv6_cidr(&self) -> Option<Ipv6Cidr> {
        self.interface.lock().ipv6_cidr()
    }

    pub(super) fn routes(&self) -> Vec<Route> {
        self.interface.lock().routes()
    }

    pub(super) fn has_listener(&self, addr: IpAddress, port: u16) -> bool {
        let key = crate::socket_table::ListenerKey::new(addr, port);
        self.sockets.lock().lookup_listener(&key).is_some()
    }

    pub(crate) fn tcp_socket_snapshots(&self) -> Vec<TcpSocketSnapshot> {
        self.sockets.lock().tcp_socket_snapshots()
    }

    pub(crate) fn udp_socket_snapshots(&self) -> Vec<UdpSocketSnapshot> {
        self.sockets.lock().udp_socket_snapshots()
    }

    pub(super) fn sched_poll(&self) -> &E::ScheduleNextPoll {
        &self.sched_poll
    }

    pub(super) fn enqueue_raw_ipv4(&self, next_hop: Ipv4Address, packet: Vec<u8>) {
        const MAX_RAW_TX_QUEUE: usize = 256;
        {
            let mut queue = self.raw_ipv4_tx.lock();
            if queue.len() >= MAX_RAW_TX_QUEUE {
                return;
            }
            queue.push_back((next_hop, packet));
        }
        self.sched_poll.schedule_next_poll(Some(0));
    }
}

// Lock order: `interface` -> `sockets`
impl<E: Ext> IfaceCommon<E> {
    /// Acquires the lock to the interface.
    pub(crate) fn interface(&self) -> SpinLockGuard<'_, PollableIface<E>, BottomHalfDisabled> {
        self.interface.lock()
    }

    /// Acquires the lock to the socket table.
    pub(crate) fn sockets(&self) -> SpinLockGuard<'_, SocketTable<E>, BottomHalfDisabled> {
        self.sockets.lock()
    }
}

const IP_LOCAL_PORT_START: u16 = 32768;
const IP_LOCAL_PORT_END: u16 = 60999;

impl<E: Ext> IfaceCommon<E> {
    pub(super) fn bind_tcp(
        &self,
        iface: Arc<dyn Iface<E>>,
        config: BindPortConfig,
    ) -> Result<BoundTcpPort<E>, BindError> {
        self.bind(iface, config, PortProtocol::Tcp)
            .map(BoundTcpPort)
    }

    pub(super) fn bind_udp(
        &self,
        iface: Arc<dyn Iface<E>>,
        config: BindPortConfig,
    ) -> Result<BoundUdpPort<E>, BindError> {
        self.bind(iface, config, PortProtocol::Udp)
            .map(BoundUdpPort)
    }

    fn bind(
        &self,
        iface: Arc<dyn Iface<E>>,
        config: BindPortConfig,
        protocol: PortProtocol,
    ) -> Result<BoundPort<E>, BindError> {
        let addr = config.addr();
        let dual_stack = config.is_dual_stack();
        let (port, can_reuse) = self.bindings.used_ports.lock().bind(config, protocol)?;
        Ok(BoundPort {
            dual_stack,
            iface,
            addr,
            port,
            protocol,
            can_reuse: AtomicBool::new(can_reuse),
        })
    }

    /// Releases the port so that it can be used again.
    fn release_port(
        &self,
        addr: NormalizedAddress,
        port: u16,
        can_reuse: bool,
        protocol: PortProtocol,
    ) {
        self.bindings
            .used_ports
            .lock()
            .release(addr, port, can_reuse, protocol);
    }
}

impl<E: Ext> IfaceCommon<E> {
    pub(crate) fn register_udp_socket(&self, socket: Arc<UdpSocketBg<E>>) {
        let mut sockets = self.sockets.lock();
        let port = socket.local_endpoint().port;
        let mut datagrams = self.bindings.datagrams.lock();
        Arc::make_mut(datagrams.entry(port).or_default()).push(socket.clone());
        sockets.insert_udp_socket(socket);
    }

    // Caller holds the interface socket table lock.
    pub(crate) fn publish_listener(&self, socket: &Arc<TcpListenerBg<E>>) {
        let local = socket.local_endpoint();
        if local.addr.is_unspecified() {
            let previous = self
                .bindings
                .wildcards
                .lock()
                .insert((local.addr.into(), local.port), socket.clone());
            debug_assert!(previous.is_none());
        }
    }

    pub(crate) fn remove_tcp_listener(&self, socket: &Arc<TcpListenerBg<E>>) {
        let mut sockets = self.sockets.lock();
        let local = socket.local_endpoint();
        if local.addr.is_unspecified() {
            let removed = self
                .bindings
                .wildcards
                .lock()
                .remove(&(local.addr.into(), local.port));
            debug_assert!(removed.is_some());
        }
        let removed = sockets.remove_listener(socket.listener_key());
        debug_assert!(removed.is_some());
    }

    pub(super) fn retire_tcp_connections(&self) {
        // Polling updates both collections in this lock order. Each retains
        // background TCP sockets whose ports in turn keep this interface alive.
        let (pending, connections) = {
            let mut interface = self.interface();
            let mut sockets = self.sockets.lock();
            (
                interface.take_pending_connections(),
                sockets.take_connections(),
            )
        };
        // Dropping the last background socket also releases its bound port.
        drop((pending, connections));
    }

    pub(crate) fn remove_udp_socket(&self, socket: &Arc<UdpSocketBg<E>>) {
        let mut sockets = self.sockets.lock();
        let port = socket.local_endpoint().port;
        let mut datagrams = self.bindings.datagrams.lock();
        if let Entry::Occupied(mut entry) = datagrams.entry(port) {
            let receivers = Arc::make_mut(entry.get_mut());
            receivers.retain(|other| !Arc::ptr_eq(other, socket));
            if receivers.is_empty() {
                entry.remove();
            }
        }
        let removed = sockets.remove_udp_socket(socket);
        debug_assert!(removed.is_some());
    }

    pub(crate) fn enqueue_udp_packet(
        &self,
        socket: &Arc<UdpSocketBg<E>>,
        ip_repr: &IpRepr,
        udp_repr: &UdpRepr,
        udp_payload: TxPacket<ApplicationLayer>,
    ) -> Result<(), crate::errors::udp::SendError> {
        let mut interface = self.interface();

        let max_payload_len =
            interface.context_mut().ip_mtu() - ip_repr.header_len() - smoltcp::wire::UDP_HEADER_LEN;
        if udp_payload.len() > max_payload_len {
            return Err(crate::errors::udp::SendError::TooLarge);
        }

        let is_unicast_local = {
            let cx = interface.context_mut();
            cx.is_unicast_local(ip_repr.dst_addr())
                || match ip_repr.dst_addr() {
                    IpAddress::Ipv4(v4) => v4.is_loopback(),
                    IpAddress::Ipv6(v6) => v6.is_loopback(),
                }
        };
        let checksum_caps = if !is_unicast_local {
            interface.context_mut().checksum_caps()
        } else {
            ChecksumCapabilities::ignored()
        };

        let packet = udp::emit(udp_payload, ip_repr, udp_repr, checksum_caps.udp.tx());
        let packet = ip::emit(packet, ip_repr, checksum_caps.ipv4.tx());

        if is_unicast_local {
            interface.enqueue_udp_local(socket.clone(), packet);
        } else {
            let packet = TxPacketWithDst {
                packet,
                dst_addr: ip_repr.dst_addr(),
            };
            interface.enqueue_udp_out(socket.clone(), packet);
        }

        Ok(())
    }
}

impl<E: Ext> IfaceCommon<E> {
    pub(super) fn poll<D: WithDevice>(&self, driver: &D, phy: &dyn PollPhy) {
        driver.with(|device| {
            let is_rx_exhausted = self.do_poll_and_notify(device, phy, D::RX_BUDGET);
            if *is_rx_exhausted {
                D::on_rx_exhausted();
            }
        });
    }

    fn do_poll_and_notify(
        &self,
        device: &mut dyn AnyNetworkDevice,
        phy: &dyn PollPhy,
        rx_budget: usize,
    ) -> RxBudgetExhausted {
        let (next_poll, is_rx_exhausted) = self.do_poll(device, phy, rx_budget);
        device.notify_poll_end();
        self.sched_poll.schedule_next_poll(next_poll);
        is_rx_exhausted
    }

    fn do_poll(
        &self,
        device: &mut dyn AnyNetworkDevice,
        phy: &dyn PollPhy,
        rx_budget: usize,
    ) -> (Option<u64>, RxBudgetExhausted) {
        let mut interface = self.interface();
        interface.context_mut().now = get_network_timestamp();

        let mut sockets = self.sockets.lock();
        let mut socket_actions = Vec::new();

        let mut context = PollContext::new(interface.as_mut(), &sockets, self, &mut socket_actions);
        let is_rx_exhausted = context.poll_ingress(device, phy, rx_budget);
        context.poll_egress(device, phy);

        // Insert new connections and remove dead connections.
        for action in socket_actions.into_iter() {
            match action {
                SocketTableAction::AddTcpConn(new_tcp_conn) => {
                    let res = sockets.insert_connection(new_tcp_conn);
                    debug_assert!(res.is_ok());
                }
                SocketTableAction::DelTcpConn(dead_conn_key) => {
                    sockets.remove_dead_tcp_connection(&dead_conn_key);
                }
            }
        }

        // Note that only TCP connections can have timers set, so as far as the time to poll is
        // concerned, we only need to consider TCP connections.
        (interface.next_poll_at_ms(), is_rx_exhausted)
    }

    pub(super) fn alloc_buffer_to_dst<D: AnyNetworkDevice>(
        &self,
        dst_addr: IpAddress,
        payload_len: usize,
    ) -> Result<FreshTxPacket, ostd::Error> {
        let is_unicast_local = {
            let mut interface = self.interface();
            let cx = interface.context_mut();
            cx.is_unicast_local(dst_addr)
                || match dst_addr {
                    IpAddress::Ipv4(v4) => v4.is_loopback(),
                    IpAddress::Ipv6(v6) => v6.is_loopback(),
                }
        };
        if is_unicast_local {
            FreshTxPacket::alloc(payload_len)
        } else {
            D::alloc_tx_buffer(payload_len)
        }
    }
}

/// A port bound to an iface.
///
/// When dropped, the port is automatically released.
pub struct BoundPort<E: Ext> {
    iface: Arc<dyn Iface<E>>,
    addr: IpAddress,
    dual_stack: bool,
    port: u16,
    protocol: PortProtocol,
    can_reuse: AtomicBool,
}

impl<E: Ext> BoundPort<E> {
    /// Whether this IPv6 wildcard also owns the IPv4 wildcard.
    pub fn is_dual_stack(&self) -> bool {
        self.dual_stack
    }

    fn binding_address(&self) -> NormalizedAddress {
        NormalizedAddress::new(self.addr, self.dual_stack)
    }

    /// Returns a reference to the iface.
    pub fn iface(&self) -> &Arc<dyn Iface<E>> {
        &self.iface
    }

    /// Returns the port number.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Returns the bound IP address.
    pub fn addr(&self) -> &IpAddress {
        &self.addr
    }

    /// Returns the bound endpoint.
    pub fn endpoint(&self) -> IpEndpoint {
        IpEndpoint::new(self.addr, self.port)
    }

    /// Sets whether the port can be reused.
    pub fn set_can_reuse(&self, can_reuse: bool) {
        let iface_common = self.iface.common();
        let mut used_ports = iface_common.bindings.used_ports.lock();

        // Check after locking `used_ports` to avoid race conditions.
        if self.can_reuse.load(Ordering::Relaxed) == can_reuse {
            return;
        }

        let key = PortKey {
            addr: self.binding_address(),
            port: self.port,
            protocol: self.protocol,
        };
        used_ports.set_can_reuse(key, can_reuse);

        self.can_reuse.store(can_reuse, Ordering::Relaxed);
    }
}

impl<E: Ext> BoundTcpPort<E> {
    /// Serialize listen against binds and other listeners on every interface.
    /// Reusable bindings may coexist until one overlapping address listens.
    pub(crate) fn set_listening(&self, listening: bool) -> Result<(), BindError> {
        let mut ports = self.iface().common().bindings.used_ports.lock();
        let key = PortKey {
            addr: self.binding_address(),
            port: self.port(),
            protocol: PortProtocol::Tcp,
        };
        if listening && let Some(addresses) = ports.port_addresses.get(&(key.port, key.protocol)) {
            for &addr in addresses {
                if port_addresses_conflict(addr, key.addr)
                    && ports
                        .used_ports
                        .get(&PortKey { addr, ..key })
                        .is_some_and(|state| state.listening)
                {
                    return Err(BindError::InUse);
                }
            }
        }
        let state = ports
            .used_ports
            .get_mut(&key)
            .expect("a bound port must be registered");
        state.listening = listening;
        Ok(())
    }

    /// Ensures that the bound address is a unicast address.
    ///
    /// The bound address will be converted to a unicast address belonging to the local interface if
    /// it is a broadcast address.
    pub(crate) fn ensure_unicast(&mut self, interface: &PollableIface<E>) {
        let new_addr = interface.map_unspecified_or_broadcast_to_local(self.addr);
        if new_addr == self.addr {
            return;
        }

        // Lock order: `interface` -> `used_ports`
        let iface_common = self.0.iface.common();
        let mut used_ports = iface_common.bindings.used_ports.lock();

        let can_reuse = self.can_reuse.load(Ordering::Relaxed);

        used_ports.acquire(new_addr, self.port, can_reuse, self.protocol);
        used_ports.release(self.binding_address(), self.port, can_reuse, self.protocol);
        self.0.addr = new_addr;
        self.0.dual_stack = false;
    }
}

impl<E: Ext> Drop for BoundPort<E> {
    fn drop(&mut self) {
        self.iface.common().release_port(
            self.binding_address(),
            self.port,
            *self.can_reuse.get_mut(),
            self.protocol,
        );
    }
}

/// A TCP port bound to an iface.
pub struct BoundTcpPort<E: Ext>(BoundPort<E>);
/// A UDP port bound to an iface.
pub struct BoundUdpPort<E: Ext>(BoundPort<E>);

impl<E: Ext> Deref for BoundTcpPort<E> {
    type Target = BoundPort<E>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl<E: Ext> Deref for BoundUdpPort<E> {
    type Target = BoundPort<E>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct PortKey {
    addr: NormalizedAddress,
    port: u16,
    protocol: PortProtocol,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum PortProtocol {
    Tcp,
    Udp,
}

struct PortState {
    listening: bool,
    nsocket: usize,
    /// The number of sockets that have enabled address reuse on this port.
    nreuse: usize,
}

impl PortState {
    pub(self) fn new(can_reuse: bool) -> Self {
        let nreuse = if can_reuse { 1 } else { 0 };
        Self {
            nsocket: 1,
            nreuse,
            listening: false,
        }
    }

    pub(self) fn can_reuse(&self) -> bool {
        self.nsocket == self.nreuse
    }
}

struct PortTable {
    used_ports: BTreeMap<PortKey, PortState>,
    /// Addresses indexed by port and protocol for bounded conflict checks.
    ///
    /// Each address occurs exactly when the corresponding key occurs in
    /// `used_ports`; multiple reusable owners still occupy one address entry.
    port_addresses: BTreeMap<(u16, PortProtocol), BTreeSet<NormalizedAddress>>,
    next_ephemeral_port: u16,
}

impl PortTable {
    fn new() -> Self {
        Self {
            used_ports: BTreeMap::new(),
            port_addresses: BTreeMap::new(),
            next_ephemeral_port: IP_LOCAL_PORT_START,
        }
    }

    fn bind(
        &mut self,
        config: BindPortConfig,
        protocol: PortProtocol,
    ) -> Result<(u16, bool), BindError> {
        let config_can_reuse = config.can_reuse();
        let addr = NormalizedAddress::new(config.addr(), config.is_dual_stack());

        let port = if let Some(port) = config.port() {
            port
        } else {
            match self.alloc_ephemeral_port(addr, protocol, config_can_reuse) {
                Some(port) => port,
                None => return Err(BindError::Exhausted),
            }
        };

        if !config.is_backlog()
            && let Some(addresses) = self.port_addresses.get(&(port, protocol))
        {
            for existing_addr in addresses {
                if !port_addresses_conflict(*existing_addr, addr) {
                    continue;
                }
                let existing = PortKey {
                    addr: *existing_addr,
                    port,
                    protocol,
                };
                let Some(state) = self.used_ports.get(&existing) else {
                    debug_assert!(false, "port address index must mirror the port table");
                    return Err(BindError::InUse);
                };
                if state.listening || !config_can_reuse || !state.can_reuse() {
                    return Err(BindError::InUse);
                }
            }
        }

        let key = PortKey {
            addr,
            port,
            protocol,
        };
        let entry = self.used_ports.entry(key);
        match entry {
            Entry::Occupied(mut occupied) => {
                let port_state = occupied.get_mut();
                let can_reuse = config.is_backlog() || (port_state.can_reuse() & config_can_reuse);
                if can_reuse {
                    port_state.nsocket += 1;
                    if config_can_reuse {
                        port_state.nreuse += 1;
                    }
                } else {
                    return Err(BindError::InUse);
                }
            }
            Entry::Vacant(vacant) => {
                let port_state = PortState::new(config_can_reuse);
                vacant.insert(port_state);
            }
        };

        self.port_addresses
            .entry((port, protocol))
            .or_default()
            .insert(addr);

        Ok((port, config_can_reuse))
    }

    /// Allocates an ephemeral port.
    ///
    /// We follow the port range that many Linux kernels use by default, which is 32768-60999.
    ///
    /// Each allocation starts scanning from the port immediately
    /// after the last successfully allocated ephemeral port.
    /// This ensures that a recently released port is not immediately
    /// reused by a new socket, which avoids potential port conflicts.
    ///
    /// See <https://en.wikipedia.org/wiki/Ephemeral_port>.
    fn alloc_ephemeral_port(
        &mut self,
        addr: NormalizedAddress,
        protocol: PortProtocol,
        _can_reuse: bool,
    ) -> Option<u16> {
        const fn next_ephemeral_port_after(port: u16) -> u16 {
            if port >= IP_LOCAL_PORT_END {
                IP_LOCAL_PORT_START
            } else {
                port + 1
            }
        }

        let start_port = self.next_ephemeral_port;
        let mut port = start_port;
        loop {
            let address_conflict =
                self.port_addresses
                    .get(&(port, protocol))
                    .is_some_and(|addresses| {
                        addresses
                            .iter()
                            .any(|existing| port_addresses_conflict(*existing, addr))
                    });
            if !address_conflict {
                self.next_ephemeral_port = next_ephemeral_port_after(port);
                return Some(port);
            }

            port = next_ephemeral_port_after(port);
            if port == start_port {
                break;
            }
        }

        // FIXME: If `can_reuse` is `true`, we should also check all in-use ephemeral ports
        // to see if any can be reused instead of directly returning `None`.

        None
    }

    fn acquire(&mut self, addr: IpAddress, port: u16, can_reuse: bool, protocol: PortProtocol) {
        let key = PortKey {
            addr: NormalizedAddress::from(addr),
            port,
            protocol,
        };
        match self.used_ports.entry(key) {
            Entry::Occupied(mut occupied) => {
                let port_state = occupied.get_mut();
                port_state.nsocket += 1;
                if can_reuse {
                    port_state.nreuse += 1;
                }
            }
            Entry::Vacant(vacant) => {
                vacant.insert(PortState::new(can_reuse));
                self.port_addresses
                    .entry((port, protocol))
                    .or_default()
                    .insert(key.addr);
            }
        }
    }

    fn release(
        &mut self,
        addr: NormalizedAddress,
        port: u16,
        can_reuse: bool,
        protocol: PortProtocol,
    ) {
        let key = PortKey {
            addr,
            port,
            protocol,
        };
        let Entry::Occupied(mut occupied) = self.used_ports.entry(key) else {
            return;
        };

        let port_state = occupied.get_mut();
        port_state.nsocket -= 1;
        if can_reuse {
            port_state.nreuse -= 1;
        }
        if port_state.nsocket == 0 {
            occupied.remove();
            if let Some(addresses) = self.port_addresses.get_mut(&(port, protocol)) {
                let removed = addresses.remove(&key.addr);
                debug_assert!(removed, "port address index must mirror the port table");
                if addresses.is_empty() {
                    self.port_addresses.remove(&(port, protocol));
                }
            } else {
                debug_assert!(false, "port address index must mirror the port table");
            }
        }
    }

    fn set_can_reuse(&mut self, key: PortKey, can_reuse: bool) {
        let Some(port_state) = self.used_ports.get_mut(&key) else {
            return;
        };

        if can_reuse {
            port_state.nreuse += 1;
        } else {
            port_state.nreuse -= 1;
        }
    }
}

/// Returns whether two normalized addresses share the same bind namespace.
///
/// IPv4 addresses are stored as IPv4-mapped IPv6 values, so the mapped family
/// and IPv6-only wildcards occupy disjoint address spaces.
fn port_addresses_conflict(left: NormalizedAddress, right: NormalizedAddress) -> bool {
    if left.dual_stack || right.dual_stack {
        return true;
    }
    let left_bits = left.addr.to_bits();
    let right_bits = right.addr.to_bits();
    let left_is_v4 = left_bits >> 32 == 0xffff;
    let right_is_v4 = right_bits >> 32 == 0xffff;
    if left_is_v4 != right_is_v4 {
        return false;
    }
    if left_is_v4 {
        left_bits == right_bits || left_bits & 0xffff_ffff == 0 || right_bits & 0xffff_ffff == 0
    } else {
        left_bits == right_bits || left_bits == 0 || right_bits == 0
    }
}

#[cfg(ktest)]
mod port_table_tests {
    use ostd::prelude::*;
    use smoltcp::wire::{IpAddress, IpEndpoint, Ipv4Address};

    use super::{BindError, BindPortConfig, NormalizedAddress, PortProtocol, PortTable};

    const PORT: u16 = 40_000;

    fn ipv4(last_octet: u8) -> IpAddress {
        IpAddress::Ipv4(Ipv4Address::new(192, 0, 2, last_octet))
    }

    fn bind_config(address: IpAddress, port: u16, can_reuse: bool) -> BindPortConfig {
        BindPortConfig::new(IpEndpoint::new(address, port), can_reuse)
    }

    #[ktest]
    fn dual_wildcard_blocks_both_families_until_release() {
        let wildcard = IpAddress::Ipv6(smoltcp::wire::Ipv6Address::UNSPECIFIED);
        for protocol in [PortProtocol::Tcp, PortProtocol::Udp] {
            let mut table = PortTable::new();
            table
                .bind(
                    bind_config(wildcard, PORT, true).with_dual_stack(true),
                    protocol,
                )
                .unwrap();
            table
                .bind(bind_config(wildcard, PORT, true), protocol)
                .unwrap();
            assert_eq!(
                table.bind(bind_config(ipv4(1), PORT, false), protocol),
                Err(BindError::InUse)
            );
            table.release(NormalizedAddress::new(wildcard, true), PORT, true, protocol);
            table
                .bind(bind_config(ipv4(1), PORT, false), protocol)
                .unwrap();
            assert_eq!(
                table.bind(bind_config(wildcard, PORT, false), protocol),
                Err(BindError::InUse)
            );
        }
    }

    #[ktest]
    fn explicit_bind_requires_reuse_from_every_conflicting_owner() {
        for (first_reuse, second_reuse, expected) in [
            (false, false, Err(BindError::InUse)),
            (false, true, Err(BindError::InUse)),
            (true, false, Err(BindError::InUse)),
            (true, true, Ok((PORT, true))),
        ] {
            let mut table = PortTable::new();
            table
                .bind(bind_config(ipv4(1), PORT, first_reuse), PortProtocol::Tcp)
                .unwrap();

            assert_eq!(
                table.bind(bind_config(ipv4(1), PORT, second_reuse), PortProtocol::Tcp,),
                expected,
            );
        }
    }

    #[ktest]
    fn address_index_tracks_first_bind_and_last_release() {
        let address = ipv4(1);
        let normalized = NormalizedAddress::from(address);
        let mut table = PortTable::new();

        table
            .bind(bind_config(address, PORT, true), PortProtocol::Udp)
            .unwrap();
        table
            .bind(bind_config(address, PORT, true), PortProtocol::Udp)
            .unwrap();
        assert_eq!(
            table.port_addresses.get(&(PORT, PortProtocol::Udp)),
            Some(&[normalized].into_iter().collect()),
        );

        table.release(normalized, PORT, true, PortProtocol::Udp);
        assert!(
            table
                .port_addresses
                .contains_key(&(PORT, PortProtocol::Udp))
        );
        table.release(normalized, PORT, true, PortProtocol::Udp);
        assert!(
            !table
                .port_addresses
                .contains_key(&(PORT, PortProtocol::Udp))
        );
    }

    #[ktest]
    fn ephemeral_bind_uses_address_index_to_skip_wildcard_conflict() {
        let mut table = PortTable::new();
        table
            .bind(
                bind_config(IpAddress::Ipv4(Ipv4Address::UNSPECIFIED), PORT, false),
                PortProtocol::Tcp,
            )
            .unwrap();
        table.next_ephemeral_port = PORT;

        let (allocated, _) = table
            .bind(bind_config(ipv4(1), 0, false), PortProtocol::Tcp)
            .unwrap();

        assert_eq!(allocated, PORT + 1);
    }
}

/// Interface type.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.0.18/source/include/uapi/linux/if_arp.h#L30>
#[repr(u16)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, TryFromInt)]
pub enum InterfaceType {
    // Arp protocol hardware identifiers
    /// from KA9Q: NET/ROM pseudo
    NETROM = 0,
    /// Ethernet 10Mbps
    ETHER = 1,
    /// Experimental Ethernet
    EETHER = 2,

    // Dummy types for non ARP hardware
    /// IPIP tunnel
    TUNNEL = 768,
    /// IP6IP6 tunnel
    TUNNEL6 = 769,
    /// Frame Relay Access Device
    FRAD = 770,
    /// Zero header length (TUN / raw IP)
    NONE = 65534,
    /// SKIP vif
    SKIP = 771,
    /// Loopback device
    LOOPBACK = 772,
    /// Localtalk device
    LOCALTALK = 773,
    // TODO: This enum is not exhaustive
}

bitflags! {
    /// Interface flags.
    ///
    /// Reference: <https://elixir.bootlin.com/linux/v6.0.18/source/include/uapi/linux/if.h#L82>
    #[derive(Clone, Copy, Debug)]
    pub struct InterfaceFlags: u32 {
        /// Interface is up
        const UP          = 1 << 0;
        /// Broadcast address valid
        const BROADCAST   = 1 << 1;
        /// Turn on debugging
        const DEBUG       = 1 << 2;
        /// Loopback net
        const LOOPBACK    = 1 << 3;
        /// Interface is has p-p link
        const POINTOPOINT = 1 << 4;
        /// Avoid use of trailers
        const NOTRAILERS  = 1 << 5;
        /// Interface RFC2863 OPER_UP
        const RUNNING     = 1 << 6;
        /// No ARP protocol
        const NOARP       = 1 << 7;
        /// Receive all packets
        const PROMISC     = 1 << 8;
        /// Receive all multicast packets
        const ALLMULTI    = 1 << 9;
        /// Master of a load balancer
        const MASTER      = 1 << 10;
        /// Slave of a load balancer
        const SLAVE       = 1 << 11;
        /// Supports multicast
        const MULTICAST   = 1 << 12;
        /// Can set media type
        const PORTSEL     = 1 << 13;
        /// Auto media select active
        const AUTOMEDIA   = 1 << 14;
        /// Dialup device with changing addresses
        const DYNAMIC     = 1 << 15;
        /// Driver signals L1 up
        const LOWER_UP    = 1 << 16;
        /// Driver signals dormant
        const DORMANT     = 1 << 17;
        /// Echo sent packets
        const ECHO        = 1 << 18;
    }
}

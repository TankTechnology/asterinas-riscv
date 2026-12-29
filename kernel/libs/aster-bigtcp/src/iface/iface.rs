// SPDX-License-Identifier: MPL-2.0

use alloc::{sync::Arc, vec::Vec};

use smoltcp::{
    iface::Route,
    wire::{EthernetAddress, Ipv4Address, Ipv4Cidr, Ipv6Cidr},
};

use super::{
    BindPortConfig, BoundTcpPort, BoundUdpPort, IfaceStatsSnapshot, InterfaceFlags, InterfaceName,
    InterfaceType,
};
use crate::{
    errors::BindError,
    ext::Ext,
    socket_table::{TcpSocketSnapshot, UdpSocketSnapshot},
};

/// A network interface.
///
/// A network interface (abbreviated as iface) is a hardware or software component that connects a
/// computer to a network. Network interfaces can be physical components like Ethernet ports or
/// wireless adapters. They can also be virtual interfaces created by software, such as virtual
/// private network (VPN) connections.
pub trait Iface<E>: internal::IfaceInternal<E> + Send + Sync {
    /// Returns the Ethernet address, if the interface uses Ethernet framing.
    fn ethernet_addr(&self) -> Option<EthernetAddress>;

    /// Transmits or receives packets queued in the iface, and updates socket status accordingly.
    fn poll(&self);

    /// Returns the maximum transmission unit.
    fn mtu(&self) -> usize;

    /// Removes any cached ARP entries mapped to the given Ethernet address.
    fn remove_arp_by_mac(&self, _mac: EthernetAddress) {}
}

impl<E: Ext> dyn Iface<E> {
    // FIXME: The reason for binding the socket and the iface together is because there are
    // limitations inside smoltcp. See discussion at
    // <https://github.com/smoltcp-rs/smoltcp/issues/779>.

    /// Binds a TCP port to the iface.
    ///
    /// If no specific port is given in [`BindPortConfig`], the iface will pick up an ephemeral
    /// port.
    pub fn bind_tcp(
        self: &Arc<Self>,
        config: BindPortConfig,
    ) -> Result<BoundTcpPort<E>, BindError> {
        let common = self.common();
        common.bind_tcp(self.clone(), config)
    }

    /// Binds a UDP port to the iface.
    ///
    /// If no specific port is given in [`BindPortConfig`], the iface will pick up an ephemeral
    /// port.
    pub fn bind_udp(
        self: &Arc<Self>,
        config: BindPortConfig,
    ) -> Result<BoundUdpPort<E>, BindError> {
        let common = self.common();
        common.bind_udp(self.clone(), config)
    }

    /// Releases background TCP state after this interface has been withdrawn.
    ///
    /// All user sockets must have closed and polling must have stopped. A closing
    /// connection may still be queued for a retransmission or TIME_WAIT expiry.
    pub fn retire_tcp_connections(&self) {
        self.common().retire_tcp_connections();
    }

    /// Returns the interface index.
    pub fn index(&self) -> u32 {
        self.common().index()
    }

    /// Gets the name of the iface.
    ///
    /// In Linux, the name is usually the driver name followed by a unit number.
    pub fn name(&self) -> &InterfaceName {
        self.common().name()
    }

    /// Returns the packet and byte counters observed by this interface.
    pub fn stats(&self) -> IfaceStatsSnapshot {
        self.common().stats()
    }

    /// Returns the interface type.
    pub fn type_(&self) -> InterfaceType {
        self.common().type_()
    }

    /// Returns the interface flags.
    pub fn flags(&self) -> InterfaceFlags {
        self.common().flags()
    }

    /// Updates the interface flags.
    pub fn set_flags(&self, flags: InterfaceFlags) {
        self.common().set_flags(flags)
    }

    // FIXME: Linux and smoltcp allow multiple IP CIDRs per interface, while the
    // address-related APIs below only account for the first CIDR of each family.

    /// Gets the IPv4 CIDR of the iface, if any.
    pub fn ipv4_cidr(&self) -> Option<Ipv4Cidr> {
        if !self.common().ipv4_activated() {
            return None;
        }
        self.common().ipv4_cidr()
    }

    /// Sets or replaces the IPv4 CIDR of the iface.
    pub fn set_ipv4_cidr(&self, cidr: Ipv4Cidr) {
        self.common().set_ipv4_cidr(cidr);
    }

    /// Installs an IPv4 route on the underlying interface for next-hop resolution.
    pub fn add_ipv4_route(&self, cidr: Ipv4Cidr, gateway: Option<Ipv4Address>) {
        self.common().add_ipv4_route(cidr, gateway);
    }

    /// Gets the configured IPv4 CIDR, including a pending loopback address.
    ///
    /// Static routing tables use it even before the first link activation.
    pub fn configured_ipv4_cidr(&self) -> Option<Ipv4Cidr> {
        self.common().ipv4_cidr()
    }

    /// Gets the IPv6 CIDR of the iface, if any.
    pub fn ipv6_cidr(&self) -> Option<Ipv6Cidr> {
        self.common().ipv6_cidr()
    }

    /// Gets the IPv4 broadcast address of the iface, if any.
    ///
    /// IPv6 does not define broadcast addresses and uses multicast instead.
    pub fn broadcast_addr(&self) -> Option<Ipv4Address> {
        self.common().ipv4_cidr()?.broadcast()
    }

    /// Returns routes currently installed in the interface.
    pub fn routes(&self) -> Vec<Route> {
        self.common().routes()
    }

    /// Returns whether this interface currently has a TCP listener bound to `(addr, port)`.
    pub fn has_listener(&self, addr: smoltcp::wire::IpAddress, port: u16) -> bool {
        self.common().has_listener(addr, port)
    }

    /// Returns a snapshot of all TCP sockets owned by this interface.
    pub fn tcp_socket_snapshots(&self) -> Vec<TcpSocketSnapshot> {
        self.common().tcp_socket_snapshots()
    }

    /// Returns a snapshot of all UDP sockets owned by this interface.
    pub fn udp_socket_snapshots(&self) -> Vec<UdpSocketSnapshot> {
        self.common().udp_socket_snapshots()
    }

    /// Enqueues a pre-built IPv4 packet for transmission to `next_hop` (used by IPv4 forwarding / NAT).
    pub fn enqueue_raw_ipv4(&self, next_hop: Ipv4Address, packet: Vec<u8>) {
        self.common().enqueue_raw_ipv4(next_hop, packet);
    }

    /// Returns a reference to the associated [`ScheduleNextPoll`].
    ///
    /// [`ScheduleNextPoll`]: crate::iface::sched::ScheduleNextPoll
    pub fn sched_poll(&self) -> &E::ScheduleNextPoll {
        self.common().sched_poll()
    }
}

pub(super) mod internal {
    use smoltcp::wire::IpAddress;

    use crate::{ext::Ext, iface::common::IfaceCommon, packet::FreshTxPacket};

    /// An internal trait that abstracts the common part of different ifaces.
    pub trait IfaceInternal<E> {
        fn common(&self) -> &IfaceCommon<E>
        where
            E: Ext;

        /// Allocates a packet buffer for transmission through this iface to the specified
        /// destination address.
        ///
        /// This differs from [`AnyNetworkDevice::alloc_tx_buffer`] in that, if the address is local
        /// (i.e., the interface address itself), the buffer is allocated directly, bypassing the
        /// device-specific allocator and preventing secrets from being leaked to DMA-mapped memory.
        ///
        /// [`AnyNetworkDevice::alloc_tx_buffer`]: crate::device::AnyNetworkDevice::alloc_tx_buffer
        fn alloc_buffer_to_dst(
            &self,
            dst_addr: IpAddress,
            payload_len: usize,
        ) -> Result<FreshTxPacket, ostd::Error>;
    }
}

// SPDX-License-Identifier: MPL-2.0

use alloc::{
    string::{String, ToString},
    vec::Vec,
};

use aster_bigtcp::iface::IfaceStatsSnapshot;

mod iface;
mod nat;
mod route;

pub(crate) use iface::{Iface, tun};
pub(crate) use route::{
    Ipv4RouteSnapshot, add_ipv4_route, ipv4_route_snapshots, lookup_ipv4_route,
};
pub(crate) mod net_ns;
pub(crate) mod socket;
pub(crate) mod uts_ns;

pub(crate) fn init() {
    aster_bigtcp::iface::register_ipv4_forward_hook(nat::handle_ipv4_packet);
    iface::init();
    net_ns::NetNamespace::get_init_singleton();

    socket::vsock::init();
}

/// Returns a snapshot of all TCP sockets across all interfaces.
pub(crate) fn tcp_socket_snapshots(
    net_ns: &net_ns::NetNamespace,
) -> Vec<aster_bigtcp::socket_table::TcpSocketSnapshot> {
    net_ns
        .ifaces()
        .iter()
        .flat_map(|iface| iface.tcp_socket_snapshots())
        .collect()
}

/// Returns a snapshot of all UDP sockets across all interfaces.
pub(crate) fn udp_socket_snapshots(
    net_ns: &net_ns::NetNamespace,
) -> Vec<aster_bigtcp::socket_table::UdpSocketSnapshot> {
    net_ns
        .ifaces()
        .iter()
        .flat_map(|iface| iface.udp_socket_snapshots())
        .collect()
}

/// Returns the current packet counters of every network interface.
pub(crate) fn iface_stats(
    net_ns: &net_ns::NetNamespace,
) -> impl Iterator<Item = (String, IfaceStatsSnapshot)> {
    net_ns.ifaces().into_iter().map(|iface| {
        let name = iface.name().as_str().unwrap_or("?").to_string();
        (name, iface.stats())
    })
}

/// Lazy init should be called after spawning init thread.
pub(crate) fn init_in_first_kthread() {
    iface::init_in_first_kthread();
}

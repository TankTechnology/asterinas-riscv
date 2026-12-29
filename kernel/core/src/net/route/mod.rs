// SPDX-License-Identifier: MPL-2.0

//! Unified IP routing management.
//!
//! This module manages IP route information.
//! Callers can look up the local interface that owns an address when binding a socket,
//! or select an output interface when connecting an unbound socket.

use aster_bigtcp::{
    iface::{InterfaceFlags, InterfaceType},
    wire::{IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv4Cidr, Ipv6Address, Ipv6Cidr},
};
use spin::RwLock;

use self::{manager::RouteManager, rule::Rule};
use super::{iface::Iface, net_ns::NetNamespace};
use crate::prelude::*;

mod entry;
mod manager;
mod rule;
mod table;

use entry::{RouteAddressFamily, RouteEntry, RouteMetric, RouteTableId, RouteType};

pub(super) struct RoutingTables {
    ipv4: RwLock<RouteManager<Ipv4Address>>,
    ipv6: RouteManager<Ipv6Address>,
}

/// A route lookup key for one address family.
#[derive(Clone, Debug)]
struct RouteLookupKey<A: RouteAddressFamily> {
    dst: A,
    // TODO: Add selectors required by route netlink queries,
    // such as a source address, TOS, packet mark, and input/output interface.
}

impl<A: RouteAddressFamily> RouteLookupKey<A> {
    /// Creates a new route lookup key.
    const fn new(dst: A) -> Self {
        Self { dst }
    }

    const fn dst(&self) -> &A {
        &self.dst
    }
}

impl RoutingTables {
    pub(super) fn new(ifaces: &[Arc<Iface>]) -> Self {
        const LOCAL_RULE_PRIORITY: u32 = 0;
        const MAIN_RULE_PRIORITY: u32 = 32766;
        const DEFAULT_RULE_PRIORITY: u32 = 32767;

        let ipv4 = {
            let routes = ifaces.iter().flat_map(iface_ipv4_routes).collect();
            RwLock::new(RouteManager::new(
                &[
                    Rule::lookup(LOCAL_RULE_PRIORITY, RouteTableId::LOCAL),
                    Rule::lookup(MAIN_RULE_PRIORITY, RouteTableId::MAIN),
                    Rule::lookup(DEFAULT_RULE_PRIORITY, RouteTableId::DEFAULT),
                ],
                routes,
            ))
        };

        let ipv6 = {
            let routes = ifaces.iter().flat_map(iface_ipv6_routes).collect();
            RouteManager::new(
                &[
                    Rule::lookup(LOCAL_RULE_PRIORITY, RouteTableId::LOCAL),
                    Rule::lookup(MAIN_RULE_PRIORITY, RouteTableId::MAIN),
                ],
                routes,
            )
        };
        Self { ipv4, ipv6 }
    }
}

/// A read-only view of one installed IPv4 route.
#[derive(Clone)]
pub(crate) struct Ipv4RouteSnapshot {
    pub table: u32,
    pub dst: Ipv4Cidr,
    pub gateway: Option<Ipv4Address>,
    pub iface: Arc<Iface>,
    pub type_: u8,
}

/// Returns all IPv4 routes currently installed in the main routing tables.
pub(crate) fn ipv4_route_snapshots(net_ns: &NetNamespace) -> Vec<Ipv4RouteSnapshot> {
    net_ns
        .routes()
        .ipv4
        .read()
        .snapshots()
        .into_iter()
        .map(route_snapshot)
        .collect()
}

/// Looks up the best IPv4 route for a destination.
pub(crate) fn lookup_ipv4_route(
    net_ns: &NetNamespace,
    dst: Ipv4Address,
) -> Option<Ipv4RouteSnapshot> {
    net_ns
        .routes()
        .ipv4
        .read()
        .lookup_entry(&RouteLookupKey::new(dst))
        .ok()
        .map(route_snapshot)
}

/// Synchronizes the IPv4 local and connected-subnet routes for `iface`.
pub(crate) fn sync_iface_ipv4_routes(net_ns: &NetNamespace, iface: &Arc<Iface>) {
    let mut table = net_ns.routes().ipv4.write();
    table.remove_iface(iface);
    for entry in iface_ipv4_routes(iface) {
        let _ = table.insert(entry);
    }
}

/// Removes all IPv4 routes pointing to `iface`.
pub(crate) fn remove_iface_routes(net_ns: &NetNamespace, iface: &Arc<Iface>) {
    net_ns.routes().ipv4.write().remove_iface(iface);
}

/// Inserts one IPv4 route into a supported routing table.
pub(crate) fn add_ipv4_route(
    net_ns: &NetNamespace,
    dst: Ipv4Cidr,
    gateway: Option<Ipv4Address>,
    iface: Arc<Iface>,
    table: u32,
    metric: u32,
    type_: u8,
) -> Result<()> {
    let table_id = RouteTableId::from_u32(table)
        .ok_or_else(|| errno!(EOPNOTSUPP, "route table is not supported"))?;
    let route_type = RouteType::from_u8(type_)
        .ok_or_else(|| errno!(EOPNOTSUPP, "route type is not supported"))?;
    let entry = RouteEntry::new(
        dst.network(),
        gateway,
        iface.clone(),
        table_id,
        RouteMetric::new(metric),
        route_type,
    )?;
    net_ns.routes().ipv4.write().insert(entry)?;
    iface.add_ipv4_route(dst.network(), gateway);
    Ok(())
}

fn route_snapshot(entry: RouteEntry<Ipv4Address>) -> Ipv4RouteSnapshot {
    Ipv4RouteSnapshot {
        table: entry.table_id().get(),
        dst: *entry.dst(),
        gateway: entry.gateway(),
        iface: entry.output_iface().clone(),
        type_: entry.type_().as_u8(),
    }
}

fn iface_ipv4_routes(iface: &Arc<Iface>) -> Vec<RouteEntry<Ipv4Address>> {
    let mut routes = Vec::new();

    // Derive up to three routes from the interface's IPv4 configuration.
    // They cover its own address, connected network, and broadcast address.
    if let Some(iface_cidr) = iface.configured_ipv4_cidr() {
        let iface_addr = iface_cidr.address();

        // Add a local-table route for the interface's own address.
        let entry = RouteEntry::new(
            Ipv4Cidr::new(iface_addr, 32),
            None,
            iface.clone(),
            RouteTableId::LOCAL,
            RouteMetric::default(),
            RouteType::Local,
        )
        .unwrap();
        routes.push(entry);

        // Add a route for the interface's connected network.
        if iface_cidr.prefix_len() < 32 {
            let (table_id, type_) = if iface.type_() == InterfaceType::LOOPBACK {
                (RouteTableId::LOCAL, RouteType::Local)
            } else {
                (RouteTableId::MAIN, RouteType::Unicast)
            };
            let entry = RouteEntry::new(
                iface_cidr.network(),
                None,
                iface.clone(),
                table_id,
                RouteMetric::default(),
                type_,
            )
            .unwrap();
            routes.push(entry);
        }

        // Add a local-table route for the interface's broadcast address.
        if let Some(broadcast_addr) = iface.broadcast_addr() {
            let entry = RouteEntry::new(
                Ipv4Cidr::new(broadcast_addr, 32),
                None,
                iface.clone(),
                RouteTableId::LOCAL,
                RouteMetric::default(),
                RouteType::Broadcast,
            )
            .unwrap();
            routes.push(entry);
        }
    }

    // Currently, an interface's internal routing table
    // only contains an IPv4 default route (`0.0.0.0/0 via gateway`)
    // configured for an Ethernet interface.
    // Import such a route into the global main table as the default route.
    for route in iface.routes() {
        let (IpCidr::Ipv4(dst), IpAddress::Ipv4(gateway)) = (route.cidr, route.via_router) else {
            continue;
        };
        let entry = RouteEntry::new(
            dst,
            Some(gateway),
            iface.clone(),
            RouteTableId::MAIN,
            RouteMetric::default(),
            RouteType::Unicast,
        )
        .unwrap();
        routes.push(entry);
    }

    routes
}

fn iface_ipv6_routes(iface: &Arc<Iface>) -> Vec<RouteEntry<Ipv6Address>> {
    let mut routes = Vec::new();

    let Some(iface_cidr) = iface.ipv6_cidr() else {
        return routes;
    };

    // Derive up to two routes from the interface's IPv6 configuration.
    // The first covers its own address.
    // For a non-loopback interface, the second covers its connected network.

    // Add a local-table route for the interface's own address.
    let entry = RouteEntry::new(
        Ipv6Cidr::new(iface_cidr.address(), 128),
        None,
        iface.clone(),
        RouteTableId::LOCAL,
        RouteMetric::default(),
        RouteType::Local,
    )
    .unwrap();
    routes.push(entry);

    // TODO: Add a main-table route for the connected network of a non-loopback interface.
    // IPv6 doesn't seem to have a connected network(like `127.0.0.0/8` for IPv4)
    // for the IPv6 loopback address (`::1`), which may need further confirmation.

    // TODO: Import IPv6 routes from the interface's internal routing table
    // once any are configured.

    routes
}

/// Looks up the output interface for an IP destination.
pub(super) fn lookup_iface(net_ns: &NetNamespace, dst: IpAddress) -> Result<Arc<Iface>> {
    let iface = match dst {
        IpAddress::Ipv4(dst) => net_ns
            .routes()
            .ipv4
            .read()
            .lookup_entry(&RouteLookupKey::new(dst))?
            .output_iface()
            .clone(),
        IpAddress::Ipv6(dst) => net_ns
            .routes()
            .ipv6
            .lookup_entry(&RouteLookupKey::new(dst))?
            .output_iface()
            .clone(),
    };
    if iface.type_() == InterfaceType::LOOPBACK {
        let active = match dst {
            IpAddress::Ipv4(_) => iface.ipv4_cidr().is_some(),
            IpAddress::Ipv6(_) => iface.flags().contains(InterfaceFlags::UP),
        };
        if !active {
            return Err(errno!(ENETUNREACH, "the loopback route is not active"));
        }
    }
    Ok(iface)
}

/// Returns the default IPv4 interface for wildcard (`0.0.0.0`) binds.
pub(in crate::net) fn lookup_wildcard_ipv4_iface(net_ns: &NetNamespace) -> Option<Arc<Iface>> {
    let ifaces = net_ns.ifaces();
    ifaces
        .iter()
        .find(|iface| iface.type_() != InterfaceType::LOOPBACK && iface.ipv4_cidr().is_some())
        .or_else(|| {
            ifaces
                .iter()
                .find(|iface| iface.configured_ipv4_cidr().is_some())
        })
        .cloned()
}

/// Returns the default IPv6 interface for wildcard (`::`) binds.
pub(in crate::net) fn lookup_wildcard_ipv6_iface(net_ns: &NetNamespace) -> Option<Arc<Iface>> {
    let ifaces = net_ns.ifaces();
    ifaces
        .iter()
        .find(|iface| iface.type_() != InterfaceType::LOOPBACK && iface.ipv6_cidr().is_some())
        .or_else(|| ifaces.iter().find(|iface| iface.ipv6_cidr().is_some()))
        .cloned()
}

/// Looks up the interface that owns a local IP address.
pub(super) fn lookup_local_iface(net_ns: &NetNamespace, address: IpAddress) -> Result<Arc<Iface>> {
    match address {
        IpAddress::Ipv4(addr) if addr.is_unspecified() => {
            return lookup_wildcard_ipv4_iface(net_ns).ok_or_else(|| {
                errno!(
                    EADDRNOTAVAIL,
                    "the address is not available from the local machine",
                )
            });
        }
        IpAddress::Ipv6(addr) if addr.is_unspecified() => {
            return lookup_wildcard_ipv6_iface(net_ns).ok_or_else(|| {
                errno!(
                    EADDRNOTAVAIL,
                    "the address is not available from the local machine",
                )
            });
        }
        _ => {}
    }

    let (type_, iface) = match address {
        IpAddress::Ipv4(address) => {
            let entry = net_ns
                .routes()
                .ipv4
                .read()
                .lookup_in_local_table(&RouteLookupKey::new(address))
                .ok_or_else(|| {
                    errno!(
                        EADDRNOTAVAIL,
                        "the address is not available from the local machine",
                    )
                })?;
            (entry.type_(), entry.output_iface().clone())
        }
        IpAddress::Ipv6(address) => {
            let entry = net_ns
                .routes()
                .ipv6
                .lookup_in_local_table(&RouteLookupKey::new(address))
                .ok_or_else(|| {
                    errno!(
                        EADDRNOTAVAIL,
                        "the address is not available from the local machine",
                    )
                })?;
            (entry.type_(), entry.output_iface().clone())
        }
    };

    // Linux doesn't check the route type when adding a new route to the local table,
    // so we need to verify that the route type is local when an entry is found.
    // Reference: <https://elixir.bootlin.com/linux/v7.1/source/include/net/inet_sock.h#L441-L451>.
    if type_ != RouteType::Local && type_ != RouteType::Broadcast {
        return Err(errno!(
            EADDRNOTAVAIL,
            "the address is not available from the local machine"
        ));
    }
    Ok(iface)
}

/// Returns whether an endpoint is an IPv4 broadcast destination.
///
/// IPv6 does not define broadcast addresses,
/// so IPv6 endpoints always return `false`.
pub(super) fn is_broadcast_endpoint(net_ns: &NetNamespace, endpoint: &IpEndpoint) -> bool {
    let IpAddress::Ipv4(address) = endpoint.addr else {
        return false;
    };

    address.is_broadcast()
        || net_ns
            .routes()
            .ipv4
            .read()
            .lookup_entry(&RouteLookupKey::new(address))
            .is_ok_and(|entry| entry.type_() == RouteType::Broadcast)
}

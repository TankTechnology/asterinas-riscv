// SPDX-License-Identifier: MPL-2.0

//! Handles IPv4 route dumps, lookups, and insertions for rtnetlink.

use aster_bigtcp::{iface::InterfaceFlags, wire::Ipv4Cidr};

use super::util::{self, ResponseMode};
use crate::{
    net::{
        Ipv4RouteSnapshot, add_ipv4_route, ipv4_route_snapshots, lookup_ipv4_route,
        socket::netlink::{
            message::{CMsgSegHdr, CSegmentType, GetRequestFlags, SegHdrCommonFlags},
            route::message::{CRtMsg, RouteAttr, RouteSegment, RtScope, RtnlSegment},
        },
    },
    prelude::*,
    util::net::CSocketAddrFamily,
};

const LOCAL_ROUTE: u8 = 2;
const BROADCAST_ROUTE: u8 = 3;
const MAIN_TABLE: u8 = 254;
const LOCAL_TABLE: u8 = 255;
const KERNEL_PROTOCOL: u8 = 2;
const BOOT_PROTOCOL: u8 = 3;

pub(super) fn do_get_route(
    net_ns: &crate::net::net_ns::NetNamespace,
    request: &RouteSegment,
) -> Result<Vec<RtnlSegment>> {
    let flags = GetRequestFlags::from_bits_truncate(request.header().flags);
    if !flags.contains(GetRequestFlags::DUMP) {
        return lookup_route(net_ns, request);
    }

    let body = request.body();
    if body.family != CSocketAddrFamily::AF_UNSPEC as u8
        && body.family != CSocketAddrFamily::AF_INET as u8
    {
        return Err(errno!(EAFNOSUPPORT, "route family is not supported"));
    }
    let requested_table = requested_table(request);
    if requested_table != 0
        && requested_table != MAIN_TABLE as u32
        && requested_table != LOCAL_TABLE as u32
    {
        return Err(errno!(EOPNOTSUPP, "route table is not supported"));
    }
    if body.dst_len != 0
        || body.src_len != 0
        || request
            .attrs()
            .iter()
            .any(|attr| !matches!(attr, RouteAttr::Table(_)))
    {
        return Err(errno!(EOPNOTSUPP, "filtered route dumps are not supported"));
    }

    let mut response_segments = Vec::new();
    for route in ipv4_route_snapshots(net_ns) {
        if requested_table != 0 && route.table != requested_table {
            continue;
        }
        response_segments.push(route_to_new_route(request.header(), route));
    }

    util::finish_response(request.header(), ResponseMode::Dump, &mut response_segments);
    Ok(response_segments)
}

/// Handles an `RTM_NEWROUTE` request.
pub(super) fn do_new_route(
    net_ns: &crate::net::net_ns::NetNamespace,
    request: &RouteSegment,
) -> Result<Vec<RtnlSegment>> {
    let body = request.body();
    if body.family != CSocketAddrFamily::AF_INET as u8 {
        return Err(errno!(EAFNOSUPPORT, "route family is not supported"));
    }
    if body.dst_len > 32 || body.src_len != 0 || body.tos != 0 {
        return Err(errno!(EOPNOTSUPP, "route attributes are not supported"));
    }

    let table = requested_table(request);
    if table != 0 && table != 253 && table != MAIN_TABLE as u32 && table != LOCAL_TABLE as u32 {
        return Err(errno!(EOPNOTSUPP, "route table is not supported"));
    }
    let table = if table == 0 { MAIN_TABLE as u32 } else { table };

    let mut destination = None;
    let mut gateway = None;
    let mut output_index = None;
    for attr in request.attrs() {
        match attr {
            RouteAttr::Destination(address) if destination.is_none() => {
                destination = Some(*address);
            }
            RouteAttr::Gateway(address) if gateway.is_none() => {
                gateway = Some(*address);
            }
            RouteAttr::OutputInterface(index) if output_index.is_none() => {
                output_index = Some(*index);
            }
            RouteAttr::PreferredSource(_) => (),
            RouteAttr::Table(_) => (),
            _ => return Err(errno!(EINVAL, "duplicate route attribute")),
        }
    }

    if body.dst_len != 0 && destination.is_none() {
        return Err(errno!(EINVAL, "route destination is missing"));
    }
    let destination = destination.unwrap_or([0, 0, 0, 0]);
    let dst = Ipv4Cidr::new(
        aster_bigtcp::wire::Ipv4Address::new(
            destination[0],
            destination[1],
            destination[2],
            destination[3],
        ),
        body.dst_len,
    );
    let dst = dst.network();
    let gateway = gateway.map(|address| {
        aster_bigtcp::wire::Ipv4Address::new(address[0], address[1], address[2], address[3])
    });

    let iface = if let Some(index) = output_index {
        net_ns
            .ifaces()
            .iter()
            .find(|iface| iface.index() == index)
            .cloned()
            .ok_or_else(|| errno!(ENODEV, "output interface is absent"))?
    } else if gateway.is_some() {
        default_iface(net_ns).ok_or_else(|| errno!(ENETUNREACH, "no output interface"))?
    } else {
        net_ns
            .ifaces()
            .iter()
            .find(|iface| {
                iface
                    .ipv4_cidr()
                    .is_some_and(|cidr| cidr.contains_addr(&dst.address()))
            })
            .cloned()
            .or_else(|| default_iface(net_ns))
            .ok_or_else(|| errno!(ENETUNREACH, "no output interface"))?
    };

    let route_type = if body.type_ == 0 { 1 } else { body.type_ };
    add_ipv4_route(net_ns, dst, gateway, iface, table, 0, route_type)?;

    Ok(Vec::new())
}

fn lookup_route(
    net_ns: &crate::net::net_ns::NetNamespace,
    request: &RouteSegment,
) -> Result<Vec<RtnlSegment>> {
    let body = request.body();
    if body.family != CSocketAddrFamily::AF_INET as u8 {
        return Err(errno!(EAFNOSUPPORT, "route family is not supported"));
    }
    if body.dst_len != 32 || body.src_len != 0 || body.tos != 0 {
        return Err(errno!(EOPNOTSUPP, "route lookup filter is not supported"));
    }

    let mut destination = None;
    for attr in request.attrs() {
        match attr {
            RouteAttr::Destination(address) if destination.is_none() => {
                destination = Some(*address);
            }
            RouteAttr::Table(table) if *table == 0 || *table == MAIN_TABLE as u32 => (),
            _ => {
                return Err(errno!(EOPNOTSUPP, "route lookup filter is not supported"));
            }
        }
    }
    if body.table != 0 && body.table != MAIN_TABLE {
        return Err(errno!(EOPNOTSUPP, "route table is not supported"));
    }
    let Some(destination) = destination else {
        return Err(errno!(EINVAL, "route lookup destination is missing"));
    };
    let target = aster_bigtcp::wire::Ipv4Address::new(
        destination[0],
        destination[1],
        destination[2],
        destination[3],
    );
    let mut route = lookup_ipv4_route(net_ns, target)
        .ok_or_else(|| errno!(ENETUNREACH, "no route to destination"))?;

    // A limited broadcast uses the selected interface directly, even when
    // the matching entry is a default route with a gateway.
    if target.is_broadcast() {
        route.type_ = BROADCAST_ROUTE;
        route.gateway = None;
    }

    // Local delivery uses loopback. Keep the address-owning interface for
    // preferred source selection and for subsequent routing table dumps.
    let output_index = if route.type_ == LOCAL_ROUTE {
        let loopback = net_ns.loopback();
        if !loopback.flags().contains(InterfaceFlags::UP) {
            return Err(errno!(ENETUNREACH, "loopback interface is down"));
        }
        loopback.index()
    } else {
        route.iface.index()
    };
    Ok(vec![route_to_lookup(
        request.header(),
        target,
        route,
        output_index,
    )])
}

fn route_to_lookup(
    request_header: &CMsgSegHdr,
    target: aster_bigtcp::wire::Ipv4Address,
    route: Ipv4RouteSnapshot,
    output_index: u32,
) -> RtnlSegment {
    let scope = match route.type_ {
        LOCAL_ROUTE => RtScope::HOST,
        BROADCAST_ROUTE => RtScope::LINK,
        _ => RtScope::UNIVERSE,
    };
    let mut attrs = vec![
        RouteAttr::Destination(target.octets()),
        RouteAttr::OutputInterface(output_index),
    ];
    if let Some(gateway) = route.gateway {
        attrs.push(RouteAttr::Gateway(gateway.octets()));
    }
    if let Some(cidr) = route.iface.ipv4_cidr() {
        attrs.push(RouteAttr::PreferredSource(cidr.address().octets()));
    }

    new_route(
        request_header,
        RouteSpec {
            table: MAIN_TABLE,
            dst_len: 32,
            protocol: 0,
            scope,
            route_type: route.type_,
            flags: 0x200,
        },
        attrs,
    )
}

fn requested_table(request: &RouteSegment) -> u32 {
    request
        .attrs()
        .iter()
        .find_map(|attr| match attr {
            RouteAttr::Table(table) => Some(*table),
            _ => None,
        })
        .unwrap_or(request.body().table as u32)
}

fn route_to_new_route(request_header: &CMsgSegHdr, route: Ipv4RouteSnapshot) -> RtnlSegment {
    let dst_len = route.dst.prefix_len();
    let scope = match route.type_ {
        2 => RtScope::HOST,
        3 => RtScope::LINK,
        _ if route.gateway.is_some() => RtScope::UNIVERSE,
        _ => RtScope::LINK,
    };
    let protocol = if dst_len == 0 {
        BOOT_PROTOCOL
    } else {
        KERNEL_PROTOCOL
    };

    let mut attrs = Vec::new();
    if dst_len != 0 {
        attrs.push(RouteAttr::Destination(
            route.dst.network().address().octets(),
        ));
    }
    attrs.push(RouteAttr::OutputInterface(route.iface.index()));
    if let Some(gateway) = route.gateway {
        attrs.push(RouteAttr::Gateway(gateway.octets()));
    }
    if dst_len != 0
        && let Some(cidr) = route.iface.ipv4_cidr()
    {
        attrs.push(RouteAttr::PreferredSource(cidr.address().octets()));
    }

    new_route(
        request_header,
        RouteSpec {
            table: route.table as u8,
            dst_len,
            protocol,
            scope,
            route_type: route.type_,
            flags: 0,
        },
        attrs,
    )
}

fn default_iface(net_ns: &crate::net::net_ns::NetNamespace) -> Option<Arc<crate::net::Iface>> {
    net_ns
        .ifaces()
        .iter()
        .find(|iface| iface.type_() != aster_bigtcp::iface::InterfaceType::LOOPBACK)
        .cloned()
        .or_else(|| net_ns.ifaces().iter().next().cloned())
}

struct RouteSpec {
    table: u8,
    dst_len: u8,
    protocol: u8,
    scope: RtScope,
    route_type: u8,
    flags: u32,
}

fn new_route(request_header: &CMsgSegHdr, spec: RouteSpec, attrs: Vec<RouteAttr>) -> RtnlSegment {
    let header = CMsgSegHdr {
        len: 0,
        type_: CSegmentType::NEWROUTE as _,
        flags: SegHdrCommonFlags::empty().bits(),
        seq: request_header.seq,
        pid: request_header.pid,
    };
    let body = CRtMsg {
        family: CSocketAddrFamily::AF_INET as _,
        dst_len: spec.dst_len,
        src_len: 0,
        tos: 0,
        table: spec.table,
        protocol: spec.protocol,
        scope: spec.scope as _,
        type_: spec.route_type,
        flags: spec.flags,
    };
    RtnlSegment::NewRoute(RouteSegment::new(header, body, attrs))
}

// SPDX-License-Identifier: MPL-2.0

use aster_bigtcp::{
    errors::BindError,
    iface::BindPortConfig,
    wire::{IpAddress, IpEndpoint, Ipv4Address, Ipv6Address},
};

use crate::{
    net::{
        iface::{Iface, InterfaceType},
        net_ns::NetNamespace,
        socket::util::check_port_privilege,
    },
    prelude::*,
};

fn get_iface_to_bind(ip_addr: &IpAddress, net_ns: &NetNamespace) -> Option<Arc<Iface>> {
    // The address is resolved against the socket's network namespace.
    match *ip_addr {
        IpAddress::Ipv4(ipv4_addr) => {
            if ipv4_addr.is_unspecified() {
                // INADDR_ANY (0.0.0.0) — bind to the default interface.
                return Some(net_ns.default_iface().clone());
            }
            net_ns
                .ifaces()
                .iter()
                .find(|iface| {
                    iface
                        .ipv4_cidr()
                        .is_some_and(|cidr| cidr.address() == ipv4_addr)
                })
                .map(Clone::clone)
        }
        IpAddress::Ipv6(ipv6_addr) => {
            if ipv6_addr.is_unspecified() {
                // in6addr_any (::) — bind to the default interface with IPv6.
                return Some(net_ns.default_iface().clone());
            }
            net_ns
                .ifaces()
                .iter()
                .find(|iface| {
                    iface
                        .ipv6_cidr()
                        .is_some_and(|cidr| cidr.address() == ipv6_addr)
                })
                .map(Clone::clone)
        }
    }
}

fn mapped_ipv4_addr(ipv6_addr: Ipv6Address) -> Option<Ipv4Address> {
    let bits = ipv6_addr.to_bits();
    (bits >> 32 == 0xffff).then(|| Ipv4Address::from_bits(bits as u32))
}

/// Get a suitable iface to deal with sendto/connect request if the socket is not bound to an iface.
/// If the remote address is loopback/unspecified or matches a local iface, use that iface;
/// otherwise choose a non-loopback interface configured for the target address family.
fn get_ephemeral_iface(remote_ip_addr: &IpAddress, net_ns: &NetNamespace) -> Option<Arc<Iface>> {
    // The interface is chosen from the socket's network namespace.
    match remote_ip_addr {
        IpAddress::Ipv4(remote_ipv4_addr) => {
            if remote_ipv4_addr.is_loopback() || remote_ipv4_addr.is_unspecified() {
                return Some(net_ns.loopback().clone());
            }

            if let Some(iface) = net_ns.ifaces().iter().find(|iface| {
                iface
                    .ipv4_cidr()
                    .is_some_and(|cidr| cidr.address() == *remote_ipv4_addr)
            }) {
                return Some(iface.clone());
            }

            // FIXME: Instead of hardcoding the rules here, we should choose the
            // outbound interface according to the routing table.
            let default_iface = net_ns.default_iface();
            if default_iface.type_() != InterfaceType::LOOPBACK
                && default_iface.ipv4_cidr().is_some()
            {
                return Some(default_iface.clone());
            }

            net_ns
                .ifaces()
                .iter()
                .find(|iface| {
                    iface.type_() != InterfaceType::LOOPBACK && iface.ipv4_cidr().is_some()
                })
                .cloned()
        }
        IpAddress::Ipv6(remote_ipv6_addr) => {
            if let Some(mapped_ipv4) = mapped_ipv4_addr(*remote_ipv6_addr) {
                return get_ephemeral_iface(&IpAddress::Ipv4(mapped_ipv4), net_ns);
            }

            if remote_ipv6_addr.is_loopback() || remote_ipv6_addr.is_unspecified() {
                return Some(net_ns.loopback().clone());
            }

            if let Some(iface) = net_ns.ifaces().iter().find(|iface| {
                iface
                    .ipv6_cidr()
                    .is_some_and(|cidr| cidr.address() == *remote_ipv6_addr)
            }) {
                return Some(iface.clone());
            }

            // External IPv6 traffic requires a non-loopback interface configured
            // with an IPv6 address; never blackhole global IPv6 onto loopback.
            let default_iface = net_ns.default_iface();
            if default_iface.type_() != InterfaceType::LOOPBACK
                && default_iface.ipv6_cidr().is_some()
            {
                return Some(default_iface.clone());
            }

            net_ns
                .ifaces()
                .iter()
                .find(|iface| {
                    iface.type_() != InterfaceType::LOOPBACK && iface.ipv6_cidr().is_some()
                })
                .cloned()
        }
    }
}

pub(super) fn resolve_bind_iface_and_config(
    endpoint: &IpEndpoint,
    can_reuse: bool,
    dual_stack: bool,
    net_ns: &NetNamespace,
) -> Result<(Arc<Iface>, BindPortConfig)> {
    check_port_privilege(endpoint.port, net_ns)?;

    let iface = match get_iface_to_bind(&endpoint.addr, net_ns) {
        Some(iface) => iface,
        None => {
            return_errno_with_message!(
                Errno::EADDRNOTAVAIL,
                "the address is not available from the local machine"
            );
        }
    };

    let bind_port_config = if dual_stack {
        BindPortConfig::new_dual_stack(*endpoint, can_reuse)
    } else {
        BindPortConfig::new(*endpoint, can_reuse)
    };

    Ok((iface, bind_port_config))
}

impl From<BindError> for Error {
    fn from(value: BindError) -> Self {
        match value {
            BindError::Exhausted => {
                Error::with_message(Errno::EAGAIN, "no ephemeral port is available")
            }
            BindError::InUse => {
                Error::with_message(Errno::EADDRINUSE, "the address is already in use")
            }
        }
    }
}

pub(super) fn get_ephemeral_endpoint(
    remote_endpoint: &IpEndpoint,
    net_ns: &NetNamespace,
) -> Option<IpEndpoint> {
    let iface = get_ephemeral_iface(&remote_endpoint.addr, net_ns)?;
    match remote_endpoint.addr {
        IpAddress::Ipv4(_) => {
            let ipv4_cidr = iface.ipv4_cidr()?;
            Some(IpEndpoint::new(IpAddress::Ipv4(ipv4_cidr.address()), 0))
        }
        IpAddress::Ipv6(ipv6_addr) => {
            if let Some(ipv6_cidr) = iface.ipv6_cidr() {
                return Some(IpEndpoint::new(IpAddress::Ipv6(ipv6_cidr.address()), 0));
            }
            if mapped_ipv4_addr(ipv6_addr).is_some() && iface.ipv4_cidr().is_some() {
                return Some(IpEndpoint::new(
                    IpAddress::Ipv6(Ipv6Address::UNSPECIFIED),
                    0,
                ));
            }
            None
        }
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;
    use crate::process::UserNamespace;

    #[ktest]
    fn external_ipv6_is_unreachable_without_non_loopback_ipv6_iface() {
        crate::time::clocks::init_for_ktest();
        let net_ns = NetNamespace::new_child(UserNamespace::get_init_singleton().clone());
        let external_v6 = IpEndpoint::new(
            IpAddress::Ipv6(Ipv6Address::new(
                0x2408, 0x873d, 0x22, 0x1834, 0, 0xff, 0xb080, 1,
            )),
            443,
        );
        assert!(get_ephemeral_endpoint(&external_v6, &net_ns).is_none());
    }
}

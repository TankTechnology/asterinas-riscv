// SPDX-License-Identifier: MPL-2.0

use aster_bigtcp::wire::{IpAddress, IpEndpoint, Ipv4Address, Ipv6Address};

use crate::{net::socket::util::SocketAddr, prelude::*};

impl TryFrom<SocketAddr> for IpEndpoint {
    type Error = Error;

    fn try_from(value: SocketAddr) -> Result<Self> {
        match value {
            SocketAddr::IPv4(addr, port) => Ok(IpEndpoint::new(addr.into(), port)),
            SocketAddr::IPv6(addr, port) => Ok(IpEndpoint::new(addr.into(), port)),
            _ => Err(errno!(
                EAFNOSUPPORT,
                "the address is in an unsupported address family"
            )),
        }
    }
}

impl From<IpEndpoint> for SocketAddr {
    fn from(endpoint: IpEndpoint) -> Self {
        let port = endpoint.port;
        match endpoint.addr {
            IpAddress::Ipv4(addr) => SocketAddr::IPv4(addr, port),
            IpAddress::Ipv6(addr) => SocketAddr::IPv6(addr, port),
        }
    }
}

/// An IPv4 local endpoint, which indicates that the local endpoint is unspecified.
///
/// According to the Linux man pages and the Linux implementation, `getsockname()` will _not_ fail
/// even if the socket is unbound. Instead, it will return an unspecified socket address. This
/// unspecified endpoint helps with that.
pub(super) const UNSPECIFIED_LOCAL_ENDPOINT: IpEndpoint =
    IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::UNSPECIFIED), 0);

/// An IPv6 local endpoint, which indicates that the local endpoint is unspecified.
pub(super) const UNSPECIFIED_LOCAL_ENDPOINT_V6: IpEndpoint =
    IpEndpoint::new(IpAddress::Ipv6(Ipv6Address::UNSPECIFIED), 0);

/// Address family for IP sockets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IpAddressFamily {
    IPv4,
    IPv6,
}

impl IpAddressFamily {
    /// Convert a socket address to the address family used by the transport.
    pub(super) fn transport_endpoint(
        self,
        mut endpoint: IpEndpoint,
        v6only: bool,
    ) -> Result<IpEndpoint> {
        if Self::from(endpoint.addr) != self {
            return Err(errno!(
                EAFNOSUPPORT,
                "the address family does not match the socket"
            ));
        }
        if let IpAddress::Ipv6(addr) = endpoint.addr
            && let Some(ipv4) = addr.to_ipv4_mapped()
        {
            if v6only {
                return Err(errno!(EAFNOSUPPORT, "IPv4 is disabled on this socket"));
            }
            endpoint.addr = IpAddress::Ipv4(ipv4);
        }
        Ok(endpoint)
    }

    /// Present IPv4 peers of an AF_INET6 socket as IPv4-mapped addresses.
    pub(super) fn socket_addr(self, endpoint: IpEndpoint) -> SocketAddr {
        match (self, endpoint.addr) {
            (Self::IPv6, IpAddress::Ipv4(addr)) => {
                SocketAddr::IPv6(addr.to_ipv6_mapped(), endpoint.port)
            }
            _ => endpoint.into(),
        }
    }

    /// Returns the unspecified endpoint for this address family.
    pub(super) const fn unspecified_endpoint(&self) -> IpEndpoint {
        match self {
            IpAddressFamily::IPv4 => UNSPECIFIED_LOCAL_ENDPOINT,
            IpAddressFamily::IPv6 => UNSPECIFIED_LOCAL_ENDPOINT_V6,
        }
    }
}

// Note: This does not handle IPv4-mapped IPv6 addresses. When `IPV6_V6ONLY` is set,
// IPv4-mapped addresses are not permitted, so this function cannot be used to determine
// whether such an address is acceptable.
impl From<IpAddress> for IpAddressFamily {
    fn from(addr: IpAddress) -> Self {
        match addr {
            IpAddress::Ipv4(_) => IpAddressFamily::IPv4,
            IpAddress::Ipv6(_) => IpAddressFamily::IPv6,
        }
    }
}

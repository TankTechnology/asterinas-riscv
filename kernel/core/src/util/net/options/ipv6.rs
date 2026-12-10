// SPDX-License-Identifier: MPL-2.0

use int_to_c_enum::TryFromInt;

use super::{RawSocketOption, SocketOption, impl_raw_sock_option_get_only, impl_raw_socket_option};
use crate::{
    net::socket::ip::options::{
        MulticastHops, UnicastHops, V6Mtu, V6MtuDiscover, V6MulticastLoop, V6Only, V6RecvHopLimit,
        V6RecvPktInfo, V6RecvTclass, V6Recverr, V6Tclass,
    },
    prelude::*,
};

/// IPv6 socket option names from `linux/in6.h`.
#[expect(non_camel_case_types)]
#[expect(clippy::upper_case_acronyms)]
#[repr(i32)]
#[derive(Clone, Copy, Debug, TryFromInt)]
pub(crate) enum CIpv6OptionName {
    UNICAST_HOPS = 16,
    MULTICAST_HOPS = 18,
    MULTICAST_LOOP = 19,
    MTU_DISCOVER = 23,
    MTU = 24,
    RECVERR = 25,
    V6ONLY = 26,
    RECVPKTINFO = 49,
    RECVHOPLIMIT = 51,
    RECVTCLASS = 66,
    TCLASS = 67,
}

pub(crate) fn new_ipv6_option(name: i32) -> Result<Box<dyn RawSocketOption>> {
    let name = CIpv6OptionName::try_from(name).map_err(|_| Errno::ENOPROTOOPT)?;
    match name {
        CIpv6OptionName::UNICAST_HOPS => Ok(Box::new(UnicastHops::new())),
        CIpv6OptionName::MULTICAST_HOPS => Ok(Box::new(MulticastHops::new())),
        CIpv6OptionName::MULTICAST_LOOP => Ok(Box::new(V6MulticastLoop::new())),
        CIpv6OptionName::MTU_DISCOVER => Ok(Box::new(V6MtuDiscover::new())),
        CIpv6OptionName::MTU => Ok(Box::new(V6Mtu::new())),
        CIpv6OptionName::RECVERR => Ok(Box::new(V6Recverr::new())),
        CIpv6OptionName::V6ONLY => Ok(Box::new(V6Only::new())),
        CIpv6OptionName::RECVPKTINFO => Ok(Box::new(V6RecvPktInfo::new())),
        CIpv6OptionName::RECVHOPLIMIT => Ok(Box::new(V6RecvHopLimit::new())),
        CIpv6OptionName::RECVTCLASS => Ok(Box::new(V6RecvTclass::new())),
        CIpv6OptionName::TCLASS => Ok(Box::new(V6Tclass::new())),
    }
}

impl_raw_socket_option!(UnicastHops);
impl_raw_socket_option!(MulticastHops);
impl_raw_socket_option!(V6MulticastLoop);
impl_raw_socket_option!(V6MtuDiscover);
impl_raw_sock_option_get_only!(V6Mtu);
impl_raw_socket_option!(V6Recverr);
impl_raw_socket_option!(V6Only);
impl_raw_socket_option!(V6RecvPktInfo);
impl_raw_socket_option!(V6RecvHopLimit);
impl_raw_socket_option!(V6RecvTclass);
impl_raw_socket_option!(V6Tclass);

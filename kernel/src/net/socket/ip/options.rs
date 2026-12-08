// SPDX-License-Identifier: MPL-2.0

use core::num::NonZeroU8;

use aster_bigtcp::socket::NeedIfacePoll;

use crate::{
    net::socket::options::{
        SocketOption,
        macros::{impl_socket_options, sock_option_mut, sock_option_ref},
    },
    prelude::*,
};

/// IP-level socket options.
#[derive(Clone, Copy, CopyGetters, Debug, Setters)]
#[get_copy = "pub"]
#[set = "pub"]
pub(super) struct IpOptionSet {
    tos: u8,
    ttl: IpTtl,
    hdrincl: bool,
    pktinfo: bool,
    mtu_discover: i32,
    recverr: bool,
    recvttl: bool,
    recvtos: bool,
    freebind: bool,
    bind_address_no_port: bool,
    multicast_ttl: u8,
    multicast_loop: bool,
}

const DEFAULT_TTL: u8 = 64;
const DEFAULT_MULTICAST_TTL: u8 = 1;
const DEFAULT_MTU_DISCOVER_WANT: i32 = 1;
const MAX_MTU_DISCOVER_MODE: i32 = 5;
const DEFAULT_LINK_MTU: i32 = 1500;
pub(super) const INET_ECN_MASK: u8 = 3;

impl IpOptionSet {
    pub(super) const fn new_tcp() -> Self {
        Self {
            tos: 0,
            ttl: IpTtl(None),
            hdrincl: false,
            pktinfo: false,
            mtu_discover: DEFAULT_MTU_DISCOVER_WANT,
            recverr: false,
            recvttl: false,
            recvtos: false,
            freebind: false,
            bind_address_no_port: false,
            multicast_ttl: DEFAULT_MULTICAST_TTL,
            multicast_loop: true,
        }
    }

    pub(super) const fn new_udp() -> Self {
        Self {
            tos: 0,
            ttl: IpTtl(None),
            hdrincl: false,
            pktinfo: false,
            mtu_discover: DEFAULT_MTU_DISCOVER_WANT,
            recverr: false,
            recvttl: false,
            recvtos: false,
            freebind: false,
            bind_address_no_port: false,
            multicast_ttl: DEFAULT_MULTICAST_TTL,
            multicast_loop: true,
        }
    }

    pub(super) fn get_option(&self, option: &mut dyn SocketOption) -> Result<()> {
        sock_option_mut!(match option {
            ip_tos @ Tos => {
                let tos = self.tos();
                ip_tos.set(tos as _);
            }
            ip_ttl @ Ttl => {
                let ttl = self.ttl();
                ip_ttl.set(ttl);
            }
            ip_hdrincl @ Hdrincl => {
                let hdrincl = self.hdrincl();
                ip_hdrincl.set(hdrincl);
            }
            ip_pktinfo @ PktInfo => {
                ip_pktinfo.set(self.pktinfo());
            }
            ip_mtu_discover @ MtuDiscover => {
                ip_mtu_discover.set(self.mtu_discover());
            }
            ip_recverr @ Recverr => {
                let recverr = self.recverr();
                ip_recverr.set(recverr);
            }
            ip_recvttl @ RecvTtl => {
                ip_recvttl.set(self.recvttl());
            }
            ip_recvtos @ RecvTos => {
                ip_recvtos.set(self.recvtos());
            }
            ip_mtu @ Mtu => {
                ip_mtu.set(DEFAULT_LINK_MTU);
            }
            ip_freebind @ FreeBind => {
                ip_freebind.set(self.freebind());
            }
            ip_bind_no_port @ BindAddressNoPort => {
                ip_bind_no_port.set(self.bind_address_no_port());
            }
            ip_mcast_ttl @ MulticastTtl => {
                ip_mcast_ttl.set(self.multicast_ttl() as i32);
            }
            ip_mcast_loop @ MulticastLoop => {
                ip_mcast_loop.set(self.multicast_loop());
            }
            _ => return_errno_with_message!(Errno::ENOPROTOOPT, "the socket option is unknown"),
        });

        Ok(())
    }

    pub(super) fn set_option(
        &mut self,
        option: &dyn SocketOption,
        socket: &dyn SetIpLevelOption,
    ) -> Result<NeedIfacePoll> {
        sock_option_ref!(match option {
            ip_tos @ Tos => {
                let old_value = self.tos();
                let mut val = *ip_tos.get().unwrap() as u8;
                val &= !INET_ECN_MASK;
                val |= old_value & INET_ECN_MASK;
                self.set_tos(val);
            }
            ip_ttl @ Ttl => {
                let ttl = ip_ttl.get().unwrap();
                self.set_ttl(*ttl);
            }
            ip_hdrincl @ Hdrincl => {
                let hdrincl = ip_hdrincl.get().unwrap();
                socket.set_hdrincl(*hdrincl)?;
                self.set_hdrincl(*hdrincl);
            }
            ip_pktinfo @ PktInfo => {
                self.set_pktinfo(*ip_pktinfo.get().unwrap());
            }
            ip_mtu_discover @ MtuDiscover => {
                let mode = *ip_mtu_discover.get().unwrap();
                if !(0..=MAX_MTU_DISCOVER_MODE).contains(&mode) {
                    return_errno_with_message!(Errno::EINVAL, "invalid IP_MTU_DISCOVER value");
                }
                self.set_mtu_discover(mode);
            }
            ip_recverr @ Recverr => {
                let recverr = ip_recverr.get().unwrap();
                self.set_recverr(*recverr);
            }
            ip_recvttl @ RecvTtl => {
                self.set_recvttl(*ip_recvttl.get().unwrap());
            }
            ip_recvtos @ RecvTos => {
                self.set_recvtos(*ip_recvtos.get().unwrap());
            }
            ip_freebind @ FreeBind => {
                self.set_freebind(*ip_freebind.get().unwrap());
            }
            ip_bind_no_port @ BindAddressNoPort => {
                self.set_bind_address_no_port(*ip_bind_no_port.get().unwrap());
            }
            ip_mcast_ttl @ MulticastTtl => {
                let val = *ip_mcast_ttl.get().unwrap();
                let ttl = if val == -1 {
                    DEFAULT_MULTICAST_TTL
                } else if (0..=255).contains(&val) {
                    val as u8
                } else {
                    return_errno_with_message!(Errno::EINVAL, "invalid IP_MULTICAST_TTL value");
                };
                self.set_multicast_ttl(ttl);
            }
            ip_mcast_loop @ MulticastLoop => {
                self.set_multicast_loop(*ip_mcast_loop.get().unwrap());
            }
            _ => return_errno_with_message!(
                Errno::ENOPROTOOPT,
                "the socket option to be set is unknown"
            ),
        });

        Ok(NeedIfacePoll::FALSE)
    }
}

impl_socket_options!(
    pub struct Tos(i32);
    pub struct Ttl(IpTtl);
    pub struct Hdrincl(bool);
    pub struct PktInfo(bool);
    pub struct MtuDiscover(i32);
    pub struct Recverr(bool);
    pub struct RecvTtl(bool);
    pub struct RecvTos(bool);
    pub struct Mtu(i32);
    pub struct FreeBind(bool);
    pub struct BindAddressNoPort(bool);
    pub struct MulticastTtl(i32);
    pub struct MulticastLoop(bool);
    /// Whether an IPv6 socket accepts only IPv6 traffic.
    pub struct V6Only(bool);
    pub struct UnicastHops(i32);
    pub struct MulticastHops(i32);
    pub struct V6MulticastLoop(bool);
    pub struct V6MtuDiscover(i32);
    pub struct V6Mtu(i32);
    pub struct V6Recverr(bool);
    pub struct V6RecvPktInfo(bool);
    pub struct V6RecvHopLimit(bool);
    pub struct V6RecvTclass(bool);
    pub struct V6Tclass(i32);
);

#[derive(Clone, Copy, Debug)]
pub struct IpTtl(Option<NonZeroU8>);

impl IpTtl {
    pub const fn new(val: Option<NonZeroU8>) -> Self {
        Self(val)
    }

    pub const fn get(&self) -> u8 {
        if let Some(val) = self.0 {
            val.get()
        } else {
            DEFAULT_TTL
        }
    }
}

pub(super) trait SetIpLevelOption {
    fn set_hdrincl(&self, _hdrincl: bool) -> Result<()>;
}

/// IPv6-level socket options.
#[derive(Clone, Copy, Debug)]
pub(super) struct Ipv6OptionSet {
    v6only: bool,
    unicast_hops: u8,
    multicast_hops: u8,
    multicast_loop: bool,
    mtu_discover: i32,
    recverr: bool,
    recvpktinfo: bool,
    recvhoplimit: bool,
    recvtclass: bool,
    tclass: u8,
}

impl Ipv6OptionSet {
    pub(super) const fn new() -> Self {
        // Linux enables IPv4-mapped IPv6 addresses by default.
        Self {
            v6only: false,
            unicast_hops: DEFAULT_TTL,
            multicast_hops: DEFAULT_MULTICAST_TTL,
            multicast_loop: true,
            mtu_discover: DEFAULT_MTU_DISCOVER_WANT,
            recverr: false,
            recvpktinfo: false,
            recvhoplimit: false,
            recvtclass: false,
            tclass: 0,
        }
    }

    pub(super) const fn v6only(&self) -> bool {
        self.v6only
    }

    pub(super) fn get_option(&self, option: &mut dyn SocketOption) -> Result<()> {
        sock_option_mut!(match option {
            v6only @ V6Only => {
                v6only.set(self.v6only);
            }
            hops @ UnicastHops => {
                hops.set(self.unicast_hops as i32);
            }
            mcast_hops @ MulticastHops => {
                mcast_hops.set(self.multicast_hops as i32);
            }
            mcast_loop @ V6MulticastLoop => {
                mcast_loop.set(self.multicast_loop);
            }
            mtu_disc @ V6MtuDiscover => {
                mtu_disc.set(self.mtu_discover);
            }
            mtu @ V6Mtu => {
                mtu.set(DEFAULT_LINK_MTU);
            }
            recverr @ V6Recverr => {
                recverr.set(self.recverr);
            }
            pktinfo @ V6RecvPktInfo => {
                pktinfo.set(self.recvpktinfo);
            }
            hoplimit @ V6RecvHopLimit => {
                hoplimit.set(self.recvhoplimit);
            }
            recvtclass @ V6RecvTclass => {
                recvtclass.set(self.recvtclass);
            }
            tclass @ V6Tclass => {
                tclass.set(self.tclass as i32);
            }
            _ => return_errno_with_message!(Errno::ENOPROTOOPT, "the socket option is unknown"),
        });
        Ok(())
    }

    pub(super) fn set_option(
        &mut self,
        option: &dyn SocketOption,
        is_socket_bound: bool,
    ) -> Result<()> {
        sock_option_ref!(match option {
            v6only @ V6Only => {
                if is_socket_bound {
                    return_errno_with_message!(
                        Errno::EINVAL,
                        "IPV6_V6ONLY cannot be changed after binding the socket"
                    );
                }
                self.v6only = *v6only.get().unwrap();
            }
            hops @ UnicastHops => {
                let val = *hops.get().unwrap();
                self.unicast_hops = if val == -1 {
                    DEFAULT_TTL
                } else if (0..=255).contains(&val) {
                    val as u8
                } else {
                    return_errno_with_message!(Errno::EINVAL, "invalid IPV6_UNICAST_HOPS value");
                };
            }
            mcast_hops @ MulticastHops => {
                let val = *mcast_hops.get().unwrap();
                self.multicast_hops = if val == -1 {
                    DEFAULT_MULTICAST_TTL
                } else if (0..=255).contains(&val) {
                    val as u8
                } else {
                    return_errno_with_message!(Errno::EINVAL, "invalid IPV6_MULTICAST_HOPS value");
                };
            }
            mcast_loop @ V6MulticastLoop => {
                self.multicast_loop = *mcast_loop.get().unwrap();
            }
            mtu_disc @ V6MtuDiscover => {
                let mode = *mtu_disc.get().unwrap();
                if !(0..=MAX_MTU_DISCOVER_MODE).contains(&mode) {
                    return_errno_with_message!(Errno::EINVAL, "invalid IPV6_MTU_DISCOVER value");
                }
                self.mtu_discover = mode;
            }
            recverr @ V6Recverr => {
                self.recverr = *recverr.get().unwrap();
            }
            pktinfo @ V6RecvPktInfo => {
                self.recvpktinfo = *pktinfo.get().unwrap();
            }
            hoplimit @ V6RecvHopLimit => {
                self.recvhoplimit = *hoplimit.get().unwrap();
            }
            recvtclass @ V6RecvTclass => {
                self.recvtclass = *recvtclass.get().unwrap();
            }
            tclass @ V6Tclass => {
                let val = *tclass.get().unwrap();
                self.tclass = if val == -1 {
                    0
                } else if (0..=255).contains(&val) {
                    val as u8
                } else {
                    return_errno_with_message!(Errno::EINVAL, "invalid IPV6_TCLASS value");
                };
            }
            _ => return_errno_with_message!(Errno::ENOPROTOOPT, "the socket option is unknown"),
        });
        Ok(())
    }
}

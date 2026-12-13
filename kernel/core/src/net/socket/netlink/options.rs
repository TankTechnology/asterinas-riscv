// SPDX-License-Identifier: MPL-2.0

use crate::{
    net::socket::options::{
        SocketOption,
        macros::{impl_socket_options, sock_option_mut},
    },
    prelude::*,
};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NetlinkOptionSet {
    // Binding can be deferred until after a change of credentials.
    pub(super) opener_net_admin: bool,
    pktinfo: bool,
    no_enobufs: bool,
    listen_all_nsid: bool,
    cap_ack: bool,
    ext_ack: bool,
    strict_check: bool,
}

impl NetlinkOptionSet {
    pub(super) fn new() -> Self {
        Self {
            opener_net_admin: crate::net::socket::util::options::check_net_admin(
                crate::net::net_ns::current_net_ns().owner(),
            )
            .is_ok(),
            pktinfo: false,
            no_enobufs: false,
            listen_all_nsid: false,
            cap_ack: false,
            ext_ack: false,
            strict_check: false,
        }
    }

    pub(super) const fn pktinfo(&self) -> bool {
        self.pktinfo
    }

    pub(super) fn set_pktinfo(&mut self, pktinfo: bool) {
        self.pktinfo = pktinfo;
    }

    pub(super) fn set_no_enobufs(&mut self, no_enobufs: bool) {
        self.no_enobufs = no_enobufs;
    }

    pub(super) fn set_listen_all_nsid(&mut self, listen_all_nsid: bool) {
        self.listen_all_nsid = listen_all_nsid;
    }

    pub(super) fn set_cap_ack(&mut self, cap_ack: bool) {
        self.cap_ack = cap_ack;
    }

    pub(super) fn set_ext_ack(&mut self, ext_ack: bool) {
        self.ext_ack = ext_ack;
    }

    pub(super) const fn strict_check(&self) -> bool {
        self.strict_check
    }

    pub(super) fn set_strict_check(&mut self, strict_check: bool) {
        self.strict_check = strict_check;
    }

    pub(super) fn get_option(&self, option: &mut dyn SocketOption) -> Result<()> {
        sock_option_mut!(match option {
            pktinfo @ PktInfo => {
                pktinfo.set(self.pktinfo);
            }
            no_enobufs @ NoEnobufs => {
                no_enobufs.set(self.no_enobufs);
            }
            listen_all @ ListenAllNsid => {
                listen_all.set(self.listen_all_nsid);
            }
            cap_ack @ CapAck => {
                cap_ack.set(self.cap_ack);
            }
            ext_ack @ ExtAck => {
                ext_ack.set(self.ext_ack);
            }
            strict @ StrictCheck => {
                strict.set(self.strict_check);
            }
            _ => return Err(errno!(ENOPROTOOPT, "the socket option is unknown")),
        });
        Ok(())
    }
}

impl_socket_options!(
    pub(crate) struct AddMembership(u32);
    pub(crate) struct DropMembership(u32);
    pub(crate) struct PktInfo(bool);
    pub(crate) struct NoEnobufs(bool);
    pub(crate) struct ListenAllNsid(bool);
    pub(crate) struct ListMemberships(Vec<u32>);
    pub(crate) struct CapAck(bool);
    pub(crate) struct ExtAck(bool);
    pub(crate) struct StrictCheck(bool);
);

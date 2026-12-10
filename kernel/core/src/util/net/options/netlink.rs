// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::{RawSocketOption, SocketOption};
use crate::{
    context::current_userspace,
    net::socket::netlink::{
        AddMembership, CapAck, DropMembership, ExtAck, ListMemberships, ListenAllNsid, NoEnobufs,
        PktInfo, StrictCheck,
    },
    prelude::*,
};

/// Socket options for netlink socket.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.0.9/source/include/uapi/linux/netlink.h#L149>.
#[expect(non_camel_case_types)]
#[expect(clippy::upper_case_acronyms)]
#[repr(i32)]
#[derive(Clone, Copy, Debug, TryFromInt)]
pub(crate) enum CNetlinkOptionName {
    ADD_MEMBERSHIP = 1,
    DROP_MEMBERSHIP = 2,
    PKTINFO = 3,
    NO_ENOBUFS = 5,
    LISTEN_ALL_NSID = 8,
    LIST_MEMBERSHIPS = 9,
    CAP_ACK = 10,
    EXT_ACK = 11,
    GET_STRICT_CHK = 12,
}

pub(crate) fn new_netlink_option(name: i32) -> Result<Box<dyn RawSocketOption>> {
    let name = CNetlinkOptionName::try_from(name).map_err(|_| Errno::ENOPROTOOPT)?;
    match name {
        CNetlinkOptionName::ADD_MEMBERSHIP => Ok(Box::new(AddMembership::new())),
        CNetlinkOptionName::DROP_MEMBERSHIP => Ok(Box::new(DropMembership::new())),
        CNetlinkOptionName::PKTINFO => Ok(Box::new(PktInfo::new())),
        CNetlinkOptionName::NO_ENOBUFS => Ok(Box::new(NoEnobufs::new())),
        CNetlinkOptionName::LISTEN_ALL_NSID => Ok(Box::new(ListenAllNsid::new())),
        CNetlinkOptionName::LIST_MEMBERSHIPS => Ok(Box::new(ListMemberships::new())),
        CNetlinkOptionName::CAP_ACK => Ok(Box::new(CapAck::new())),
        CNetlinkOptionName::EXT_ACK => Ok(Box::new(ExtAck::new())),
        CNetlinkOptionName::GET_STRICT_CHK => Ok(Box::new(StrictCheck::new())),
    }
}

trait ReadNetlinkOption: Sized {
    fn read_netlink_option(addr: Vaddr, max_len: u32) -> Result<Self>;
}

// Netlink treats short inputs as zero and rejects short output buffers.
macro_rules! impl_raw_netlink_socket_option {
    ($option:ty) => {
        impl RawSocketOption for $option {
            fn read_from_user(&mut self, addr: Vaddr, max_len: u32) -> Result<()> {
                let input = ReadNetlinkOption::read_netlink_option(addr, max_len)?;
                self.set(input);
                Ok(())
            }

            fn write_to_user(&self, addr: Vaddr, max_len: &mut u32) -> Result<usize> {
                use $crate::util::net::options::utils::WriteToUser;

                // Reference: <https://elixir.bootlin.com/linux/v7.1/source/net/netlink/af_netlink.c#L1786-L1787>.
                if *max_len < size_of::<u32>() as u32 {
                    return Err(errno!(EINVAL, "max_len is too short"));
                }

                let output = self.get().unwrap();
                output.write_to_user(addr, *max_len)
            }

            fn as_sock_option_mut(&mut self) -> &mut dyn SocketOption {
                self
            }

            fn as_sock_option(&self) -> &dyn SocketOption {
                self
            }
        }
    };
}

macro_rules! impl_raw_netlink_sock_option_set_only {
    ($option:ty) => {
        impl RawSocketOption for $option {
            fn read_from_user(&mut self, addr: Vaddr, max_len: u32) -> Result<()> {
                let input = ReadNetlinkOption::read_netlink_option(addr, max_len)?;
                self.set(input);
                Ok(())
            }

            fn write_to_user(&self, _addr: Vaddr, _max_len: &mut u32) -> Result<usize> {
                return Err(errno!(ENOPROTOOPT, "the option is setter-only"));
            }

            fn as_sock_option_mut(&mut self) -> &mut dyn SocketOption {
                self
            }

            fn as_sock_option(&self) -> &dyn SocketOption {
                self
            }
        }
    };
}

impl_raw_netlink_sock_option_set_only!(AddMembership);
impl_raw_netlink_sock_option_set_only!(DropMembership);
impl_raw_netlink_socket_option!(PktInfo);
impl_raw_netlink_socket_option!(NoEnobufs);
impl_raw_netlink_socket_option!(ListenAllNsid);
impl_raw_netlink_socket_option!(CapAck);
impl_raw_netlink_socket_option!(ExtAck);
impl_raw_netlink_socket_option!(StrictCheck);

impl RawSocketOption for ListMemberships {
    fn read_from_user(&mut self, _addr: Vaddr, _max_len: u32) -> Result<()> {
        Err(errno!(ENOPROTOOPT, "the option is getter-only"))
    }

    fn write_to_user(&self, addr: Vaddr, max_len: &mut u32) -> Result<usize> {
        let groups: &[u32] = self.get().map(Vec::as_slice).unwrap_or(&[]);
        let needed = size_of_val(groups) as u32;

        if addr != 0 {
            let count = (*max_len as usize / size_of::<u32>()).min(groups.len());
            for (i, group) in groups.iter().take(count).enumerate() {
                current_userspace!().write_val(addr + i * size_of::<u32>(), group)?;
            }
        }

        *max_len = needed;
        Ok(needed as usize)
    }

    fn as_sock_option_mut(&mut self) -> &mut dyn SocketOption {
        self
    }

    fn as_sock_option(&self) -> &dyn SocketOption {
        self
    }
}

impl ReadNetlinkOption for u32 {
    fn read_netlink_option(addr: Vaddr, max_len: u32) -> Result<Self> {
        // Short inputs must not access user memory.
        // Reference: <https://elixir.bootlin.com/linux/v7.1/source/net/netlink/af_netlink.c#L1658-L1660>.
        if max_len >= size_of::<u32>() as u32 {
            Ok(current_userspace!().read_val::<u32>(addr)?)
        } else {
            Ok(0)
        }
    }
}

impl ReadNetlinkOption for bool {
    fn read_netlink_option(addr: Vaddr, max_len: u32) -> Result<Self> {
        Ok(u32::read_netlink_option(addr, max_len)? != 0)
    }
}

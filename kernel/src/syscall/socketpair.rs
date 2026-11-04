// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::file::{
        FileLike,
        file_table::{FdFlags, RawFileDesc},
    },
    net::socket::unix::{UnixDatagramSocket, UnixStreamSocket},
    prelude::*,
    util::net::{CSocketAddrFamily, Protocol, SOCK_TYPE_MASK, SockFlags, SockType},
};

pub fn sys_socketpair(
    domain: i32,
    type_: i32,
    protocol: i32,
    sv: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    // As in `socket(2)`, an unknown or unspecified address family is
    // `EAFNOSUPPORT`; the type and protocol are checked afterwards.
    let domain = CSocketAddrFamily::try_from(domain)
        .map_err(|_| Error::with_message(Errno::EAFNOSUPPORT, "unsupported address family"))?;
    if domain == CSocketAddrFamily::AF_UNSPEC {
        return_errno_with_message!(Errno::EAFNOSUPPORT, "unsupported address family");
    }
    let sock_type = SockType::try_from(type_ & SOCK_TYPE_MASK)?;
    let sock_flags = SockFlags::from_bits_truncate(type_ & !SOCK_TYPE_MASK);
    let protocol = Protocol::try_from(protocol)?;
    debug!(
        "domain = {:?}, sock_type = {:?}, sock_flags = {:?}, protocol = {:?}",
        domain, sock_type, sock_flags, protocol
    );

    macro_rules! file_pair {
        ($expr:expr) => {{
            let (socket_a, socket_b) = $expr;
            (socket_a as Arc<dyn FileLike>, socket_b as Arc<dyn FileLike>)
        }};
    }

    let nonblocking = sock_flags.contains(SockFlags::SOCK_NONBLOCK);
    let (socket_a, socket_b) = match (domain, sock_type) {
        (CSocketAddrFamily::AF_UNIX, SockType::SOCK_STREAM) => {
            file_pair!(UnixStreamSocket::new_pair(nonblocking, sock_type))
        }
        (CSocketAddrFamily::AF_UNIX, SockType::SOCK_SEQPACKET) => {
            file_pair!(UnixStreamSocket::new_pair(nonblocking, sock_type))
        }
        (CSocketAddrFamily::AF_UNIX, SockType::SOCK_RAW | SockType::SOCK_DGRAM) => {
            file_pair!(UnixDatagramSocket::new_pair(nonblocking))
        }
        // A stream or datagram socket with the matching Internet protocol is a
        // valid `socket(2)` request, but Internet sockets cannot be paired:
        // Linux reports `EOPNOTSUPP`, not `EPROTONOSUPPORT`.
        (CSocketAddrFamily::AF_INET | CSocketAddrFamily::AF_INET6, SockType::SOCK_STREAM)
            if matches!(Protocol::try_from(protocol), Ok(Protocol::IPPROTO_TCP)) =>
        {
            return_errno_with_message!(Errno::EOPNOTSUPP, "TCP sockets do not support socketpair")
        }
        (CSocketAddrFamily::AF_INET | CSocketAddrFamily::AF_INET6, SockType::SOCK_DGRAM)
            if matches!(Protocol::try_from(protocol), Ok(Protocol::IPPROTO_UDP)) =>
        {
            return_errno_with_message!(Errno::EOPNOTSUPP, "UDP sockets do not support socketpair")
        }
        _ => return_errno_with_message!(
            Errno::EPROTONOSUPPORT,
            "creating a socket pair for this family is not supported"
        ),
    };

    let socket_fds = {
        let file_table = ctx.thread_local.borrow_file_table();
        let mut file_table_locked = file_table.unwrap().write();
        let fd_flags = if sock_flags.contains(SockFlags::SOCK_CLOEXEC) {
            FdFlags::CLOEXEC
        } else {
            FdFlags::empty()
        };
        let fd_a = file_table_locked.insert(socket_a, fd_flags)?;
        // Both descriptors must fit: roll the first one back if the table is
        // full, so a failed `socketpair(2)` leaves no descriptor behind.
        let fd_b = match file_table_locked.insert(socket_b, fd_flags) {
            Ok(fd) => fd,
            Err(err) => {
                drop(file_table_locked.close_file(fd_a));
                return Err(err);
            }
        };
        SocketFds(fd_a.into(), fd_b.into())
    };
    ctx.user_space().write_val(sv, &socket_fds)?;

    Ok(SyscallReturn::Return(0))
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct SocketFds(RawFileDesc, RawFileDesc);

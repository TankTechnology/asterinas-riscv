// SPDX-License-Identifier: MPL-2.0

use ostd::{mm::VmIo, task::Task};

use super::{
    RawSocketOption, impl_raw_sock_option_get_only, impl_raw_socket_option, utils::ReadFromUser,
};
use crate::{
    context::current_userspace,
    net::socket::options::{
        AcceptConn, AttachFilter, Broadcast, DetachFilter, DontRoute, Error, KeepAlive, Linger,
        OobInline, PassCred, PeerCred, PeerGroups, Priority, RecvBuf, RecvBufForce, RecvTimeout,
        ReuseAddr, ReusePort, SendBuf, SendBufForce, SendTimeout, SockDomain, SocketOption,
        SocketProtocol, SocketType, Timestamp, TimestampNs,
    },
    prelude::*,
    process::Gid,
};

/// Socket level options.
///
/// The definition is from <https://elixir.bootlin.com/linux/v6.0.9/source/include/uapi/asm-generic/socket.h>.
#[expect(non_camel_case_types)]
#[expect(clippy::upper_case_acronyms)]
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, TryFromInt)]
enum CSocketOptionName {
    DEBUG = 1,
    REUSEADDR = 2,
    TYPE = 3,
    ERROR = 4,
    DONTROUTE = 5,
    BROADCAST = 6,
    SNDBUF = 7,
    RCVBUF = 8,
    KEEPALIVE = 9,
    OOBINLINE = 10,
    NO_CHECK = 11,
    PRIORITY = 12,
    LINGER = 13,
    BSDCOMPAT = 14,
    REUSEPORT = 15,
    PASSCRED = 16,
    PEERCRED = 17,
    RCVTIMEO_OLD = 20,
    SNDTIMEO_OLD = 21,
    ATTACH_FILTER = 26,
    DETACH_FILTER = 27,
    TIMESTAMP = 29,
    ACCPETCONN = 30,
    PEERSEC = 31,
    SNDBUFFORCE = 32,
    RCVBUFFORCE = 33,
    TIMESTAMPNS = 35,
    PROTOCOL = 38,
    DOMAIN = 39,
    PEERGROUPS = 59,
    RCVTIMEO_NEW = 66,
    SNDTIMEO_NEW = 67,
}

pub(crate) fn new_socket_option(name: i32) -> Result<Box<dyn RawSocketOption>> {
    let name = CSocketOptionName::try_from(name).map_err(|_| Errno::ENOPROTOOPT)?;
    match name {
        CSocketOptionName::REUSEADDR => Ok(Box::new(ReuseAddr::new())),
        CSocketOptionName::TYPE => Ok(Box::new(SocketType::new())),
        CSocketOptionName::PROTOCOL => Ok(Box::new(SocketProtocol::new())),
        CSocketOptionName::ERROR => Ok(Box::new(Error::new())),
        CSocketOptionName::DONTROUTE => Ok(Box::new(DontRoute::new())),
        CSocketOptionName::BROADCAST => Ok(Box::new(Broadcast::new())),
        CSocketOptionName::SNDBUF => Ok(Box::new(SendBuf::new())),
        CSocketOptionName::RCVBUF => Ok(Box::new(RecvBuf::new())),
        CSocketOptionName::KEEPALIVE => Ok(Box::new(KeepAlive::new())),
        CSocketOptionName::OOBINLINE => Ok(Box::new(OobInline::new())),
        CSocketOptionName::PRIORITY => Ok(Box::new(Priority::new())),
        CSocketOptionName::LINGER => Ok(Box::new(Linger::new())),
        // On 64-bit systems, the old and new timeout options share the same
        // `timeval_t` layout and can use the same handlers. A 32-bit userspace
        // ABI would need separate handlers for the old and new layouts.
        CSocketOptionName::RCVTIMEO_OLD | CSocketOptionName::RCVTIMEO_NEW => {
            Ok(Box::new(RecvTimeout::new()))
        }
        CSocketOptionName::SNDTIMEO_OLD | CSocketOptionName::SNDTIMEO_NEW => {
            Ok(Box::new(SendTimeout::new()))
        }
        CSocketOptionName::REUSEPORT => Ok(Box::new(ReusePort::new())),
        CSocketOptionName::PASSCRED => Ok(Box::new(PassCred::new())),
        CSocketOptionName::PEERCRED => Ok(Box::new(PeerCred::new())),
        CSocketOptionName::ATTACH_FILTER => Ok(Box::new(AttachFilter::new())),
        CSocketOptionName::DETACH_FILTER => Ok(Box::new(DetachFilter::new())),
        CSocketOptionName::ACCPETCONN => Ok(Box::new(AcceptConn::new())),
        CSocketOptionName::SNDBUFFORCE => Ok(Box::new(SendBufForce::new())),
        CSocketOptionName::RCVBUFFORCE => Ok(Box::new(RecvBufForce::new())),
        CSocketOptionName::PEERGROUPS => Ok(Box::new(PeerGroups::new())),
        CSocketOptionName::TIMESTAMP => Ok(Box::new(Timestamp::new())),
        CSocketOptionName::TIMESTAMPNS => Ok(Box::new(TimestampNs::new())),
        CSocketOptionName::DOMAIN => Ok(Box::new(SockDomain::new())),
        _ => Err(errno!(ENOPROTOOPT, "unsupported socket-level option")),
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct CSockFprog {
    len: u16,
    _pad: [u8; 6],
    filter: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct CSockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

impl RawSocketOption for AttachFilter {
    fn read_from_user(&mut self, addr: Vaddr, max_len: u32) -> Result<()> {
        const BPF_MAXINSNS: usize = 4096;
        if (max_len as usize) < size_of::<CSockFprog>() {
            return Err(errno!(EINVAL, "sock_fprog buffer is too small"));
        }
        let fprog = current_userspace!().read_val::<CSockFprog>(addr)?;
        let len = fprog.len as usize;
        if len == 0 || len > BPF_MAXINSNS {
            return Err(errno!(EINVAL, "invalid BPF program length"));
        }
        let mut insns = Vec::with_capacity(len);
        for idx in 0..len {
            let insn = current_userspace!()
                .read_val::<CSockFilter>(fprog.filter + idx * size_of::<CSockFilter>())?;
            let class = insn.code & 0x07;
            if class == 0x05 {
                let op = insn.code & 0xf0;
                if op == 0x00 {
                    let target = (idx + 1).checked_add(insn.k as usize);
                    if target.is_none_or(|t| t >= len) {
                        return Err(errno!(EINVAL, "BPF jump target out of bounds"));
                    }
                } else {
                    if idx + 1 + (insn.jt as usize) >= len || idx + 1 + (insn.jf as usize) >= len {
                        return Err(errno!(EINVAL, "BPF conditional jump out of bounds"));
                    }
                }
            }
            let packed = (insn.code as u64)
                | ((insn.jt as u64) << 16)
                | ((insn.jf as u64) << 24)
                | ((insn.k as u64) << 32);
            insns.push(packed);
        }
        if let Some(&last) = insns.last()
            && (last & 0x07) != 0x06
        {
            return Err(errno!(EINVAL, "BPF program must end with RET"));
        }
        self.set(insns);
        Ok(())
    }

    fn write_to_user(&self, _addr: Vaddr, _max_len: &mut u32) -> Result<usize> {
        Err(errno!(ENOPROTOOPT, "SO_GET_FILTER is not supported"))
    }

    fn as_sock_option_mut(&mut self) -> &mut dyn SocketOption {
        self
    }

    fn as_sock_option(&self) -> &dyn SocketOption {
        self
    }
}

impl RawSocketOption for DetachFilter {
    fn read_from_user(&mut self, addr: Vaddr, max_len: u32) -> Result<()> {
        if max_len >= size_of::<i32>() as u32 && addr != 0 {
            let _ = i32::read_from_user(addr, max_len)?;
        }
        self.set(0);
        Ok(())
    }

    fn write_to_user(&self, _addr: Vaddr, _max_len: &mut u32) -> Result<usize> {
        Err(errno!(ENOPROTOOPT, "SO_DETACH_FILTER is write-only"))
    }

    fn as_sock_option_mut(&mut self) -> &mut dyn SocketOption {
        self
    }

    fn as_sock_option(&self) -> &dyn SocketOption {
        self
    }
}

impl_raw_socket_option!(ReuseAddr);
impl_raw_sock_option_get_only!(SocketType);
impl_raw_sock_option_get_only!(SocketProtocol);
impl_raw_sock_option_get_only!(Error);
impl_raw_socket_option!(DontRoute);
impl_raw_socket_option!(Broadcast);
impl_raw_socket_option!(SendBuf);
impl_raw_socket_option!(RecvBuf);
impl_raw_socket_option!(KeepAlive);
impl_raw_socket_option!(OobInline);
impl_raw_socket_option!(Priority);
impl_raw_socket_option!(Linger);
impl_raw_socket_option!(RecvTimeout);
impl_raw_socket_option!(SendTimeout);
impl_raw_socket_option!(ReusePort);
impl_raw_socket_option!(PassCred);
impl_raw_sock_option_get_only!(PeerCred);
impl_raw_sock_option_get_only!(AcceptConn);
impl_raw_socket_option!(SendBufForce);
impl_raw_socket_option!(RecvBufForce);
impl_raw_socket_option!(Timestamp);
impl_raw_socket_option!(TimestampNs);
impl_raw_sock_option_get_only!(SockDomain);

// SO_PEERGROUPS is a read-only option. However, calling setsockopt on SO_PEERGROUPS will return EINVAL
// instead of ENOPROTOOPT like other options. Therefore, we manually implement `RawSocketOption` for it.
impl RawSocketOption for PeerGroups {
    fn read_from_user(&mut self, _addr: Vaddr, _max_len: u32) -> Result<()> {
        Err(errno!(EINVAL, "the option is getter-only"))
    }

    fn write_to_user(&self, addr: Vaddr, buffer_len: &mut u32) -> Result<usize> {
        let groups = self.get().unwrap();

        let old_len = *buffer_len;
        *buffer_len = (groups.len() * size_of::<Gid>()) as u32;
        if old_len < *buffer_len {
            return Err(errno!(ERANGE, "the buffer is too small"));
        }

        let task = Task::current().unwrap();
        let user_ns = task.as_thread_local().unwrap().borrow_user_ns();
        for (i, gid) in groups.iter().enumerate() {
            let dst = addr + i * size_of::<Gid>();
            current_userspace!().write_val(dst, &user_ns.map_kgid(*gid))?;
        }

        Ok(*buffer_len as usize)
    }

    fn as_sock_option_mut(&mut self) -> &mut dyn SocketOption {
        self
    }

    fn as_sock_option(&self) -> &dyn SocketOption {
        self
    }
}

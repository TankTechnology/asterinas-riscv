// SPDX-License-Identifier: MPL-2.0

use aster_rights::ReadDupOp;
use spin::Once;
use takeable::Takeable;

use super::{
    connected::{Connected, ConnectedHandle},
    init::Init,
    listener::{Backlog, Listener, get_backlog},
};
use crate::{
    events::IoEvents,
    fs::{
        file::{FileCommon, FileLike, StatusFlags},
        pseudofs::SockFs,
        utils::EndpointState,
    },
    net::{
        net_ns::{NetNamespace, current_net_ns},
        socket::{
            Socket,
            options::{
                Error as SocketError, PeerCred, PeerGroups, SocketOption, macros::sock_option_mut,
            },
            private::SocketPrivate,
            unix::{
                CUserCred, UnixSocketAddr, cred::SocketCred, ctrl_msg::AuxiliaryData,
                scm_graph::SocketNode,
            },
            util::{
                ControlMessage, MessageHeader, RecvFlags, RecvOutput, SendFlags, SockShutdownCmd,
                SocketAddr,
                options::{
                    GetSocketLevelOption, SetSocketLevelOption, SocketOptionSet, SocketTimeouts,
                },
            },
        },
    },
    prelude::*,
    process::{
        Gid,
        signal::{PollHandle, Pollable, Pollee},
    },
    util::{MultiRead, MultiWrite, net::SockType},
};

pub struct UnixStreamSocket {
    // Lock order: `state` first, `options` second
    state: RwMutex<Takeable<State>>,
    fast_connected: Once<ConnectedHandle>,
    options: RwLock<OptionSet>,
    timeouts: SocketTimeouts,

    socket_type: SockType,
    scm_node: SocketNode,
    pollee: Pollee,
    net_ns: Arc<NetNamespace>,
    common: FileCommon,
}

enum State {
    Init(Init),
    Listen(Listener),
    Connected(Connected),
}

impl State {
    pub(self) fn check_io_events(&self) -> IoEvents {
        let mut events = IoEvents::empty();

        let is_read_shutdown = self.is_read_shutdown();
        let is_write_shutdown = self.is_write_shutdown();

        if is_read_shutdown {
            // The socket is shut down in one direction: the remote socket has shut down for
            // writing or the local socket has shut down for reading.
            events |= IoEvents::RDHUP | IoEvents::IN;

            if is_write_shutdown {
                // The socket is shut down in both directions. Neither reading nor writing is
                // possible.
                events |= IoEvents::HUP;
            }
        }

        if is_write_shutdown && !matches!(self, State::Listen(_)) {
            // The socket is shut down in another direction: The remote socket has shut down for
            // reading or the local socket has shut down for writing.
            events |= IoEvents::OUT;
        }

        events |= match self {
            State::Init(init) => init.check_io_events(),
            State::Listen(listener) => listener.check_io_events(),
            State::Connected(connected) => connected.check_io_events(),
        };

        events
    }

    fn is_read_shutdown(&self) -> bool {
        match self {
            State::Init(init) => init.is_read_shutdown(),
            State::Listen(listener) => listener.is_read_shutdown(),
            State::Connected(connected) => connected.is_read_shutdown(),
        }
    }

    fn is_write_shutdown(&self) -> bool {
        match self {
            State::Init(init) => init.is_write_shutdown(),
            State::Listen(listener) => listener.is_write_shutdown(),
            State::Connected(connected) => connected.is_write_shutdown(),
        }
    }

    pub(self) fn peer_cred(&self) -> Option<CUserCred> {
        match self {
            Self::Init(_) => None,
            Self::Listen(listener) => Some(listener.cred().to_effective_c_cred()),
            Self::Connected(connected) => Some(connected.peer_cred().to_effective_c_cred()),
        }
    }

    pub(self) fn peer_groups(&self) -> Result<Arc<[Gid]>> {
        match self {
            State::Init(_) => {
                return_errno_with_message!(Errno::ENODATA, "the socket does not have peer groups")
            }
            State::Listen(listener) => Ok(listener.cred().groups()),
            State::Connected(connected) => Ok(connected.peer_cred().groups()),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct OptionSet {
    socket: SocketOptionSet,
}

impl OptionSet {
    pub(super) fn new() -> Self {
        Self {
            socket: SocketOptionSet::new_unix_stream(),
        }
    }

    /// Creates a new option set for an accepted socket.
    ///
    /// This should work together with [`Self::apply_to_listener`] to pass the necessary flags from
    /// a listening socket to an accepted socket. See the references below for a list of socket
    /// options that should be inherited this way.
    ///
    /// Reference:
    /// <https://elixir.bootlin.com/linux/v6.18.6/source/net/unix/af_unix.c#L1765>
    /// <https://elixir.bootlin.com/linux/v6.18.6/source/include/net/sock.h#L543-L550>
    pub(super) fn new_accepted(is_pass_cred: bool) -> Self {
        let mut result = Self::new();
        if is_pass_cred {
            result.socket.set_pass_cred(is_pass_cred);
        }
        result
    }

    pub(super) fn apply_to_connected(&self, connected: &Connected) {
        if self.socket.pass_cred() {
            connected.set_pass_cred(true);
        }
    }

    pub(self) fn apply_to_listener(&self, listener: &Listener) {
        if self.socket.pass_cred() {
            listener.set_pass_cred(true);
        }
    }
}

impl UnixStreamSocket {
    pub fn new(is_nonblocking: bool, socket_type: SockType) -> Arc<Self> {
        debug_assert!(
            socket_type == SockType::SOCK_STREAM || socket_type == SockType::SOCK_SEQPACKET
        );

        Self::new_init(Init::new(), is_nonblocking, socket_type)
    }

    fn new_init(init: Init, is_nonblocking: bool, socket_type: SockType) -> Arc<Self> {
        let status_flags = if is_nonblocking {
            StatusFlags::O_NONBLOCK
        } else {
            StatusFlags::empty()
        };
        Arc::new(Self {
            state: RwMutex::new(Takeable::new(State::Init(init))),
            fast_connected: Once::new(),
            options: RwLock::new(OptionSet::new()),
            timeouts: SocketTimeouts::new(),
            socket_type,
            scm_node: SocketNode::new(),
            pollee: Pollee::new(),
            net_ns: current_net_ns(),
            common: FileCommon::new(SockFs::new_path(), status_flags),
        })
    }

    pub(in crate::net::socket::unix) fn scm_node(&self) -> &SocketNode {
        &self.scm_node
    }

    pub fn new_pair(is_nonblocking: bool, socket_type: SockType) -> (Arc<Self>, Arc<Self>) {
        debug_assert!(
            socket_type == SockType::SOCK_STREAM || socket_type == SockType::SOCK_SEQPACKET
        );

        let cred = SocketCred::<ReadDupOp>::new_current();

        let (conn_a, conn_b) = Connected::new_pair(
            None,
            None,
            EndpointState::default(),
            EndpointState::default(),
            cred.dup().restrict(),
            cred.restrict(),
        );
        let net_ns = current_net_ns();
        (
            Self::new_connected(
                conn_a,
                OptionSet::new(),
                is_nonblocking,
                socket_type,
                net_ns.clone(),
            ),
            Self::new_connected(
                conn_b,
                OptionSet::new(),
                is_nonblocking,
                socket_type,
                net_ns,
            ),
        )
    }

    pub(super) fn new_connected(
        mut connected: Connected,
        options: OptionSet,
        is_nonblocking: bool,
        socket_type: SockType,
        net_ns: Arc<NetNamespace>,
    ) -> Arc<Self> {
        let scm_node = SocketNode::new();
        if connected.has_owner() {
            connected.replace_owner(&scm_node);
        } else {
            connected.attach_owner(&scm_node);
        }
        let cloned_pollee = connected.cloned_pollee();
        let fast_connected = Once::new();
        let handle = connected.handle();
        fast_connected.call_once(|| handle);
        let status_flags = if is_nonblocking {
            StatusFlags::O_NONBLOCK
        } else {
            StatusFlags::empty()
        };
        Arc::new(Self {
            state: RwMutex::new(Takeable::new(State::Connected(connected))),
            fast_connected,
            options: RwLock::new(options),
            timeouts: SocketTimeouts::new(),
            socket_type,
            scm_node,
            pollee: cloned_pollee,
            net_ns,
            common: FileCommon::new(SockFs::new_path(), status_flags),
        })
    }

    fn try_send(
        &self,
        buf: &mut dyn MultiRead,
        aux_data: &mut AuxiliaryData,
        _flags: SendFlags,
    ) -> Result<usize> {
        if let Some(connected) = self.fast_connected.get() {
            return connected.try_write(buf, aux_data, self.is_seqpacket());
        }
        match self.state.read().as_ref() {
            State::Connected(connected) => connected.try_write(buf, aux_data, self.is_seqpacket()),
            State::Init(_) | State::Listen(_) => {
                return_errno_with_message!(Errno::ENOTCONN, "the socket is not connected")
            }
        }
    }

    fn try_recv(
        &self,
        buf: &mut dyn MultiWrite,
        flags: RecvFlags,
    ) -> Result<(RecvOutput, Vec<ControlMessage>)> {
        if let Some(connected) = self.fast_connected.get() {
            return connected.try_read(buf, self.is_seqpacket(), flags);
        }
        match self.state.read().as_ref() {
            State::Connected(connected) => connected.try_read(buf, self.is_seqpacket(), flags),
            State::Init(_) | State::Listen(_) => {
                return_errno_with_message!(Errno::EINVAL, "the socket is not connected")
            }
        }
    }

    fn try_connect(&self, backlog: &Arc<Backlog>) -> Result<()> {
        let mut state = self.state.write();

        state.borrow_result(|owned_state| {
            let init = match owned_state {
                State::Init(init) => init,
                State::Listen(listener) => {
                    return (
                        State::Listen(listener),
                        Err(Error::with_message(
                            Errno::EINVAL,
                            "the socket is listening",
                        )),
                    );
                }
                State::Connected(connected) => {
                    return (
                        State::Connected(connected),
                        Err(Error::with_message(
                            Errno::EISCONN,
                            "the socket is connected",
                        )),
                    );
                }
            };

            let connected = match backlog.push_incoming(
                init,
                self.pollee.clone(),
                &self.options.read(),
                self.is_seqpacket(),
                &self.scm_node,
            ) {
                Ok(connected) => connected,
                Err((err, init)) => return (State::Init(init), Err(err)),
            };
            let handle = connected.handle();
            self.fast_connected.call_once(|| handle);

            (State::Connected(connected), Ok(()))
        })
    }

    fn try_accept(&self, is_nonblocking: bool) -> Result<(Arc<dyn FileLike>, SocketAddr)> {
        match self.state.read().as_ref() {
            State::Listen(listen) => {
                listen.try_accept(self.socket_type, is_nonblocking, self.net_ns.clone()) as _
            }
            State::Init(_) | State::Connected(_) => {
                return_errno_with_message!(Errno::EINVAL, "the socket is not listening")
            }
        }
    }

    fn is_seqpacket(&self) -> bool {
        self.socket_type == SockType::SOCK_SEQPACKET
    }
}

pub(super) const SHUT_READ_EVENTS: IoEvents =
    IoEvents::RDHUP.union(IoEvents::IN).union(IoEvents::HUP);
pub(super) const SHUT_WRITE_EVENTS: IoEvents = IoEvents::OUT.union(IoEvents::HUP);

impl Pollable for UnixStreamSocket {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.pollee.poll_with(mask, poller, || {
            if let Some(connected) = self.fast_connected.get() {
                connected.check_full_io_events()
            } else {
                self.state.read().check_io_events()
            }
        })
    }
}

impl SocketPrivate for UnixStreamSocket {
    fn is_nonblocking(&self) -> bool {
        self.common.is_nonblocking()
    }
}

impl Socket for UnixStreamSocket {
    fn net_ns(&self) -> &NetNamespace {
        &self.net_ns
    }

    fn supports_partial_send(&self) -> bool {
        !self.is_seqpacket()
    }

    fn bind(&self, socket_addr: SocketAddr) -> Result<()> {
        let addr = UnixSocketAddr::try_from(socket_addr)?;

        match self.state.write().as_mut() {
            State::Init(init) => init.bind(addr),
            State::Connected(connected) => connected.bind(addr),
            State::Listen(_) => {
                // Listening sockets are always already bound.
                addr.bind_unnamed()
            }
        }
    }

    fn connect(&self, socket_addr: SocketAddr) -> Result<()> {
        let remote_addr = UnixSocketAddr::try_from(socket_addr)?.connect()?;
        let backlog = get_backlog(&remote_addr)?;

        if self.is_nonblocking() {
            self.try_connect(&backlog)
        } else {
            let timeout = self.timeouts.send_timeout();
            backlog.block_connect(timeout, || self.try_connect(&backlog))
        }
    }

    fn listen(&self, backlog: usize) -> Result<()> {
        const SOMAXCONN: usize = 4096;

        // Linux allows a maximum of `backlog + 1` sockets in the backlog queue. Although this
        // seems to be mostly an implementation detail, we follow the exact Linux behavior to
        // ensure that our regression tests pass with the Linux kernel.
        let backlog = backlog.saturating_add(1).min(SOMAXCONN);

        let mut state = self.state.write();

        state.borrow_result(|owned_state| {
            let init = match owned_state {
                State::Init(init) => init,
                State::Listen(listener) => {
                    listener.listen(backlog);
                    return (State::Listen(listener), Ok(()));
                }
                State::Connected(connected) => {
                    return (
                        State::Connected(connected),
                        Err(Error::with_message(
                            Errno::EINVAL,
                            "the socket is connected",
                        )),
                    );
                }
            };

            let listener = match init.listen(
                backlog,
                self.pollee.clone(),
                self.is_seqpacket(),
                &self.scm_node,
            ) {
                Ok(listener) => listener,
                Err((err, init)) => {
                    return (State::Init(init), Err(err));
                }
            };
            self.options.read().apply_to_listener(&listener);

            (State::Listen(listener), Ok(()))
        })
    }

    fn accept(&self, is_nonblocking: bool) -> Result<(Arc<dyn FileLike>, SocketAddr)> {
        self.block_on(IoEvents::IN, self.timeouts.recv_timeout(), || {
            self.try_accept(is_nonblocking)
        })
    }

    fn shutdown(&self, cmd: SockShutdownCmd) -> Result<()> {
        match self.state.read().as_ref() {
            State::Init(init) => init.shutdown(cmd, &self.pollee),
            State::Listen(listen) => listen.shutdown(cmd, &self.pollee),
            State::Connected(connected) => connected.shutdown(cmd),
        }

        Ok(())
    }

    fn addr(&self) -> Result<SocketAddr> {
        let addr = match self.state.read().as_ref() {
            State::Init(init) => init.addr().cloned(),
            State::Listen(listen) => Some(listen.addr().clone()),
            State::Connected(connected) => connected.addr().cloned(),
        };

        Ok(addr.into())
    }

    fn peer_addr(&self) -> Result<SocketAddr> {
        let peer_addr = match self.state.read().as_ref() {
            State::Connected(connected) => connected.peer_addr(),
            State::Init(_) | State::Listen(_) => {
                return_errno_with_message!(Errno::ENOTCONN, "the socket is not connected")
            }
        };

        Ok(peer_addr.into())
    }

    fn get_option(&self, option: &mut dyn SocketOption) -> Result<()> {
        sock_option_mut!(match option {
            socket_errors @ SocketError => {
                // TODO: Support socket errors for UNIX sockets
                socket_errors.set(None);
                return Ok(());
            }
            socket_domain @ crate::net::socket::options::SockDomain => {
                socket_domain.set(1); // AF_UNIX
                return Ok(());
            }
            socket_protocol @ crate::net::socket::options::SockProtocol => {
                socket_protocol.set(0);
                return Ok(());
            }
            _ => (),
        });

        let state = self.state.read();

        // Deal with UNIX-socket-specific socket-level options
        match do_unix_getsockopt(option, state.as_ref()) {
            Err(err) if err.error() == Errno::ENOPROTOOPT => (),
            res => return res,
        }

        // Deal with socket-level options
        let options = self.options.read();
        match options
            .socket
            .get_option(option, &(state.as_ref(), self.socket_type, &self.timeouts))
        {
            Err(err) if err.error() == Errno::ENOPROTOOPT => (),
            res => return res,
        }

        // TODO: Deal with socket options from other levels
        debug!("only socket-level options are supported");

        return_errno_with_message!(Errno::ENOPROTOOPT, "the socket option to get is unknown")
    }

    fn set_option(&self, option: &dyn SocketOption) -> Result<()> {
        let state = self.state.read();
        let mut options = self.options.write();
        match options
            .socket
            .set_option(option, &(state.as_ref(), &self.timeouts))
        {
            Err(err) if err.error() == Errno::ENOPROTOOPT => {
                // TODO: Deal with socket options from other levels
                debug!("only socket-level options are supported");
                return_errno_with_message!(
                    Errno::ENOPROTOOPT,
                    "the socket option to get is unknown"
                )
            }
            res => res.map(|_need_iface_poll| ()),
        }
    }

    fn sendmsg(
        &self,
        reader: &mut dyn MultiRead,
        message_header: MessageHeader,
        flags: SendFlags,
    ) -> Result<usize> {
        // TODO: Deal with flags
        if !flags.is_all_supported() {
            warn!("unsupported flags: {:?}", flags);
        }

        let MessageHeader {
            control_messages,
            addr,
        } = message_header;

        // According to the Linux man pages, `EISCONN` _may_ be returned when the destination
        // address is specified for a connection-mode socket. In practice, `sendmsg` on UNIX stream
        // sockets will fail due to that. We follow the same behavior as the Linux implementation.
        if !self.is_seqpacket() && addr.is_some() {
            match self.state.read().as_ref() {
                State::Init(_) | State::Listen(_) => return_errno_with_message!(
                    Errno::EOPNOTSUPP,
                    "sending to a specific address is not allowed on UNIX stream sockets"
                ),
                State::Connected(_) => return_errno_with_message!(
                    Errno::EISCONN,
                    "sending to a specific address is not allowed on UNIX stream sockets"
                ),
            }
        }
        let mut auxiliary_data = AuxiliaryData::from_control(control_messages)?;

        if flags.contains(SendFlags::MSG_DONTWAIT) || self.is_nonblocking() {
            return self.try_send(reader, &mut auxiliary_data, flags);
        }
        if self.is_seqpacket() || reader.is_empty() {
            return self.block_on(IoEvents::OUT, self.timeouts.send_timeout(), || {
                self.try_send(reader, &mut auxiliary_data, flags)
            });
        }

        let send_timeout = self.timeouts.send_timeout();
        let mut total_sent = 0usize;
        let mut poller: Option<crate::process::signal::Poller> = None;
        while !reader.is_empty() {
            match self.try_send(reader, &mut auxiliary_data, flags) {
                Ok(sent) => {
                    total_sent += sent;
                    if sent == 0 {
                        break;
                    }
                }
                Err(err) if err.error() == Errno::EAGAIN => {
                    if send_timeout.is_some_and(|duration| duration.is_zero()) {
                        return if total_sent > 0 {
                            Ok(total_sent)
                        } else {
                            Err(err)
                        };
                    }
                    let poller = poller.get_or_insert_with(|| {
                        let mut p = crate::process::signal::Poller::new(send_timeout.as_ref());
                        let _ = self.poll(IoEvents::OUT, Some(p.as_handle_mut()));
                        p
                    });
                    if self.poll(IoEvents::OUT, None).is_empty()
                        && let Err(wait_err) = poller.wait()
                    {
                        if total_sent > 0 {
                            return Ok(total_sent);
                        }
                        return Err(match wait_err.error() {
                            Errno::ETIME => {
                                Error::with_message(Errno::EAGAIN, "the socket timeout expired")
                            }
                            _ => wait_err,
                        });
                    }
                }
                Err(err) => {
                    return if total_sent > 0 {
                        Ok(total_sent)
                    } else {
                        Err(err)
                    };
                }
            }
        }
        Ok(total_sent)
    }

    fn recvmsg(
        &self,
        writer: &mut dyn MultiWrite,
        flags: RecvFlags,
    ) -> Result<(RecvOutput, MessageHeader)> {
        // TODO: Deal with flags
        if !flags.is_all_supported() {
            warn!("unsupported flags: {:?}", flags);
        }

        let (output, control_messages) = if flags.contains(RecvFlags::MSG_DONTWAIT) {
            self.try_recv(writer, flags)?
        } else {
            self.block_on(IoEvents::IN, self.timeouts.recv_timeout(), || {
                self.try_recv(writer, flags)
            })?
        };

        let message_header = MessageHeader::new(None, control_messages);

        Ok((output, message_header))
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }
}

fn do_unix_getsockopt(option: &mut dyn SocketOption, state: &State) -> Result<()> {
    sock_option_mut!(match option {
        socket_peer_cred @ PeerCred => {
            let peer_cred = state.peer_cred().unwrap_or_else(CUserCred::new_invalid);
            socket_peer_cred.set(peer_cred);
        }
        socket_peer_groups @ PeerGroups => {
            let groups = state.peer_groups()?;
            socket_peer_groups.set(groups);
        }
        _ => return_errno_with_message!(
            Errno::ENOPROTOOPT,
            "the socket option to get is not UNIX-socket-specific"
        ),
    });

    Ok(())
}

impl GetSocketLevelOption for (&State, SockType, &SocketTimeouts) {
    fn socket_type(&self) -> SockType {
        self.1
    }

    fn is_listening(&self) -> bool {
        matches!(self.0, State::Listen(_))
    }

    fn socket_timeouts(&self) -> Option<&SocketTimeouts> {
        Some(self.2)
    }
}

impl SetSocketLevelOption for (&State, &SocketTimeouts) {
    fn set_pass_cred(&self, pass_cred: bool) {
        match self.0 {
            State::Init(_) => {
                // TODO: According to the Linux man pages, "When this option is set and the socket
                // is not yet connected, a unique name in the abstract namespace will be generated
                // automatically." See <https://man7.org/linux/man-pages/man7/unix.7.html> for
                // details.
            }
            State::Listen(listener) => listener.set_pass_cred(pass_cred),
            State::Connected(connected) => connected.set_pass_cred(pass_cred),
        }
    }

    fn socket_timeouts(&self) -> Option<&SocketTimeouts> {
        Some(self.1)
    }
}

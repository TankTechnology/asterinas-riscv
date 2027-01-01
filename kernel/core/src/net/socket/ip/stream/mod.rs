// SPDX-License-Identifier: MPL-2.0

use aster_bigtcp::{
    socket::{NeedIfacePoll, RawTcpOption, RawTcpSetOption},
    time::Duration,
    wire::IpEndpoint,
};
use connected::{ConnectedStream, close_and_linger};
use connecting::{ConnResult, ConnectingStream};
use init::InitStream;
use listen::ListenStream;
use observer::StreamObserver;
use options::{
    Congestion, Cork, DeferAccept, FastOpen, FastOpenConnect, Inq, KeepCnt, KeepIdle, KeepIntvl,
    MaxSegment, NoDelay, QuickAck, SynCnt, UserTimeout, WindowClamp,
};
use ostd::sync::{PreemptDisabled, RwLockReadGuard, RwLockWriteGuard};
use takeable::Takeable;
use util::{Retrans, TcpOptionSet};

use super::{
    addr::IpAddressFamily,
    ioctl::ipv4_ioctl,
    options::{IpOptionSet, Ipv6OptionSet, SetIpLevelOption},
};
use crate::{
    events::IoEvents,
    fs::file::{FileCommon, FileLike},
    net::{
        iface::Iface,
        socket::{
            Socket, new_socket_common,
            options::{
                Error as SocketError, SocketOption,
                macros::{sock_option_mut, sock_option_ref},
            },
            private::SocketPrivate,
            util::{
                MessageHeader, RecvFlags, RecvOutput, SendFlags, SockShutdownCmd, SocketAddr,
                options::{
                    GetSocketLevelOption, SetSocketLevelOption, SocketOptionSet, SocketTimeouts,
                },
            },
        },
    },
    prelude::*,
    process::signal::{PollHandle, Pollable, Pollee},
    util::{MultiRead, MultiWrite, ioctl::RawIoctl, net::SockType},
};

mod connected;
mod connecting;
mod copy;
mod init;
mod listen;
mod loopback;
pub(super) mod observer;
pub(crate) mod options;
mod util;

pub(crate) struct StreamSocket {
    net_ns: Arc<crate::net::net_ns::NetNamespace>,
    // Lock order: `state` first, `options` second
    // TCP copies must release this lock as well as the transport locks before resolving faults.
    state: RwLock<Takeable<State>>,
    family: IpAddressFamily,
    options: RwLock<OptionSet>,
    timeouts: SocketTimeouts,

    pollee: Pollee,
    common: FileCommon,
}

enum State {
    // Start state
    Init(InitStream),
    // Intermediate state
    Connecting(ConnectingStream),
    // Final State 1
    Connected(ConnectedStream),
    // Final State 2
    Listen(ListenStream),
}

#[derive(Clone, Debug)]
struct OptionSet {
    socket: SocketOptionSet,
    ip: IpOptionSet,
    ipv6: Ipv6OptionSet,
    tcp: TcpOptionSet,
}

impl OptionSet {
    fn new() -> Self {
        let socket = SocketOptionSet::new_tcp();
        let ip = IpOptionSet::new_tcp();
        let ipv6 = Ipv6OptionSet::new();
        let tcp = TcpOptionSet::new();
        OptionSet {
            socket,
            ip,
            ipv6,
            tcp,
        }
    }

    fn raw(&self) -> RawTcpOption {
        let keep_alive_interval = Duration::from_secs(self.tcp.keep_intvl() as u64);

        RawTcpOption {
            keep_alive: self.socket.keep_alive().then_some(keep_alive_interval),
            is_nagle_enabled: !self.tcp.no_delay(),
        }
    }
}

impl StreamSocket {
    pub(crate) fn new(is_nonblocking: bool, family: IpAddressFamily) -> Arc<Self> {
        let init_stream = InitStream::new();
        Arc::new(Self {
            net_ns: crate::net::net_ns::current_net_ns(),
            state: RwLock::new(Takeable::new(State::Init(init_stream))),
            family,
            options: RwLock::new(OptionSet::new()),
            timeouts: SocketTimeouts::new(),
            pollee: Pollee::new(),
            common: new_socket_common(is_nonblocking),
        })
    }

    fn new_accepted(
        net_ns: Arc<crate::net::net_ns::NetNamespace>,
        connected_stream: ConnectedStream,
        family: IpAddressFamily,
        listener_options: &OptionSet,
        listener_timeouts: &SocketTimeouts,
        is_nonblocking: bool,
    ) -> Arc<Self> {
        let options = connected_stream
            .raw_with(|raw_tcp_socket| {
                let mut options = OptionSet::new();

                // Inherit socket options from `raw_tcp_socket` first, then fall
                // back to `listener_options` for options the raw socket cannot
                // expose.
                //
                // The raw socket is created when a connection arrives, before
                // `accept()` returns it. If the listener's options are changed
                // after that but before `accept()` returns, using only
                // `listener_options` would give the accepted socket "new" options
                // while its raw socket still has the "old" ones.

                if let Some(interval) = raw_tcp_socket.keep_alive() {
                    options.socket.set_keep_alive(true);
                    options.tcp.set_keep_intvl(interval.secs() as u32);
                } else {
                    options
                        .tcp
                        .set_keep_intvl(listener_options.tcp.keep_intvl());
                }

                if !raw_tcp_socket.nagle_enabled() {
                    options.tcp.set_no_delay(true);
                }

                // TODO: Update other options for a newly-accepted socket

                options
            })
            .unwrap_or_else(|| listener_options.clone());

        let pollee = Pollee::new();
        connected_stream.init_observer(StreamObserver::new(pollee.clone()));
        connected_stream.attach_pollee(pollee.clone());

        Arc::new(Self {
            net_ns,
            state: RwLock::new(Takeable::new(State::Connected(connected_stream))),
            family,
            options: RwLock::new(options),
            timeouts: listener_timeouts.clone(),
            pollee,
            common: new_socket_common(is_nonblocking),
        })
    }

    /// Ensures that the socket state is up to date and obtains a read lock on it.
    ///
    /// For a description of what "up-to-date" means, see [`Self::write_updated_state`].
    fn read_updated_state(&self) -> RwLockReadGuard<'_, Takeable<State>, PreemptDisabled> {
        loop {
            let state = self.state.read();
            match state.as_ref() {
                State::Connecting(connecting_stream) if connecting_stream.has_result() => (),
                _ => return state,
            };
            drop(state);

            self.write_updated_state();
        }
    }

    /// Ensures that the socket state is up to date and obtains a write lock on it.
    ///
    /// A connecting socket can become obsolete because some network events can set the socket to
    /// connected state (if the connection succeeds) or initial state (if the connection is
    /// refused) in [`Self::check_io_events`], but the state transition is delayed until the user
    /// operates on the socket to avoid too many locks in the interrupt handler.
    ///
    /// This method performs the delayed state transition to ensure that the state is up to date
    /// and returns the guard of the write-locked state.
    fn write_updated_state(&self) -> RwLockWriteGuard<'_, Takeable<State>, PreemptDisabled> {
        let mut state = self.state.write();

        match state.as_ref() {
            State::Connecting(connection_stream) if connection_stream.has_result() => (),
            _ => return state,
        }

        state.borrow(|owned_state| {
            let State::Connecting(connecting_stream) = owned_state else {
                unreachable!("`State::Connecting` is checked before calling `borrow_result`");
            };

            match connecting_stream.into_result() {
                ConnResult::Connecting(connecting_stream) => State::Connecting(connecting_stream),
                ConnResult::Connected(connected_stream) => {
                    connected_stream.attach_pollee(self.pollee.clone());
                    State::Connected(connected_stream)
                }
                ConnResult::Refused(init_stream) => State::Init(init_stream),
            }
        });

        state
    }

    // Returns `None` to block the task and wait for the connection to be established, and returns
    // `Some(_)` if blocking is not necessary or not allowed.
    fn start_connect(&self, remote_endpoint: &IpEndpoint) -> Option<Result<()>> {
        let is_nonblocking = self.is_nonblocking();

        let mut state = self.write_updated_state();

        let options = self.options.read();
        let raw_option = options.raw();

        let (result_or_block, iface_to_poll) = state.borrow_result(|mut owned_state| {
            let mut init_stream = match owned_state {
                State::Init(init_stream) => init_stream,
                State::Connecting(_) if is_nonblocking => {
                    return (
                        owned_state,
                        (
                            Some(Err(errno!(EALREADY, "the socket is connecting",))),
                            None,
                        ),
                    );
                }
                State::Connecting(_) => return (owned_state, (None, None)),
                State::Connected(ref mut connected_stream) => {
                    let err = connected_stream.finish_last_connect();
                    return (owned_state, (Some(err), None));
                }
                State::Listen(_) => {
                    return (
                        owned_state,
                        (Some(Err(errno!(EISCONN, "the socket is listening",))), None),
                    );
                }
            };

            if let Err(err) = init_stream.finish_last_connect() {
                return (State::Init(init_stream), (Some(Err(err)), None));
            }

            let endpoint = match self
                .family
                .transport_endpoint(*remote_endpoint, options.ipv6.v6only())
            {
                Ok(endpoint) => endpoint,
                Err(err) => return (State::Init(init_stream), (Some(Err(err)), None)),
            };

            // Direct zero-packetization loopback connect/accept fast path:
            // pairs directly with a local ListenStream in O(1), bypassing
            // 512 KiB smoltcp buffers, 3-way SYN/ACK, and TIME_WAIT.
            let mapped_endpoint = super::common::map_unspecified_to_localhost(endpoint);
            if let Some((client_lb, local_ep, remote_ep)) = loopback::try_direct_connect(
                &self.net_ns,
                mapped_endpoint,
                init_stream.local_endpoint(),
            ) {
                let connected = ConnectedStream::new_direct(client_lb, local_ep, remote_ep, false);
                connected.attach_pollee(self.pollee.clone());
                return (State::Connected(connected), (Some(Ok(())), None));
            }

            let (target_state, iface_to_poll) = match init_stream.connect(
                &self.net_ns,
                &endpoint,
                &raw_option,
                options.socket.reuse_addr(),
                StreamObserver::new(self.pollee.clone()),
            ) {
                Ok(connecting_stream) => {
                    let iface_to_poll = connecting_stream.iface().clone();
                    (State::Connecting(connecting_stream), Some(iface_to_poll))
                }
                Err((err, init_stream)) if err.error() == Errno::ECONNREFUSED => {
                    // `ECONNREFUSED` should be reported asynchronously, i.e., we need to return
                    // `EINPROGRESS` first for non-blocking sockets.
                    (State::Init(init_stream), None)
                }
                Err((err, init_stream)) => {
                    return (State::Init(init_stream), (Some(Err(err)), None));
                }
            };

            let result_or_block = if is_nonblocking {
                Some(Err(errno!(EINPROGRESS, "the socket is connecting",)))
            } else {
                None
            };

            (target_state, (result_or_block, iface_to_poll))
        });

        drop(state);
        drop(options);
        self.pollee.invalidate();
        if let Some(iface) = iface_to_poll {
            iface.poll();
        }

        result_or_block
    }

    fn check_connect(&self) -> Result<()> {
        let mut state = self.write_updated_state();

        match state.as_mut() {
            State::Init(init_stream) => init_stream.finish_last_connect(),
            State::Connecting(_) => Err(errno!(EAGAIN, "the connection is pending")),
            State::Connected(connected_stream) => connected_stream.finish_last_connect(),
            State::Listen(_) => Err(errno!(EISCONN, "the socket is listening")),
        }
    }

    fn try_accept(&self, is_nonblocking: bool) -> Result<(Arc<dyn FileLike>, SocketAddr)> {
        let state = self.read_updated_state();

        let State::Listen(listen_stream) = state.as_ref() else {
            return Err(errno!(EINVAL, "the socket is not listening"));
        };

        let accepted = listen_stream
            .try_accept()
            .map(|(connected_stream, is_direct)| {
                let remote_endpoint = connected_stream.remote_endpoint();
                let listener_options = self.options.read();
                let accepted_socket = Self::new_accepted(
                    self.net_ns.clone(),
                    connected_stream,
                    self.family,
                    &listener_options,
                    &self.timeouts,
                    is_nonblocking,
                );
                (
                    (
                        accepted_socket as Arc<dyn FileLike>,
                        self.family.socket_addr(remote_endpoint),
                    ),
                    is_direct,
                )
            });
        let should_poll_iface = !matches!(accepted, Ok((_, true)));
        let iface_to_poll = should_poll_iface.then(|| listen_stream.iface().clone());

        drop(state);
        self.pollee.invalidate();
        if let Some(iface) = iface_to_poll {
            iface.poll();
        }

        accepted.map(|(pair, _)| pair)
    }

    /// Zero-bounce `sendfile` fast path for loopback TCP sockets.
    ///
    /// Returns `None` if this socket is not on the loopback fast path so the
    /// caller can fall back to the generic buffered `sendfile` loop.
    pub(crate) fn try_sendfile_from(
        &self,
        in_file: &dyn FileLike,
        offset: Option<usize>,
        count: usize,
    ) -> Option<Result<usize>> {
        let tx_handle = {
            let state = self.read_updated_state();
            let State::Connected(connected_stream) = state.as_ref() else {
                return None;
            };
            connected_stream.loopback_tx_handle()?
        };
        let res = tx_handle.try_sendfile_from(in_file, offset, count);
        self.pollee.invalidate();
        Some(res)
    }

    fn try_recv(
        &self,
        writer: &mut dyn MultiWrite,
        flags: RecvFlags,
    ) -> Result<(usize, SocketAddr)> {
        copy::retry(|cursor| self.try_recv_once(writer, flags, cursor))
    }

    fn try_recv_once(
        &self,
        writer: &mut dyn MultiWrite,
        flags: RecvFlags,
        cursor: &mut copy::CopyCursor,
    ) -> Result<(usize, SocketAddr)> {
        let state = self.read_updated_state();

        let connected_stream = match state.as_ref() {
            State::Connected(connected_stream) => connected_stream,
            State::Init(init_stream) => {
                let result = init_stream.try_recv();
                self.pollee.invalidate();
                return result;
            }
            State::Listen(_) => return Err(errno!(ENOTCONN, "the socket is not connected")),
            State::Connecting(_) => return Err(errno!(EAGAIN, "the socket is connecting")),
        };

        let result = connected_stream.try_recv(writer, flags, cursor);
        self.pollee.invalidate();

        let (recv_bytes, need_poll) = result?;
        let iface_to_poll = need_poll
            .then(|| connected_stream.iface().cloned())
            .flatten();
        let remote_endpoint = connected_stream.remote_endpoint();

        drop(state);
        if let Some(iface) = iface_to_poll {
            iface.poll();
        }

        Ok((recv_bytes, self.family.socket_addr(remote_endpoint)))
    }

    fn try_send(&self, reader: &mut dyn MultiRead, flags: SendFlags) -> Result<usize> {
        copy::retry(|cursor| self.try_send_once(reader, flags, cursor))
    }

    fn try_send_once(
        &self,
        reader: &mut dyn MultiRead,
        flags: SendFlags,
        cursor: &mut copy::CopyCursor,
    ) -> Result<usize> {
        let state = self.read_updated_state();

        let connected_stream = match state.as_ref() {
            State::Connected(connected_stream) => connected_stream,
            State::Init(init_stream) => {
                let result = init_stream.try_send();
                self.pollee.invalidate();
                return result;
            }
            State::Listen(_) => {
                return Err(errno!(EPIPE, "the socket is not connected"));
            }
            State::Connecting(_) => {
                // FIXME: Linux indeed allows data to be buffered at this point. Can we do
                // something similar?
                return Err(errno!(EAGAIN, "the socket is connecting"));
            }
        };

        let result = connected_stream.try_send(reader, flags, cursor);
        self.pollee.invalidate();

        let (sent_bytes, need_poll) = result?;
        let iface_to_poll = need_poll
            .then(|| connected_stream.iface().cloned())
            .flatten();

        drop(state);
        if let Some(iface) = iface_to_poll {
            iface.poll();
        }

        Ok(sent_bytes)
    }

    fn check_io_events(&self) -> IoEvents {
        let state = self.read_updated_state();

        match state.as_ref() {
            State::Init(init_stream) => init_stream.check_io_events(),
            State::Connecting(connecting_stream) => connecting_stream.check_io_events(),
            State::Listen(listen_stream) => listen_stream.check_io_events(),
            State::Connected(connected_stream) => connected_stream.check_io_events(),
        }
    }

    fn test_and_clear_error(&self) -> Option<Error> {
        let state = self.read_updated_state();

        let error = match state.as_ref() {
            State::Init(init_stream) => init_stream.test_and_clear_error(),
            State::Connected(connected_stream) => connected_stream.test_and_clear_error(),
            State::Connecting(_) | State::Listen(_) => None,
        };
        self.pollee.invalidate();
        error
    }
}

impl Pollable for StreamSocket {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.pollee
            .poll_with(mask, poller, || self.check_io_events())
    }
}

impl SocketPrivate for StreamSocket {
    fn is_nonblocking(&self) -> bool {
        self.common.is_nonblocking()
    }

    fn protocol_ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        // Handle common IPv4/IPv6 ioctl commands.
        match self.family {
            IpAddressFamily::IPv4 => ipv4_ioctl(&self.net_ns, raw_ioctl),
            IpAddressFamily::IPv6 => {
                // TODO: Add support for IPv6 ioctl commands.
                Err(errno!(ENOTTY, "the socket ioctl command is unknown"))
            }
        }

        // Handle ioctl commands that require TCP-specific handling.
    }
}

impl Socket for StreamSocket {
    fn net_ns(&self) -> &crate::net::net_ns::NetNamespace {
        &self.net_ns
    }
    fn bind(&self, socket_addr: SocketAddr) -> Result<()> {
        let endpoint = socket_addr.try_into()?;

        let mut state = self.write_updated_state();
        let State::Init(init_stream) = state.as_mut() else {
            return Err(errno!(EINVAL, "the socket is already bound to an address"));
        };

        let options = self.options.read();
        let v6only = options.ipv6.v6only();
        let endpoint = self.family.transport_endpoint(endpoint, v6only)?;
        init_stream.bind(
            &self.net_ns,
            &endpoint,
            options.socket.reuse_addr(),
            !v6only,
        )
    }

    fn connect(&self, socket_addr: SocketAddr) -> Result<()> {
        let remote_endpoint = socket_addr.try_into()?;

        if let Some(result) = self.start_connect(&remote_endpoint) {
            return result;
        }

        let send_timeout = self.timeouts.send_timeout();
        self.wait_events(IoEvents::OUT, send_timeout.as_ref(), || {
            self.check_connect()
        })
        .map_err(|err| match err.error() {
            Errno::ERESTARTSYS if send_timeout.is_some() => {
                errno!(EINTR, "the socket operation is interrupted by a signal")
            }
            Errno::ETIME => errno!(EINPROGRESS, "the socket timeout expired"),
            _ => err,
        })
    }

    fn listen(&self, backlog: usize) -> Result<()> {
        let mut state = self.write_updated_state();

        let options = self.options.read();
        let raw_option = options.raw();

        state.borrow_result(|owned_state| {
            let init_stream = match owned_state {
                State::Init(init_stream) => init_stream,
                State::Listen(listen_stream) => {
                    return (State::Listen(listen_stream), Ok(()));
                }
                State::Connecting(_) | State::Connected(_) => {
                    return (
                        owned_state,
                        Err(errno!(EINVAL, "the socket is already connected",)),
                    );
                }
            };

            let can_reuse = options.socket.reuse_addr();
            let listen_stream = match init_stream.listen(
                &self.net_ns,
                can_reuse,
                backlog,
                &raw_option,
                StreamObserver::new(self.pollee.clone()),
                self.pollee.clone(),
            ) {
                Ok(listen_stream) => listen_stream,
                Err((err, init_stream)) => {
                    return (State::Init(init_stream), Err(err));
                }
            };

            self.pollee.invalidate();
            (State::Listen(listen_stream), Ok(()))
        })
    }

    fn accept(&self, is_nonblocking: bool) -> Result<(Arc<dyn FileLike>, SocketAddr)> {
        self.block_on(IoEvents::IN, self.timeouts.recv_timeout(), || {
            self.try_accept(is_nonblocking)
        })
    }

    fn shutdown(&self, cmd: SockShutdownCmd) -> Result<()> {
        let state = self.read_updated_state();

        let (result, iface_to_poll) = match state.as_ref() {
            State::Connected(connected_stream) => (
                connected_stream.shutdown(cmd, &self.pollee),
                connected_stream.iface().cloned(),
            ),
            // TODO: shutdown listening stream
            _ => return Err(errno!(EINVAL, "cannot shutdown")),
        };

        drop(state);
        // No need to call `Pollee::invalidate` because `ConnectedStream::shutdown` will call
        // `Pollee::notify`.
        if let Some(iface) = iface_to_poll {
            iface.poll();
        }

        result
    }

    fn addr(&self) -> Result<SocketAddr> {
        let state = self.read_updated_state();
        let local_endpoint = match state.as_ref() {
            State::Init(init_stream) => init_stream
                .local_endpoint()
                .unwrap_or_else(|| self.family.unspecified_endpoint()),
            State::Connecting(connecting_stream) => connecting_stream.local_endpoint(),
            State::Listen(listen_stream) => listen_stream.local_endpoint(),
            State::Connected(connected_stream) => connected_stream.local_endpoint(),
        };
        Ok(self.family.socket_addr(local_endpoint))
    }

    fn peer_addr(&self) -> Result<SocketAddr> {
        let state = self.read_updated_state();
        let remote_endpoint = match state.as_ref() {
            State::Init(_) | State::Listen(_) => {
                return Err(errno!(ENOTCONN, "the socket is not connected"));
            }
            State::Connecting(connecting_stream) => connecting_stream.remote_endpoint(),
            State::Connected(connected_stream) => {
                // `getpeername()` fails on a closed connection.
                // Reference: <https://elixir.bootlin.com/linux/v7.1/source/net/ipv4/af_inet.c#L820>.
                //
                // Linux checks for TCP_CLOSE. We also reject smoltcp's TIME_WAIT state because
                // Linux moves TIME_WAIT handling to a separate socket and sets the original
                // socket to TCP_CLOSE. smoltcp keeps TIME_WAIT on the original socket.
                // Reference: <https://elixir.bootlin.com/linux/v7.1/source/net/ipv4/tcp_minisocks.c#L393>.
                if !connected_stream
                    .raw_with(|socket| socket.is_open())
                    .unwrap_or(true)
                {
                    return Err(errno!(ENOTCONN, "the socket is not connected"));
                }
                connected_stream.remote_endpoint()
            }
        };
        Ok(self.family.socket_addr(remote_endpoint))
    }

    fn parse_send_addr(
        &self,
        _addr: &crate::util::net::RawSocketAddr,
    ) -> Result<Option<SocketAddr>> {
        // TCP ignores the destination after the generic userspace copy.
        Ok(None)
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
            control_messages, ..
        } = message_header;

        // According to the Linux man pages, `EISCONN` _may_ be returned when the destination
        // address is specified for a connection-mode socket. In practice, the destination address
        // is simply ignored. We follow the same behavior as the Linux implementation to ignore it.

        if !control_messages.is_empty() {
            // TODO: Support sending control message
            warn!("sending control message is not supported");
        }

        if flags.contains(SendFlags::MSG_DONTWAIT) {
            self.try_send(reader, flags)
        } else {
            self.block_on(IoEvents::OUT, self.timeouts.send_timeout(), || {
                self.try_send(reader, flags)
            })
        }

        // TODO: Trigger `SIGPIPE` if the error code is `EPIPE` and `MSG_NOSIGNAL` is not specified
    }

    fn recvmsg(
        &self,
        writer: &mut dyn MultiWrite,
        flags: RecvFlags,
    ) -> Result<(RecvOutput, MessageHeader)> {
        // Never consume ordinary data when a separate queue is requested.
        if flags.contains(RecvFlags::MSG_ERRQUEUE) {
            return Err(errno!(EAGAIN, "the socket error queue is empty"));
        }
        if flags.contains(RecvFlags::MSG_OOB) {
            return Err(errno!(EINVAL, "no urgent data is available"));
        }
        // TODO: Deal with flags
        if !flags.is_all_supported() {
            warn!("unsupported flags: {:?}", flags);
        }

        let (received_bytes, _) = if flags.contains(RecvFlags::MSG_DONTWAIT) {
            self.try_recv(writer, flags)?
        } else {
            self.block_on(IoEvents::IN, self.timeouts.recv_timeout(), || {
                self.try_recv(writer, flags)
            })?
        };

        // TODO: Receive control message

        // According to <https://elixir.bootlin.com/linux/v6.0.9/source/net/ipv4/tcp.c#L2645>,
        // peer address is ignored for connected socket.
        let message_header = MessageHeader::new(None, Vec::new());

        Ok((RecvOutput::new_for_stream(received_bytes), message_header))
    }

    fn get_option(&self, option: &mut dyn SocketOption) -> Result<()> {
        sock_option_mut!(match option {
            socket_errors @ SocketError => {
                socket_errors.set(self.test_and_clear_error());
                return Ok(());
            }
            socket_domain @ crate::net::socket::options::SockDomain => {
                let domain = match self.family {
                    IpAddressFamily::IPv4 => 2,  // AF_INET
                    IpAddressFamily::IPv6 => 10, // AF_INET6
                };
                socket_domain.set(domain);
                return Ok(());
            }
            socket_protocol @ crate::net::socket::options::SockProtocol => {
                socket_protocol.set(6); // IPPROTO_TCP
                return Ok(());
            }
            _ => (),
        });

        let state = self.read_updated_state();
        let options = self.options.read();

        // Deal with socket-level options
        match options
            .socket
            .get_option(option, &(state.as_ref(), &self.timeouts))
        {
            Err(err) if err.error() == Errno::ENOPROTOOPT => (),
            res => return res,
        }

        // Deal with IP-level options
        match options.ip.get_option(option) {
            Err(err) if err.error() == Errno::ENOPROTOOPT => (),
            res => return res,
        }

        if self.family == IpAddressFamily::IPv6 {
            match options.ipv6.get_option(option) {
                Err(err) if err.error() == Errno::ENOPROTOOPT => (),
                res => return res,
            }
        }

        // Deal with TCP-level options
        // FIXME: Here we only return the previously set values, without actually
        // asking the underlying sockets for the real, effective values.
        sock_option_mut!(match option {
            tcp_no_delay @ NoDelay => {
                let no_delay = options.tcp.no_delay();
                tcp_no_delay.set(no_delay);
            }
            tcp_cork @ Cork => {
                tcp_cork.set(options.tcp.cork());
            }
            tcp_maxseg @ MaxSegment => {
                const DEFAULT_MAX_SEGMEMT: u32 = 536;
                // For an unconnected socket,
                // older Linux versions (e.g., v6.0) return
                // the default MSS value defined above.
                // However, newer Linux versions (e.g., v6.11)
                // return the user-set MSS value if it is set.
                // Here, we adopt the behavior of the latest Linux versions.
                let maxseg = options.tcp.maxseg();
                if maxseg == 0 {
                    tcp_maxseg.set(DEFAULT_MAX_SEGMEMT);
                } else {
                    tcp_maxseg.set(maxseg);
                }
            }
            tcp_keep_idle @ KeepIdle => {
                let keep_idle = options.tcp.keep_idle();
                tcp_keep_idle.set(keep_idle);
            }
            tcp_keep_intvl @ KeepIntvl => {
                let keep_intvl = options.tcp.keep_intvl();
                tcp_keep_intvl.set(keep_intvl);
            }
            tcp_keep_cnt @ KeepCnt => {
                let keep_cnt = options.tcp.keep_cnt();
                tcp_keep_cnt.set(keep_cnt);
            }
            tcp_syn_cnt @ SynCnt => {
                let syn_cnt = options.tcp.syn_cnt();
                tcp_syn_cnt.set(syn_cnt);
            }
            tcp_defer_accept @ DeferAccept => {
                let defer_accept = options.tcp.defer_accept();
                let seconds = defer_accept.to_secs();
                tcp_defer_accept.set(seconds);
            }
            tcp_window_clamp @ WindowClamp => {
                let window_clamp = options.tcp.window_clamp();
                tcp_window_clamp.set(window_clamp);
            }
            tcp_quickack @ QuickAck => {
                tcp_quickack.set(options.tcp.quickack());
            }
            tcp_congestion @ Congestion => {
                let congestion = options.tcp.congestion();
                tcp_congestion.set(congestion);
            }
            tcp_user_timeout @ UserTimeout => {
                let user_timeout = options.tcp.user_timeout();
                tcp_user_timeout.set(user_timeout);
            }
            tcp_fastopen @ FastOpen => {
                tcp_fastopen.set(options.tcp.fastopen());
            }
            tcp_fastopen_connect @ FastOpenConnect => {
                tcp_fastopen_connect.set(options.tcp.fastopen_connect());
            }
            tcp_inq @ Inq => {
                let inq = options.tcp.receive_inq();
                tcp_inq.set(inq);
            }
            _ => return Err(errno!(ENOPROTOOPT, "the socket option to get is unknown")),
        });

        Ok(())
    }

    fn set_option(&self, option: &dyn SocketOption) -> Result<()> {
        let mut state = self.write_updated_state();
        let mut options = self.options.write();

        // Deal with socket-level options
        let socket_option_result = {
            let OptionSet { socket, tcp, .. } = &mut *options;
            socket.set_option(option, &(state.as_ref(), &*tcp, &self.timeouts))
        };

        let need_iface_poll = match socket_option_result {
            Err(err) if err.error() == Errno::ENOPROTOOPT => {
                // Deal with IP-level options
                match options.ip.set_option(option, state.as_ref()) {
                    Err(err) if err.error() == Errno::ENOPROTOOPT => {
                        let is_bound =
                            !matches!(state.as_ref(), State::Init(s) if s.bound_port().is_none());
                        if self.family == IpAddressFamily::IPv6 {
                            match options.ipv6.set_option(option, is_bound) {
                                Ok(()) => NeedIfacePoll::FALSE,
                                Err(err) if err.error() == Errno::ENOPROTOOPT => {
                                    do_tcp_setsockopt(option, &mut options, state.as_mut())?
                                }
                                Err(err) => return Err(err),
                            }
                        } else {
                            // Deal with TCP-level options
                            do_tcp_setsockopt(option, &mut options, state.as_mut())?
                        }
                    }
                    Err(err) => return Err(err),
                    Ok(need_iface_poll) => need_iface_poll,
                }
            }
            Err(err) => return Err(err),
            Ok(need_iface_poll) => need_iface_poll,
        };

        let iface_to_poll = need_iface_poll.then(|| state.iface().cloned()).flatten();

        drop(state);
        drop(options);

        if let Some(iface) = iface_to_poll {
            iface.poll();
        }

        Ok(())
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }
}

fn do_tcp_setsockopt(
    option: &dyn SocketOption,
    options: &mut OptionSet,
    state: &mut State,
) -> Result<NeedIfacePoll> {
    sock_option_ref!(match option {
        tcp_no_delay @ NoDelay => {
            let no_delay = tcp_no_delay.get().unwrap();
            options.tcp.set_no_delay(*no_delay);
            let nagle = !*no_delay || options.tcp.cork();
            state.set_raw_option(|raw_socket: &dyn RawTcpSetOption| {
                raw_socket.set_nagle_enabled(nagle)
            });
        }
        tcp_cork @ Cork => {
            let cork = *tcp_cork.get().unwrap();
            options.tcp.set_cork(cork);
            let nagle = cork || !options.tcp.no_delay();
            state.set_raw_option(|raw_socket: &dyn RawTcpSetOption| {
                raw_socket.set_nagle_enabled(nagle)
            });
        }
        tcp_maxseg @ MaxSegment => {
            const MIN_MAXSEG: u32 = 536;
            const MAX_MAXSEG: u32 = 65535;

            let maxseg = tcp_maxseg.get().unwrap();
            if *maxseg < MIN_MAXSEG || *maxseg > MAX_MAXSEG {
                return Err(errno!(EINVAL, "the maximum segment size is out of bounds"));
            }
            options.tcp.set_maxseg(*maxseg);
        }
        tcp_keep_idle @ KeepIdle => {
            const MIN_KEEP_IDLE: u32 = 1;
            const MAX_KEEP_IDLE: u32 = 32767;

            let keepidle = tcp_keep_idle.get().unwrap();
            if *keepidle < MIN_KEEP_IDLE || *keepidle > MAX_KEEP_IDLE {
                return Err(errno!(EINVAL, "the keep idle time is out of bounds"));
            }
            options.tcp.set_keep_idle(*keepidle);

            // TODO: Track when the socket becomes idle to actually support keep idle.
        }
        tcp_keep_intvl @ KeepIntvl => {
            // Reference: <https://elixir.bootlin.com/linux/v6.13/source/include/net/tcp.h#L168>
            const MIN_KEEP_INTVL: u32 = 1;
            const MAX_KEEP_INTVL: u32 = 32767;

            let keepintvl = tcp_keep_intvl.get().unwrap();
            if *keepintvl < MIN_KEEP_INTVL || *keepintvl > MAX_KEEP_INTVL {
                return Err(errno!(EINVAL, "the keepalive interval is out of bounds"));
            }
            options.tcp.set_keep_intvl(*keepintvl);

            return Ok(state.set_keep_alive(options.socket.keep_alive(), *keepintvl));
        }
        tcp_keep_cnt @ KeepCnt => {
            // Reference: <https://elixir.bootlin.com/linux/v6.13/source/include/net/tcp.h#L169>
            const MIN_KEEP_CNT: u8 = 1;
            const MAX_KEEP_CNT: u8 = 127;

            let keepcnt = tcp_keep_cnt.get().unwrap();
            if *keepcnt < MIN_KEEP_CNT || *keepcnt > MAX_KEEP_CNT {
                return Err(errno!(EINVAL, "the keepalive count is out of bounds"));
            }
            options.tcp.set_keep_cnt(*keepcnt);

            // TODO: Track the keepalive count in the underlying TCP socket.
        }
        tcp_syn_cnt @ SynCnt => {
            const MAX_TCP_SYN_CNT: u8 = 127;

            let syncnt = tcp_syn_cnt.get().unwrap();
            if *syncnt < 1 || *syncnt > MAX_TCP_SYN_CNT {
                return Err(errno!(EINVAL, "the SYN count is out of bounds"));
            }
            options.tcp.set_syn_cnt(*syncnt);
        }
        tcp_defer_accept @ DeferAccept => {
            let mut seconds = *(tcp_defer_accept.get().unwrap());
            if (seconds as i32) < 0 {
                seconds = 0;
            }
            let retrans = Retrans::from_secs(seconds);
            options.tcp.set_defer_accept(retrans);
        }
        tcp_window_clamp @ WindowClamp => {
            let window_clamp = tcp_window_clamp.get().unwrap();
            let half_recv_buf = options.socket.recv_buf() / 2;
            if *window_clamp <= half_recv_buf {
                options.tcp.set_window_clamp(half_recv_buf);
            } else {
                options.tcp.set_window_clamp(*window_clamp);
            }
        }
        tcp_quickack @ QuickAck => {
            options.tcp.set_quickack(*tcp_quickack.get().unwrap());
        }
        tcp_congestion @ Congestion => {
            let congestion = tcp_congestion.get().unwrap();
            options.tcp.set_congestion(*congestion);
        }
        tcp_user_timeout @ UserTimeout => {
            let user_timeout = tcp_user_timeout.get().unwrap();
            if (*user_timeout as i32) < 0 {
                return Err(errno!(EINVAL, "the user timeout cannot be negative"));
            }
            options.tcp.set_user_timeout(*user_timeout);
        }
        tcp_fastopen @ FastOpen => {
            let qlen = *tcp_fastopen.get().unwrap();
            if qlen < 0 {
                return Err(errno!(
                    EINVAL,
                    "TCP_FASTOPEN queue length cannot be negative"
                ));
            }
            options.tcp.set_fastopen(qlen);
        }
        tcp_fastopen_connect @ FastOpenConnect => {
            options
                .tcp
                .set_fastopen_connect(*tcp_fastopen_connect.get().unwrap());
        }
        tcp_inq @ Inq => {
            let inq = tcp_inq.get().unwrap();
            options.tcp.set_receive_inq(*inq);
        }
        _ =>
            return Err(errno!(
                ENOPROTOOPT,
                "the socket option to be set is unknown"
            )),
    });

    Ok(NeedIfacePoll::FALSE)
}

impl State {
    /// Calls `f` to set raw socket option.
    ///
    /// For listening sockets, socket options are inherited by new connections. However, they are
    /// not updated for connections in the backlog queue.
    fn set_raw_option<R>(&self, set_option: impl FnOnce(&dyn RawTcpSetOption) -> R) -> Option<R> {
        match self {
            State::Init(_) => None,
            State::Connecting(connecting_stream) => {
                Some(connecting_stream.set_raw_option(set_option))
            }
            State::Connected(connected_stream) => connected_stream.set_raw_option(set_option),
            State::Listen(listen_stream) => Some(listen_stream.set_raw_option(set_option)),
        }
    }

    fn iface(&self) -> Option<&Arc<Iface>> {
        match self {
            State::Init(_) => None,
            State::Connecting(connecting_stream) => Some(connecting_stream.iface()),
            State::Connected(connected_stream) => connected_stream.iface(),
            State::Listen(listen_stream) => Some(listen_stream.iface()),
        }
    }

    fn set_reuse_addr(&self, reuse_addr: bool) {
        let bound_port = match self {
            State::Init(init_stream) => {
                if let Some(bound_port) = init_stream.bound_port() {
                    bound_port
                } else {
                    return;
                }
            }
            State::Connecting(connecting_stream) => connecting_stream.bound_port(),
            State::Connected(connected_stream) => {
                if let Some(bound_port) = connected_stream.bound_port() {
                    bound_port
                } else {
                    return;
                }
            }
            // Setting a listening address as reusable has no effect,
            // since no other sockets can bind to a listening port.
            State::Listen(_) => return,
        };

        bound_port.set_can_reuse(reuse_addr);
    }

    fn set_keep_alive(&self, is_keep_alive_enabled: bool, keep_intvl: u32) -> NeedIfacePoll {
        let interval = is_keep_alive_enabled.then(|| Duration::from_secs(keep_intvl as u64));

        let set_keepalive = |raw_socket: &dyn RawTcpSetOption| raw_socket.set_keep_alive(interval);

        self.set_raw_option(set_keepalive)
            .unwrap_or(NeedIfacePoll::FALSE)
    }
}

impl GetSocketLevelOption for (&State, &SocketTimeouts) {
    fn socket_type(&self) -> SockType {
        SockType::SOCK_STREAM
    }

    fn socket_protocol(&self) -> Option<i32> {
        Some(crate::util::net::Protocol::IPPROTO_TCP as i32)
    }

    fn is_listening(&self) -> bool {
        matches!(self.0, State::Listen(_))
    }

    fn socket_timeouts(&self) -> Option<&SocketTimeouts> {
        Some(self.1)
    }
}

impl SetSocketLevelOption for (&State, &TcpOptionSet, &SocketTimeouts) {
    fn set_reuse_addr(&self, reuse_addr: bool) {
        self.0.set_reuse_addr(reuse_addr);
    }

    fn set_keep_alive(&self, keep_alive: bool) -> NeedIfacePoll {
        self.0.set_keep_alive(keep_alive, self.1.keep_intvl())
    }

    fn socket_timeouts(&self) -> Option<&SocketTimeouts> {
        Some(self.2)
    }
}

impl SetIpLevelOption for State {
    fn set_hdrincl(&self, _hdrincl: bool) -> Result<()> {
        Err(errno!(
            ENOPROTOOPT,
            "IP_HDRINCL cannot be set on TCP sockets"
        ))
    }
}

impl Drop for StreamSocket {
    fn drop(&mut self) {
        let state = self.state.get_mut().take();

        let linger = self.options.get_mut().socket.linger();
        let conn = match state {
            State::Init(_) => return,
            State::Connecting(connecting_stream) => connecting_stream.into_connection(),
            State::Connected(connected_stream) => {
                connected_stream.close_loopback(linger.is_on() && linger.timeout().is_zero());
                match connected_stream.into_connection() {
                    Some(conn) => conn,
                    None => return,
                }
            }
            State::Listen(listen_stream) => {
                let listener = listen_stream.into_listener();
                listener.close();
                listener.iface().poll();
                return;
            }
        };

        close_and_linger(conn, linger, &self.pollee);
    }
}

// SPDX-License-Identifier: MPL-2.0

use aster_bigtcp::{
    errors::tcp::ListenError,
    socket::{RawTcpOption, RawTcpSetOption},
    wire::IpEndpoint,
};

use super::{
    connected::ConnectedStream,
    loopback::{DirectListenerGuard, register_direct_listener},
    observer::StreamObserver,
};
use crate::{
    events::IoEvents,
    net::{
        iface::{BoundTcpPort, Iface, TcpListener},
        net_ns::NetNamespace,
    },
    prelude::*,
    process::signal::Pollee,
};

pub(super) struct ListenStream {
    tcp_listener: TcpListener,
    direct_listener: Option<DirectListenerGuard>,
}

impl ListenStream {
    pub(super) fn new(
        net_ns: &Arc<NetNamespace>,
        bound_port: BoundTcpPort,
        backlog: usize,
        option: &RawTcpOption,
        observer: StreamObserver,
        pollee: Pollee,
    ) -> Result<Self, (BoundTcpPort, Error)> {
        const SOMAXCONN: usize = 4096;
        let max_conn = SOMAXCONN.min(backlog);

        match TcpListener::new_listen(bound_port, max_conn, option, observer) {
            Ok(tcp_listener) => {
                let local_ep = tcp_listener.local_endpoint();
                let direct_listener = register_direct_listener(net_ns, local_ep, max_conn, pollee);
                Ok(Self {
                    tcp_listener,
                    direct_listener,
                })
            }
            Err((bound_port, ListenError::AddressInUse)) => {
                Err((bound_port, errno!(EADDRINUSE, "listener key conflicts")))
            }
            Err((bound_port, ListenError::NoBufferSpace)) => Err((bound_port, errno!(ENOBUFS))),
            Err((_, err)) => {
                unreachable!("`new_listen` fails with {:?}, which should not happen", err)
            }
        }
    }

    /// Accepts a pending connection, returning `(stream, is_direct_loopback)`.
    pub(super) fn try_accept(&self) -> Result<(ConnectedStream, bool)> {
        if let Some(ref direct) = self.direct_listener
            && let Some(pending) = direct.try_pop()
        {
            return Ok((
                ConnectedStream::new_direct(
                    pending.loopback,
                    pending.local_endpoint,
                    pending.remote_endpoint,
                    false,
                ),
                true,
            ));
        }

        let (new_conn, remote_endpoint) = self
            .tcp_listener
            .accept()
            .ok_or_else(|| errno!(EAGAIN, "no pending connection is available"))?;

        Ok((
            ConnectedStream::new(new_conn, remote_endpoint, false),
            false,
        ))
    }

    pub(super) fn local_endpoint(&self) -> IpEndpoint {
        self.tcp_listener.local_endpoint()
    }

    pub(super) fn iface(&self) -> &Arc<Iface> {
        self.tcp_listener.iface()
    }

    pub(super) fn check_io_events(&self) -> IoEvents {
        let can_accept = self
            .direct_listener
            .as_ref()
            .is_some_and(|d| d.has_pending())
            || self.tcp_listener.can_accept();

        // If network packets come in simultaneously, the socket state may change in the middle.
        // However, the current pollee implementation should be able to handle this race condition.
        if can_accept {
            IoEvents::IN
        } else {
            IoEvents::empty()
        }
    }

    pub(super) fn set_raw_option<R>(
        &self,
        set_option: impl FnOnce(&dyn RawTcpSetOption) -> R,
    ) -> R {
        set_option(&self.tcp_listener)
    }

    pub(super) fn into_listener(self) -> TcpListener {
        drop(self.direct_listener);
        self.tcp_listener
    }
}

// SPDX-License-Identifier: MPL-2.0

use crate::{
    events::IoEvents,
    net::{
        net_ns::NetNamespace,
        socket::netlink::{
            GroupIdSet, NetlinkSocketAddr, receiver::MessageQueue, table::BoundHandle,
        },
    },
    prelude::*,
    syscall::SocketFilterProgram,
    util::bpf::{self, SockFilter},
};

pub(super) enum SocketFilter {
    Classic(Arc<Vec<SockFilter>>),
    Extended(Arc<SocketFilterProgram>),
}

pub struct BoundNetlink<Message: 'static> {
    pub(in crate::net::socket::netlink) handle: BoundHandle<Message>,
    pub(in crate::net::socket::netlink) remote_addr: NetlinkSocketAddr,
    pub(in crate::net::socket::netlink) receive_queue: Arc<Mutex<MessageQueue<Message>>>,
    filter: Option<SocketFilter>,
    pub(in crate::net::socket::netlink) net_ns: Arc<NetNamespace>,
    pub(in crate::net::socket::netlink) opener_can_admin: bool,
}

impl<Message: 'static> BoundNetlink<Message> {
    pub(super) fn new(
        handle: BoundHandle<Message>,
        message_queue: Arc<Mutex<MessageQueue<Message>>>,
        filter: Option<SocketFilter>,
        net_ns: Arc<NetNamespace>,
        opener_can_admin: bool,
    ) -> Self {
        Self {
            handle,
            remote_addr: NetlinkSocketAddr::new_unspecified(),
            receive_queue: message_queue,
            filter,
            net_ns,
            opener_can_admin,
        }
    }

    pub(super) fn set_filter(&mut self, filter: Option<SocketFilter>) {
        self.filter = filter;
    }

    /// Returns the number of bytes the attached filter keeps.
    pub(in crate::net::socket::netlink) fn filter_len(&self, message: &[u8]) -> usize {
        match &self.filter {
            None => message.len(),
            Some(SocketFilter::Classic(filter)) => {
                if matches!(bpf::run_filter(filter, message, true), Some(verdict) if verdict != 0) {
                    message.len()
                } else {
                    0
                }
            }
            Some(SocketFilter::Extended(filter)) => {
                message.len().min(filter.filter_packet(message) as usize)
            }
        }
    }

    pub(in crate::net::socket::netlink) fn bind_common(
        &mut self,
        endpoint: &NetlinkSocketAddr,
    ) -> Result<()> {
        if endpoint.port() != self.handle.port() {
            return_errno_with_message!(
                Errno::EINVAL,
                "the socket cannot be bound to a different port"
            );
        }

        let groups = endpoint.groups();
        self.handle.bind_groups(groups);

        Ok(())
    }

    pub(in crate::net::socket::netlink) fn check_io_events_common(&self) -> IoEvents {
        let mut events = IoEvents::OUT;

        let receive_queue = self.receive_queue.lock();
        if !receive_queue.is_empty() {
            events |= IoEvents::IN;
        }
        if receive_queue.has_errors() {
            events |= IoEvents::ERR;
        }

        events
    }

    pub(super) fn add_groups(&mut self, groups: GroupIdSet) {
        self.handle.add_groups(groups);
    }

    pub(super) fn drop_groups(&mut self, groups: GroupIdSet) {
        self.handle.drop_groups(groups);
    }
}

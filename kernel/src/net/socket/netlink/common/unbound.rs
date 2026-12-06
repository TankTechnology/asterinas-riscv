// SPDX-License-Identifier: MPL-2.0

use core::marker::PhantomData;

use crate::{
    events::IoEvents,
    net::{
        net_ns::NetNamespace,
        socket::{
            netlink::{
                GroupIdSet, NetlinkSocketAddr,
                common::bound::BoundNetlink,
                receiver::{MessageQueue, SocketFilter},
                table::SupportedNetlinkProtocol,
            },
            util::datagram_common,
        },
    },
    prelude::*,
    process::signal::Pollee,
};

pub(super) struct UnboundNetlink<P: SupportedNetlinkProtocol> {
    net_ns: Arc<NetNamespace>,
    opener_can_admin: bool,
    groups: GroupIdSet,
    filter: Option<SocketFilter>,
    phantom: PhantomData<BoundNetlink<P::Message>>,
}

impl<P: SupportedNetlinkProtocol> UnboundNetlink<P> {
    pub(super) fn new(net_ns: Arc<NetNamespace>, opener_can_admin: bool) -> Self {
        Self {
            net_ns,
            opener_can_admin,
            groups: GroupIdSet::new_empty(),
            filter: None,
            phantom: PhantomData,
        }
    }

    pub(super) fn addr(&self) -> NetlinkSocketAddr {
        NetlinkSocketAddr::new(0, self.groups)
    }

    pub(super) fn add_groups(&mut self, groups: GroupIdSet) {
        self.groups.add_groups(groups);
    }

    pub(super) fn drop_groups(&mut self, groups: GroupIdSet) {
        self.groups.drop_groups(groups);
    }

    pub(super) fn set_filter(&mut self, filter: Option<SocketFilter>) -> bool {
        core::mem::replace(&mut self.filter, filter).is_some()
    }

    fn bind_common(
        &mut self,
        endpoint: NetlinkSocketAddr,
        pollee: &Pollee,
    ) -> Result<BoundNetlink<P::Message>> {
        let (message_queue, message_receiver) =
            MessageQueue::<P::Message>::new_pair(pollee.clone(), self.filter.clone());

        let bound_handle = {
            let mut endpoint = endpoint;
            endpoint.add_groups(self.groups);
            <P as SupportedNetlinkProtocol>::bind(
                self.net_ns.netlink_sockets(),
                &endpoint,
                message_receiver,
            )?
        };

        Ok(BoundNetlink::new(
            bound_handle,
            message_queue,
            self.net_ns.clone(),
            self.opener_can_admin,
        ))
    }
}

impl<P: SupportedNetlinkProtocol> datagram_common::Unbound for UnboundNetlink<P> {
    type Endpoint = NetlinkSocketAddr;
    type BindOptions = ();

    type Bound = BoundNetlink<P::Message>;

    fn bind(
        &mut self,
        endpoint: &Self::Endpoint,
        pollee: &Pollee,
        _options: Self::BindOptions,
    ) -> Result<Self::Bound> {
        self.bind_common(*endpoint, pollee)
    }

    fn bind_ephemeral(
        &mut self,
        _remote_endpoint: &Self::Endpoint,
        pollee: &Pollee,
        _options: Self::BindOptions,
    ) -> Result<Self::Bound> {
        self.bind_common(NetlinkSocketAddr::new_unspecified(), pollee)
    }

    fn check_io_events(&self) -> IoEvents {
        IoEvents::OUT
    }
}

// SPDX-License-Identifier: MPL-2.0

use crate::{
    net::socket::netlink::{
        NetlinkSocketAddr, receiver::QueueableMessage, table::MulticastMessage,
    },
    prelude::*,
    util::MultiWrite,
};

/// A uevent message.
///
/// Note that uevent messages are not the same as common netlink messages.
/// It does not have a netlink header.
#[derive(Clone, Debug)]
pub(crate) struct UeventMessage {
    raw: Arc<[u8]>,
    src_addr: NetlinkSocketAddr,
}

impl UeventMessage {
    /// Creates a new uevent message.
    pub(super) fn new(payload: Vec<u8>, src_addr: NetlinkSocketAddr) -> Self {
        Self {
            raw: payload.into(),
            src_addr,
        }
    }

    /// Returns the source address of the uevent message.
    pub(super) fn src_addr(&self) -> &NetlinkSocketAddr {
        &self.src_addr
    }

    /// Writes the uevent to the given `writer`.
    pub(super) fn write_to(&self, writer: &mut dyn MultiWrite) -> Result<()> {
        let _nbytes = writer.write(&mut VmReader::from(self.raw.as_ref()))?;
        // `_nbytes` may be smaller than the message size. We ignore it to truncate the message.

        Ok(())
    }
}

impl QueueableMessage for UeventMessage {
    fn apply_filter(&mut self, filter: &crate::net::socket::SocketFilter) -> bool {
        let Some(length) = filter.accepted_len(&self.raw) else {
            return false;
        };
        if length < self.raw.len() {
            self.raw = Arc::from(&self.raw[..length]);
        }
        true
    }

    fn total_len(&self) -> usize {
        self.raw.len()
    }
}

impl MulticastMessage for UeventMessage {}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;
    use crate::{
        net::{
            net_ns::NetNamespace,
            socket::netlink::{
                GroupIdSet,
                receiver::MessageQueue,
                table::{NetlinkUeventProtocol, SupportedNetlinkProtocol},
            },
        },
        process::{UserNamespace, signal::Pollee},
    };

    #[ktest]
    fn multicast_uevent_stays_in_its_network_namespace() {
        crate::time::clocks::init_for_ktest();
        let owner = UserNamespace::get_init_singleton();
        let one = NetNamespace::new_child(owner.clone());
        let two = NetNamespace::new_child(owner.clone());
        let (queue, receiver) = MessageQueue::<UeventMessage>::new_pair(Pollee::new(), None);
        let (other, receiver2) = MessageQueue::<UeventMessage>::new_pair(Pollee::new(), None);
        let groups = GroupIdSet::from_group_id(1).unwrap();
        let addr = NetlinkSocketAddr::new(100, groups);
        let _bound = NetlinkUeventProtocol::bind(&one, &addr, receiver).unwrap();
        let _second = NetlinkUeventProtocol::bind(&two, &addr, receiver2).unwrap();
        let payload = b"add@/devices/virtual/net/lo\0ACTION=add\0DEVPATH=/devices/virtual/net/lo\0SUBSYSTEM=net\0SYNTH_UUID=0\0INTERFACE=lo\0IFINDEX=1\0SEQNUM=1\0";
        let msg = UeventMessage::new(payload.to_vec(), NetlinkSocketAddr::new(0, groups));
        NetlinkUeventProtocol::multicast(&one, groups, msg).unwrap();
        let actual = queue
            .lock()
            .dequeue_if(|msg, _| Ok((true, msg.raw.clone())))
            .unwrap();
        assert_eq!(actual.as_ref(), payload);
        assert!(
            other
                .lock()
                .dequeue_if(|_, _| Ok((false, ())))
                .is_err_and(|err| err.error() == Errno::EAGAIN)
        );
    }
}

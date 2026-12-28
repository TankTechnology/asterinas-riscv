// SPDX-License-Identifier: MPL-2.0

use ostd::mm::{FrameAllocOptions, Segment, io::util::HasVmReaderWriter};

use crate::{
    net::socket::netlink::{
        NetlinkSocketAddr, receiver::QueueableMessage, table::MulticastMessage,
    },
    prelude::*,
    util::{MultiRead, MultiWrite},
};

/// A uevent message.
///
/// Note that uevent messages are not the same as common netlink messages.
/// It does not have a netlink header.
#[derive(Clone, Debug)]
pub(crate) struct UeventMessage {
    raw: UeventPayload,
    src_addr: NetlinkSocketAddr,
}

#[derive(Clone, Debug)]
enum UeventPayload {
    Small(Arc<[u8]>),
    Large { segment: Segment<()>, len: usize },
}

impl UeventMessage {
    /// Creates a new uevent message.
    pub(super) fn new(payload: Vec<u8>, src_addr: NetlinkSocketAddr) -> Self {
        Self {
            raw: UeventPayload::Small(payload.into()),
            src_addr,
        }
    }

    pub(super) fn read_from(
        reader: &mut dyn MultiRead,
        len: usize,
        src_addr: NetlinkSocketAddr,
    ) -> Result<Self> {
        if len < PAGE_SIZE {
            let mut payload = vec![0; len];
            reader.read(&mut VmWriter::from(payload.as_mut_slice()))?;
            return Ok(Self::new(payload, src_addr));
        }

        let segment = FrameAllocOptions::new()
            .zeroed(false)
            .alloc_segment(len.div_ceil(PAGE_SIZE))?;
        reader.read(segment.writer().limit(len))?;

        Ok(Self {
            raw: UeventPayload::Large { segment, len },
            src_addr,
        })
    }

    /// Returns the source address of the uevent message.
    pub(super) fn src_addr(&self) -> &NetlinkSocketAddr {
        &self.src_addr
    }

    /// Writes the uevent to the given `writer`.
    pub(super) fn write_to(&self, writer: &mut dyn MultiWrite) -> Result<()> {
        let _nbytes = match &self.raw {
            UeventPayload::Small(payload) => writer.write(&mut VmReader::from(payload.as_ref()))?,
            UeventPayload::Large { segment, len } => writer.write(segment.reader().limit(*len))?,
        };
        // `_nbytes` may be smaller than the message size. We ignore it to truncate the message.

        Ok(())
    }
}

impl QueueableMessage for UeventMessage {
    fn apply_filter(&mut self, filter: &crate::net::socket::SocketFilter) -> bool {
        match &mut self.raw {
            UeventPayload::Small(payload) => {
                let Some(length) = filter.accepted_len(payload) else {
                    return false;
                };
                if length < payload.len() {
                    *payload = Arc::from(&payload[..length]);
                }
            }
            UeventPayload::Large { segment, len } => {
                let mut buf = vec![0u8; *len];
                let _ = segment
                    .reader()
                    .limit(*len)
                    .read(&mut VmWriter::from(buf.as_mut_slice()));
                let Some(length) = filter.accepted_len(&buf) else {
                    return false;
                };
                if length < *len {
                    *len = length;
                }
            }
        }
        true
    }

    fn total_len(&self) -> usize {
        match &self.raw {
            UeventPayload::Small(payload) => payload.len(),
            UeventPayload::Large { len, .. } => *len,
        }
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
        let UeventPayload::Small(actual) = actual else {
            panic!("expected small uevent payload");
        };
        assert_eq!(actual.as_ref(), payload);
        assert!(
            other
                .lock()
                .dequeue_if(|_, _| Ok((false, ())))
                .is_err_and(|err| err.error() == Errno::EAGAIN)
        );
    }
}

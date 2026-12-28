// SPDX-License-Identifier: MPL-2.0

//! Answer IPv4 socket dumps from the same per-namespace snapshots as procfs.

use aster_bigtcp::wire::IpAddress;

use super::{CDiagMsg, DiagMessage, DiagSegment};
use crate::{
    net::{
        net_ns::NetNamespace,
        socket::netlink::{
            addr::PortNum,
            message::{DoneSegment, ErrorSegment, ProtocolSegment, SegHdrCommonFlags},
            table::{NetlinkDiagProtocol, SupportedNetlinkProtocol},
        },
    },
    prelude::*,
};

pub(super) fn handle_request(ns: &NetNamespace, request: &DiagSegment, port: PortNum) {
    let Some(req) = request.request() else {
        return;
    };
    let mut header = *request.header();
    header.pid = port;
    let mut segments = Vec::new();
    let mut add = |local, sport, remote, dport, state: u8| {
        let (IpAddress::Ipv4(src), IpAddress::Ipv4(dst)) = (local, remote) else {
            return;
        };
        if req.filter_source_port().is_some_and(|p| p != sport)
            || req.filter_destination_port().is_some_and(|p| p != dport)
            || (req.states() != 0 && req.states() & (1u32 << state) == 0)
        {
            return;
        }
        let msg = CDiagMsg::new(state, sport, dport, src.octets(), dst.octets());
        segments.push(DiagSegment::new_reply(&header, msg));
    };
    if req.family() == CDiagMsg::AF_INET {
        if req.protocol() == CDiagMsg::PROTOCOL_TCP {
            for socket in crate::net::tcp_socket_snapshots(ns) {
                add(
                    socket.local_address,
                    socket.local_port,
                    socket.remote_address,
                    socket.remote_port,
                    socket.state,
                );
            }
        } else {
            for socket in crate::net::udp_socket_snapshots(ns) {
                add(
                    socket.local_address,
                    socket.local_port,
                    socket.remote_address,
                    socket.remote_port,
                    7,
                );
            }
        }
    }
    segments.push(DiagSegment::Done(DoneSegment::new_from_request(
        &header, None,
    )));
    for segment in &mut segments {
        segment.header_mut().flags |= SegHdrCommonFlags::MULTI.bits();
    }
    if let Err(err) = NetlinkDiagProtocol::unicast(ns, port, DiagMessage::new(segments)) {
        debug!("failed to deliver socket diagnostics: {:?}", err);
    }
}

pub(super) fn report_error(ns: &NetNamespace, mut err: ErrorSegment, port: PortNum) {
    err.header_mut().pid = port;
    let msg = DiagMessage::new(vec![DiagSegment::Error(err)]);
    if let Err(err) = NetlinkDiagProtocol::unicast(ns, port, msg) {
        debug!("failed to deliver socket diagnostic error: {:?}", err);
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::{super::message::SOCK_DIAG_BY_FAMILY, *};
    use crate::{
        net::socket::{
            netlink::{
                GroupIdSet, NetlinkSocketAddr,
                message::{CSegmentType, GetRequestFlags},
                options::NetlinkOptionSet,
                receiver::{MessageQueue, QueueableMessage},
            },
            util::{SendFlags, datagram_common::SendRecv},
        },
        process::{UserNamespace, signal::Pollee},
    };

    type BoundDiag = super::super::bound::BoundNetlinkDiag;
    type DiagQueue = Arc<Mutex<MessageQueue<DiagMessage>>>;

    fn bind_socket(port: u32) -> (BoundDiag, DiagQueue) {
        crate::time::clocks::init_for_ktest();
        let net_ns = NetNamespace::new_child(UserNamespace::get_init_singleton().clone());
        let (queue, receiver) = MessageQueue::new_pair(Pollee::new(), None);
        let handle = NetlinkDiagProtocol::bind(
            &net_ns,
            &NetlinkSocketAddr::new(port, GroupIdSet::new(0)),
            receiver,
        )
        .unwrap();
        let bound = BoundDiag {
            net_ns,
            handle,
            remote_addr: NetlinkSocketAddr::new_unspecified(),
            receive_queue: queue.clone(),
        };
        (bound, queue)
    }

    fn build_request(family: u8, protocol: u8, seq: u32) -> [u8; 72] {
        let mut bytes = [0u8; 72];
        bytes[0..4].copy_from_slice(&72u32.to_ne_bytes());
        bytes[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
        let flags = SegHdrCommonFlags::REQUEST.bits() | GetRequestFlags::DUMP.bits();
        bytes[6..8].copy_from_slice(&flags.to_ne_bytes());
        bytes[8..12].copy_from_slice(&seq.to_ne_bytes());
        bytes[16] = family;
        bytes[17] = protocol;
        bytes
    }

    fn send_req(bound: &BoundDiag, req: &[u8]) {
        bound
            .try_send(
                &mut VmReader::from(req).to_fallible(),
                &NetlinkSocketAddr::new_unspecified(),
                SendFlags::empty(),
                NetlinkOptionSet::default(),
            )
            .unwrap();
    }

    fn dequeue_one(queue: &DiagQueue) -> Vec<u8> {
        queue
            .lock()
            .dequeue_if(|msg, _| {
                let mut out = vec![0u8; msg.total_len()];
                let mut w = VmWriter::from(out.as_mut_slice()).to_fallible();
                msg.write_to(&mut w).unwrap();
                Ok((true, out))
            })
            .expect("expected a queued diag message")
    }

    struct RawSegHeader {
        seg_type: u16,
        flags: u16,
        seq: u32,
        pid: u32,
    }

    fn parse_headers(buf: &[u8]) -> (Vec<RawSegHeader>, i32) {
        let mut offset = 0;
        let mut headers = Vec::new();
        let mut error_code = 0i32;
        while offset + 16 <= buf.len() {
            let seg_len = u32::from_ne_bytes(buf[offset..offset + 4].try_into().unwrap());
            let seg_type = u16::from_ne_bytes(buf[offset + 4..offset + 6].try_into().unwrap());
            let flags = u16::from_ne_bytes(buf[offset + 6..offset + 8].try_into().unwrap());
            let seq = u32::from_ne_bytes(buf[offset + 8..offset + 12].try_into().unwrap());
            let pid = u32::from_ne_bytes(buf[offset + 12..offset + 16].try_into().unwrap());
            headers.push(RawSegHeader {
                seg_type,
                flags,
                seq,
                pid,
            });
            if seg_type == CSegmentType::ERROR as u16 {
                error_code = i32::from_ne_bytes(buf[offset + 16..offset + 20].try_into().unwrap());
            }
            offset += (seg_len as usize + 3) & !3;
        }
        (headers, error_code)
    }

    #[ktest]
    fn diag_ipv4_dump_and_error_headers_address_the_client_port() {
        const PORT: u32 = 4242;
        const SEQ_V4: u32 = 0x1234_0001;
        const SEQ_BAD_PROTO: u32 = 0x1234_0003;
        let (bound, queue) = bind_socket(PORT);

        let v4 = build_request(CDiagMsg::AF_INET, CDiagMsg::PROTOCOL_TCP, SEQ_V4);
        send_req(&bound, &v4);
        let buf = dequeue_one(&queue);
        assert!(queue.lock().is_empty());
        let (headers, _) = parse_headers(&buf);
        assert!(!headers.is_empty());
        assert_eq!(headers.last().unwrap().seg_type, CSegmentType::DONE as u16);
        for header in &headers {
            assert_eq!(header.seq, SEQ_V4);
            assert_eq!(header.pid, PORT);
            assert_ne!(header.flags & SegHdrCommonFlags::MULTI.bits(), 0);
        }

        let bad_proto = build_request(CDiagMsg::AF_INET, 132, SEQ_BAD_PROTO);
        send_req(&bound, &bad_proto);
        let buf = dequeue_one(&queue);
        assert!(queue.lock().is_empty());
        let (headers, error_code) = parse_headers(&buf);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].seg_type, CSegmentType::ERROR as u16);
        assert_eq!(headers[0].seq, SEQ_BAD_PROTO);
        assert_eq!(headers[0].pid, PORT);
        assert_eq!(error_code, -(Errno::EOPNOTSUPP as i32));
    }

    #[ktest]
    fn diag_ipv6_tcp_dump_returns_empty_done() {
        const PORT: u32 = 4243;
        const SEQ_V6: u32 = 0x1234_0002;
        let (bound, queue) = bind_socket(PORT);

        let v6 = build_request(CDiagMsg::AF_INET6, CDiagMsg::PROTOCOL_TCP, SEQ_V6);
        send_req(&bound, &v6);
        let buf = dequeue_one(&queue);
        assert!(queue.lock().is_empty());
        let (headers, _) = parse_headers(&buf);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].seg_type, CSegmentType::DONE as u16);
        assert_eq!(headers[0].seq, SEQ_V6);
        assert_eq!(headers[0].pid, PORT);
    }
}

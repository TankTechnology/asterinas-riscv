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

pub(super) fn report_error(ns: &NetNamespace, err: ErrorSegment, port: PortNum) {
    let msg = DiagMessage::new(vec![DiagSegment::Error(err)]);
    if let Err(err) = NetlinkDiagProtocol::unicast(ns, port, msg) {
        debug!("failed to deliver socket diagnostic error: {:?}", err);
    }
}

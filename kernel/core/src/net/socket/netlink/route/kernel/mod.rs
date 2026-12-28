// SPDX-License-Identifier: MPL-2.0

//! This module defines the kernel socket,
//! which is responsible for handling requests from user space.

use core::marker::PhantomData;

use super::message::{RtnlMessage, RtnlSegment};
use crate::{
    net::socket::netlink::{
        addr::PortNum,
        message::{ErrorSegment, ProtocolSegment, SegHdrCommonFlags},
        table::{NetlinkRouteProtocol, SupportedNetlinkProtocol},
    },
    prelude::*,
};

mod addr;
mod link;
mod route;
mod util;

pub(super) struct NetlinkRouteKernelSocket {
    _private: PhantomData<()>,
}

impl NetlinkRouteKernelSocket {
    const fn new() -> Self {
        Self {
            _private: PhantomData,
        }
    }

    pub(super) fn handle_request(
        &self,
        net_ns: &Arc<crate::net::net_ns::NetNamespace>,
        request: &RtnlSegment,
        dst_port: PortNum,
        strict_check: bool,
        opener_net_admin: bool,
    ) {
        debug!("netlink route request: {:?}", request);

        let request_header = request.header();

        // A route mutation needs authority at socket creation and at send time.
        if matches!(
            request,
            RtnlSegment::SetLink(_)
                | RtnlSegment::NewLink(_)
                | RtnlSegment::DelLink(_)
                | RtnlSegment::NewAddr(_)
                | RtnlSegment::NewRoute(_)
        ) && (!opener_net_admin
            || crate::net::socket::util::options::check_net_admin(net_ns.owner()).is_err())
        {
            let error = errno!(EPERM, "route changes require CAP_NET_ADMIN");
            self.report_error(
                net_ns,
                ErrorSegment::new_from_request(request_header, Some(error)),
                dst_port,
            );
            return;
        }
        let response_segments = match request {
            RtnlSegment::NewLink(request_segment) => link::do_new_link(net_ns, request_segment),
            RtnlSegment::DelLink(request_segment) => link::do_del_link(net_ns, request_segment),
            RtnlSegment::SetLink(request_segment) => link::do_set_link(net_ns, request_segment),
            RtnlSegment::GetLink(request_segment) => {
                link::do_get_link(net_ns, request_segment, strict_check)
            }
            RtnlSegment::NewAddr(request_segment) => addr::do_new_addr(net_ns, request_segment),
            RtnlSegment::GetAddr(request_segment) => {
                addr::do_get_addr(net_ns, request_segment, strict_check)
            }
            RtnlSegment::GetRoute(request_segment) => route::do_get_route(net_ns, request_segment),
            RtnlSegment::NewRoute(request_segment) => route::do_new_route(net_ns, request_segment),
            _ => Err(errno!(
                EOPNOTSUPP,
                "the netlink route request is not supported",
            )),
        };

        let mut response_segments = match response_segments {
            Ok(mut segments) => {
                // A dump ends with NLMSG_DONE. Single requests can need both data and an ACK.
                let ack_requested = SegHdrCommonFlags::from_bits_truncate(request_header.flags)
                    .contains(SegHdrCommonFlags::ACK);
                if ack_requested && !matches!(segments.last(), Some(RtnlSegment::Done(_))) {
                    let ack = ErrorSegment::new_from_request(request_header, None);
                    segments.push(RtnlSegment::Error(ack));
                }
                for segment in &mut segments {
                    segment.header_mut().pid = dst_port;
                }
                segments
            }
            Err(error) => {
                // TODO: Deal with the `NetlinkMessageCommonFlags::ACK` flag.
                // Should we return `ErrorSegment` if ACK flag does not exist?
                // Reference: <https://docs.kernel.org/userspace-api/netlink/intro.html#netlink-message-types>.
                let err_segment = ErrorSegment::new_from_request(request_header, Some(error));
                self.report_error(net_ns, err_segment, dst_port);
                return;
            }
        };

        // Modern Linux may place the `NLMSG_DONE` segment
        // in the same message as the preceding segments,
        // depending on the message type.
        // Legacy Linux generally delivered the `NLMSG_DONE` segment
        // in a separate message.
        // We follow the legacy Linux behavior here because it is simpler.
        // Reference: <https://elixir.bootlin.com/linux/v7.1/source/net/core/rtnetlink.c#L6870>.
        let done_segments = if matches!(response_segments.last(), Some(RtnlSegment::Done(_))) {
            response_segments.split_off(response_segments.len() - 1)
        } else {
            Vec::new()
        };

        for segments in [response_segments, done_segments] {
            if segments.is_empty() {
                continue;
            }

            let response = RtnlMessage::new(segments);
            debug!("netlink route response: {:?}", response);

            let _ = NetlinkRouteProtocol::unicast(net_ns, dst_port, response);
        }
    }

    // FIXME: This method only accepts `ErrorSegment`,
    // but some errors should be reported using `DoneSegment` with a negative errno.
    // For example, Linux reports validation failures in strict dump requests this way.
    // Adjust this API and its callers to support both response types.
    pub(super) fn report_error(
        &self,
        net_ns: &crate::net::net_ns::NetNamespace,
        mut err_segment: ErrorSegment,
        dst_port: PortNum,
    ) {
        err_segment.header_mut().pid = dst_port;
        let response = RtnlMessage::new(vec![RtnlSegment::Error(err_segment)]);

        debug!("netlink route error: {:?}", response);

        let _ = NetlinkRouteProtocol::unicast(net_ns, dst_port, response);
    }
}

/// FIXME: NETLINK_ROUTE_KERNEL should be a per-network namespace socket
static NETLINK_ROUTE_KERNEL: NetlinkRouteKernelSocket = NetlinkRouteKernelSocket::new();

pub(super) fn get_netlink_route_kernel() -> &'static NetlinkRouteKernelSocket {
    &NETLINK_ROUTE_KERNEL
}

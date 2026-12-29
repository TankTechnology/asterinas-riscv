// SPDX-License-Identifier: MPL-2.0

//! Handle link-related requests.

use align_ext::AlignExt;
use aster_bigtcp::{
    iface::{InterfaceFlags, InterfaceName},
    wire::EthernetAddress,
};

use super::util::{self, ResponseMode};
use crate::{
    fs::{
        file::{InodeHandle, file_table::RawFileDesc},
        pseudofs::NsFile,
    },
    net::{
        iface::{DEFAULT_TX_QUEUE_LEN, Iface, bridge, tun, veth},
        net_ns::NetNamespace,
        socket::netlink::{
            GroupIdSet,
            message::{CMsgSegHdr, CSegmentType, GetRequestFlags, SegHdrCommonFlags},
            route::message::{
                CIfinfoMsg, LinkAttr, LinkAttrClass, LinkSegment, RtnlMessage, RtnlSegment,
            },
            table::{NetlinkRouteProtocol, SupportedNetlinkProtocol},
        },
    },
    prelude::*,
    process::{pid_table, posix_thread::AsPosixThread},
    util::net::CSocketAddrFamily,
};

/// The unspecified link-layer address.
const UNSPECIFIED_LINK_ADDR: EthernetAddress = EthernetAddress([0; 6]);

pub(super) fn do_get_link(
    net_ns: &NetNamespace,
    request_segment: &LinkSegment,
    strict_check: bool,
) -> Result<Vec<RtnlSegment>> {
    validate_getlink_request(request_segment, strict_check)?;

    let filter_by = FilterBy::from_request(request_segment)?;

    let mut response_segments: Vec<RtnlSegment> = net_ns
        .ifaces()
        .iter()
        // Filter to include only requested links.
        .filter(|iface| match &filter_by {
            FilterBy::Index(index) => *index == iface.index(),
            FilterBy::Name(name) => *name == iface.name().as_cstr(),
            FilterBy::Dump => true,
        })
        .map(|iface| iface_to_new_link(request_segment.header(), iface))
        .map(RtnlSegment::NewLink)
        .collect();

    let response_mode = match filter_by {
        FilterBy::Dump => ResponseMode::Dump,
        FilterBy::Index(_) | FilterBy::Name(_) => ResponseMode::Single,
    };

    if response_mode == ResponseMode::Single && response_segments.is_empty() {
        return Err(errno!(ENODEV, "no link found"));
    }

    util::finish_response(
        request_segment.header(),
        response_mode,
        &mut response_segments,
    );

    Ok(response_segments)
}

/// Handles an `RTM_SETLINK` request.
pub(super) fn do_set_link(
    net_ns: &Arc<NetNamespace>,
    request_segment: &LinkSegment,
) -> Result<Vec<RtnlSegment>> {
    modify_existing_link(net_ns, request_segment, false)
}

/// Handles an `RTM_NEWLINK` request (create `veth` or modify/move an existing link).
pub(super) fn do_new_link(
    net_ns: &Arc<NetNamespace>,
    request_segment: &LinkSegment,
) -> Result<Vec<RtnlSegment>> {
    const NLM_F_CREATE: u16 = 0x400;
    let is_create = request_segment.header().flags & NLM_F_CREATE != 0;
    let has_link_info = request_segment
        .attrs()
        .iter()
        .any(|attr| matches!(attr, LinkAttr::LinkInfo(_)));

    if is_create && has_link_info && request_segment.body().index == 0 {
        return create_link(net_ns, request_segment);
    }

    modify_existing_link(net_ns, request_segment, true)
}

/// Broadcasts an `RTM_NEWLINK` notification to `RTMGRP_LINK` subscribers in `net_ns`.
fn notify_link_change(net_ns: &NetNamespace, iface: &Arc<Iface>) {
    const RTMGRP_LINK_ID: u32 = 1;
    let Ok(groups) = GroupIdSet::from_group_id(RTMGRP_LINK_ID) else {
        return;
    };
    let zero_hdr = CMsgSegHdr {
        len: 0,
        type_: CSegmentType::NEWLINK as u16,
        flags: 0,
        seq: 0,
        pid: 0,
    };
    NetlinkRouteProtocol::multicast_with(net_ns, groups, || {
        RtnlMessage::new(vec![RtnlSegment::NewLink(iface_to_new_link(
            &zero_hdr, iface,
        ))])
    });
}

/// Handles an `RTM_DELLINK` request (delete a `veth` pair or `bridge`).
pub(super) fn do_del_link(
    net_ns: &Arc<NetNamespace>,
    request_segment: &LinkSegment,
) -> Result<Vec<RtnlSegment>> {
    let iface = find_target_iface(net_ns, request_segment)?;
    if veth::delete_veth(net_ns, &iface).is_ok() {
        return Ok(Vec::new());
    }
    if tun::delete_tun(net_ns, &iface).is_ok() {
        return Ok(Vec::new());
    }
    bridge::delete_bridge(net_ns, &iface)?;
    Ok(Vec::new())
}

fn find_target_iface(net_ns: &NetNamespace, request_segment: &LinkSegment) -> Result<Arc<Iface>> {
    let body = request_segment.body();
    if body.index != 0 {
        return net_ns
            .find_iface_by_index(body.index)
            .ok_or_else(|| errno!(ENODEV, "no link found"));
    }
    if let Some(name) = request_segment.attrs().iter().find_map(|attr| match attr {
        LinkAttr::Name(name) => Some(name.as_cstr()),
        _ => None,
    }) {
        return net_ns
            .find_iface_by_name(name)
            .ok_or_else(|| errno!(ENODEV, "no link found"));
    }
    Err(errno!(ENODEV, "the interface index is not specified"))
}

fn resolve_target_net_ns(pid: Option<u32>, fd: Option<u32>) -> Result<Option<Arc<NetNamespace>>> {
    if let Some(fd) = fd {
        let current_thread = current_thread!();
        let posix_thread = current_thread
            .as_posix_thread()
            .ok_or_else(|| errno!(EINVAL, "current thread has no file table"))?;
        let file = {
            let file_table = posix_thread.file_table().lock();
            let file_table = file_table
                .as_ref()
                .ok_or_else(|| errno!(EBADF, "file table is closed"))?;
            file_table
                .read()
                .get_file((fd as RawFileDesc).try_into()?)?
                .clone()
        };
        let inode_handle = file
            .downcast_ref::<InodeHandle>()
            .ok_or_else(|| errno!(EINVAL, "netns fd is not an inode handle"))?;
        let ns_file = inode_handle
            .downcast_open_file::<NsFile<NetNamespace>>()?
            .ok_or_else(|| errno!(EINVAL, "netns fd is not a network namespace"))?;
        return Ok(Some(ns_file.ns().clone()));
    }

    if let Some(pid) = pid {
        let process = pid_table::pid_table_mut()
            .get_process(pid)
            .ok_or_else(|| errno!(ESRCH, "no process with the requested netns pid"))?;
        let main_thread = process.main_thread();
        let posix_thread = main_thread
            .as_posix_thread()
            .ok_or_else(|| errno!(ESRCH, "target process has no POSIX thread"))?;
        let net_ns = posix_thread
            .ns_proxy()
            .lock()
            .as_ref()
            .map(|proxy| proxy.net_ns().clone())
            .ok_or_else(|| errno!(ESRCH, "target process has exited"))?;
        return Ok(Some(net_ns));
    }

    Ok(None)
}

fn modify_existing_link(
    net_ns: &Arc<NetNamespace>,
    request_segment: &LinkSegment,
    check_excl: bool,
) -> Result<Vec<RtnlSegment>> {
    let mut iface = find_target_iface(net_ns, request_segment)?;

    const NLM_F_EXCL: u16 = 0x200;
    if check_excl
        && request_segment.header().type_ == CSegmentType::NEWLINK as u16
        && request_segment.header().flags & NLM_F_EXCL != 0
    {
        return Err(errno!(EEXIST, "the interface already exists"));
    }

    let net_ns_pid = request_segment.attrs().iter().find_map(|attr| match attr {
        LinkAttr::NetNsPid(pid) => Some(*pid),
        _ => None,
    });
    let net_ns_fd = request_segment.attrs().iter().find_map(|attr| match attr {
        LinkAttr::NetNsFd(fd) => Some(*fd),
        _ => None,
    });
    let new_name = if request_segment.body().index != 0 {
        request_segment.attrs().iter().find_map(|attr| match attr {
            LinkAttr::Name(name) => Some(*name),
            _ => None,
        })
    } else {
        None
    };

    if let Some(target_ns) = resolve_target_net_ns(net_ns_pid, net_ns_fd)? {
        iface = veth::move_veth_to_ns(net_ns, &iface, &target_ns, new_name)?;
        notify_link_change(&target_ns, &iface);
    } else if let Some(name) = new_name
        && name != *iface.name()
    {
        iface = veth::move_veth_to_ns(net_ns, &iface, net_ns, Some(name))?;
        notify_link_change(net_ns, &iface);
    } else if let Some(master_index) = request_segment.attrs().iter().find_map(|attr| match attr {
        LinkAttr::Master(master) => Some(*master),
        _ => None,
    }) {
        if master_index == 0 {
            bridge::detach_port(&iface)?;
        } else {
            let master_iface = net_ns
                .find_iface_by_index(master_index)
                .ok_or_else(|| errno!(ENODEV, "master bridge not found"))?;
            bridge::attach_port(&master_iface, &iface)?;
        }
    }

    let body = request_segment.body();
    if body.flags == 0 && body.change == 0 {
        return Ok(Vec::new());
    }

    let requested_flags = InterfaceFlags::from_bits_truncate(body.flags);
    let change = InterfaceFlags::from_bits_truncate(body.change);
    let new_flags = updated_link_flags(iface.flags(), requested_flags, change);
    iface.set_flags(new_flags);
    veth::sync_veth_carrier(&iface);
    bridge::sync_bridge_carrier(&iface);
    tun::sync_tun_carrier(&iface);
    notify_link_change(net_ns, &iface);

    Ok(Vec::new())
}

fn iter_nested_tlvs(mut bytes: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    core::iter::from_fn(move || {
        if bytes.len() < 4 {
            return None;
        }
        let len = u16::from_ne_bytes([bytes[0], bytes[1]]) as usize;
        let attr_type = u16::from_ne_bytes([bytes[2], bytes[3]]) & 0x3fff;
        if len < 4 || len > bytes.len() {
            return None;
        }
        let payload = &bytes[4..len];
        let step = len.align_up(4).min(bytes.len());
        bytes = &bytes[step..];
        Some((attr_type, payload))
    })
}

fn create_link(
    net_ns: &Arc<NetNamespace>,
    request_segment: &LinkSegment,
) -> Result<Vec<RtnlSegment>> {
    const IFLA_INFO_KIND: u16 = 1;
    const IFLA_INFO_DATA: u16 = 2;
    const VETH_INFO_PEER: u16 = 1;

    let Some(link_info) = request_segment.attrs().iter().find_map(|attr| match attr {
        LinkAttr::LinkInfo(bytes) => Some(bytes.as_slice()),
        _ => None,
    }) else {
        return Err(errno!(EINVAL, "missing IFLA_LINKINFO"));
    };

    let mut kind: Option<&[u8]> = None;
    let mut info_data: Option<&[u8]> = None;
    for (attr_type, payload) in iter_nested_tlvs(link_info) {
        match attr_type {
            IFLA_INFO_KIND => kind = Some(payload),
            IFLA_INFO_DATA => info_data = Some(payload),
            _ => {}
        }
    }

    let kind_trimmed = kind
        .map(|k| k.split(|&b| b == 0).next().unwrap_or(k))
        .unwrap_or(&[]);

    if kind_trimmed == b"bridge" {
        let name = request_segment.attrs().iter().find_map(|attr| match attr {
            LinkAttr::Name(name) => Some(*name),
            _ => None,
        });
        let br = bridge::create_bridge(net_ns, name)?;
        let body = request_segment.body();
        if body.flags != 0 || body.change != 0 {
            let requested_flags = InterfaceFlags::from_bits_truncate(body.flags);
            let change = InterfaceFlags::from_bits_truncate(body.change);
            let new_flags = updated_link_flags(br.flags(), requested_flags, change);
            br.set_flags(new_flags);
            bridge::sync_bridge_carrier(&br);
        }
        notify_link_change(net_ns, &br);
        return Ok(Vec::new());
    }

    if kind_trimmed != b"veth" {
        return Err(errno!(EOPNOTSUPP, "unsupported link kind"));
    }

    let primary_name = request_segment.attrs().iter().find_map(|attr| match attr {
        LinkAttr::Name(name) => Some(*name),
        _ => None,
    });
    let primary_ns_pid = request_segment.attrs().iter().find_map(|attr| match attr {
        LinkAttr::NetNsPid(pid) => Some(*pid),
        _ => None,
    });
    let primary_ns_fd = request_segment.attrs().iter().find_map(|attr| match attr {
        LinkAttr::NetNsFd(fd) => Some(*fd),
        _ => None,
    });

    let mut peer_name: Option<InterfaceName> = None;
    let mut peer_ns_pid: Option<u32> = None;
    let mut peer_ns_fd: Option<u32> = None;

    if let Some(data) = info_data {
        for (attr_type, payload) in iter_nested_tlvs(data) {
            if attr_type == VETH_INFO_PEER && payload.len() >= size_of::<CIfinfoMsg>() {
                let peer_attrs = &payload[size_of::<CIfinfoMsg>()..];
                for (p_type, p_val) in iter_nested_tlvs(peer_attrs) {
                    if p_type == LinkAttrClass::IFNAME as u16 && !p_val.is_empty() {
                        let mut buf = [0u8; InterfaceName::MAX_BYTES_WITH_NUL];
                        let n = p_val.len().min(buf.len() - 1);
                        buf[..n].copy_from_slice(&p_val[..n]);
                        peer_name = Some(InterfaceName::from_bytes_until_nul(&buf));
                    } else if p_type == LinkAttrClass::NET_NS_PID as u16 && p_val.len() == 4 {
                        peer_ns_pid =
                            Some(u32::from_ne_bytes([p_val[0], p_val[1], p_val[2], p_val[3]]));
                    } else if p_type == LinkAttrClass::NET_NS_FD as u16 && p_val.len() == 4 {
                        peer_ns_fd =
                            Some(u32::from_ne_bytes([p_val[0], p_val[1], p_val[2], p_val[3]]));
                    }
                }
            }
        }
    }

    let primary_target_ns =
        resolve_target_net_ns(primary_ns_pid, primary_ns_fd)?.unwrap_or_else(|| net_ns.clone());
    let peer_target_ns =
        resolve_target_net_ns(peer_ns_pid, peer_ns_fd)?.unwrap_or_else(|| net_ns.clone());

    let (iface_a, iface_b) =
        veth::create_veth_pair(&primary_target_ns, primary_name, &peer_target_ns, peer_name)?;

    let body = request_segment.body();
    if body.flags != 0 || body.change != 0 {
        let requested_flags = InterfaceFlags::from_bits_truncate(body.flags);
        let change = InterfaceFlags::from_bits_truncate(body.change);
        let new_flags = updated_link_flags(iface_a.flags(), requested_flags, change);
        iface_a.set_flags(new_flags);
        veth::sync_veth_carrier(&iface_a);
    }
    notify_link_change(&primary_target_ns, &iface_a);
    notify_link_change(&peer_target_ns, &iface_b);

    Ok(Vec::new())
}

/// Computes `new = (old & !change) | (flags & change)` as Linux does.
///
/// Some tools send an empty change mask and expect the well-known
/// administrative bits in `flags` to be applied directly.
fn updated_link_flags(
    old_flags: InterfaceFlags,
    requested_flags: InterfaceFlags,
    change: InterfaceFlags,
) -> InterfaceFlags {
    let administrative = InterfaceFlags::UP | InterfaceFlags::RUNNING;
    if change.is_empty() {
        (old_flags & !administrative) | (requested_flags & administrative)
    } else {
        (old_flags & !change) | (requested_flags & change)
    }
}

enum FilterBy<'a> {
    Index(u32),
    Name(&'a CStr),
    Dump,
}

impl<'a> FilterBy<'a> {
    fn from_request(request_segment: &'a LinkSegment) -> Result<Self> {
        let dump_all = {
            let flags = GetRequestFlags::from_bits_truncate(request_segment.header().flags);
            flags.contains(GetRequestFlags::DUMP)
        };
        if dump_all {
            return Ok(Self::Dump);
        }

        // `index` takes precedence over `required_name`.

        let required_index = request_segment.body().index;
        if required_index != 0 {
            return Ok(Self::Index(required_index));
        }

        let required_name = request_segment.attrs().iter().find_map(|attr| {
            if let LinkAttr::Name(name) = attr {
                Some(name.as_cstr())
            } else {
                None
            }
        });
        if let Some(required_name) = required_name {
            return Ok(Self::Name(required_name));
        }

        Err(errno!(
            EINVAL,
            "either interface name or index should be specified for non-dump mode"
        ))
    }
}

fn validate_getlink_request(request_segment: &LinkSegment, strict_check: bool) -> Result<()> {
    if !strict_check {
        return Ok(());
    }

    let body = request_segment.body();
    // GETLINK reserves these fields.
    // Reference: <https://elixir.bootlin.com/linux/v7.1/source/net/core/rtnetlink.c#L4141>.
    if body._pad != 0 || body.type_ != 0 || body.flags != 0 || body.change != 0 {
        return Err(errno!(
            EINVAL,
            "the link request header contains nonzero padding, type, flags, or change"
        ));
    }

    // Linux accepts different attributes for link dumps and single-link queries
    // when strict checking is enabled.
    let flags = GetRequestFlags::from_bits_truncate(request_segment.header().flags);
    let allowed = if flags.contains(GetRequestFlags::DUMP) {
        if body.index != 0 {
            return Err(errno!(
                EINVAL,
                "filtering by interface index is not supported for link dumps"
            ));
        }
        // Reference: <https://elixir.bootlin.com/linux/v7.1/source/net/core/rtnetlink.c#L2495>.
        [
            LinkAttrClass::MASTER,
            LinkAttrClass::LINKINFO,
            LinkAttrClass::EXT_MASK,
            LinkAttrClass::IF_NETNSID,
        ]
        .as_slice()
    } else {
        // Reference: <https://elixir.bootlin.com/linux/v7.1/source/net/core/rtnetlink.c#L4152>.
        [
            LinkAttrClass::IFNAME,
            LinkAttrClass::EXT_MASK,
            LinkAttrClass::IF_NETNSID,
        ]
        .as_slice()
    };
    for attr in request_segment.attrs() {
        if !allowed.contains(&attr.class()) {
            return Err(errno!(
                EINVAL,
                "the attribute is not allowed in this link request"
            ));
        }
    }
    Ok(())
}

fn encode_link_info_kind(kind_with_nul: &[u8]) -> Vec<u8> {
    const IFLA_INFO_KIND: u16 = 1;
    let nla_len = 4 + kind_with_nul.len();
    let padded_len = nla_len.align_up(4);
    let mut buf = Vec::with_capacity(padded_len);
    buf.extend_from_slice(&(nla_len as u16).to_ne_bytes());
    buf.extend_from_slice(&IFLA_INFO_KIND.to_ne_bytes());
    buf.extend_from_slice(kind_with_nul);
    buf.resize(padded_len, 0);
    buf
}

fn iface_to_new_link(request_header: &CMsgSegHdr, iface: &Arc<Iface>) -> LinkSegment {
    let header = CMsgSegHdr {
        len: 0,
        type_: CSegmentType::NEWLINK as _,
        flags: SegHdrCommonFlags::empty().bits(),
        seq: request_header.seq,
        pid: request_header.pid,
    };

    let link_message = CIfinfoMsg {
        family: CSocketAddrFamily::AF_UNSPEC as u8,
        _pad: 0,
        type_: iface.type_() as u16,
        index: iface.index(),
        flags: iface.flags().bits(),
        change: 0,
    };

    // Linux may report dozens of attributes in a fixed order.
    // See the reference below for the complete attribute list and ordering.
    // TODO: Asterinas currently reports only a subset of these attributes.
    // Reference: <https://elixir.bootlin.com/linux/v7.1/source/net/core/rtnetlink.c#L2050>.
    let mut attrs = Vec::with_capacity(7);
    attrs.extend([
        LinkAttr::Name(*iface.name()),
        LinkAttr::TxqLen(DEFAULT_TX_QUEUE_LEN),
        LinkAttr::Mtu(iface.mtu() as u32),
    ]);
    if let Some(master_idx) = bridge::master_index_of(iface) {
        attrs.push(LinkAttr::Master(master_idx));
    }

    let (link_addr, link_broadcast_addr) = match iface.ethernet_addr() {
        Some(ethernet_addr) => (ethernet_addr, EthernetAddress::BROADCAST),
        None => (UNSPECIFIED_LINK_ADDR, UNSPECIFIED_LINK_ADDR),
    };
    attrs.extend([
        LinkAttr::Address(link_addr),
        LinkAttr::Broadcast(link_broadcast_addr),
    ]);
    if bridge::is_bridge(iface) {
        attrs.push(LinkAttr::LinkInfo(encode_link_info_kind(b"bridge\0")));
    } else if veth::is_veth(iface) {
        attrs.push(LinkAttr::LinkInfo(encode_link_info_kind(b"veth\0")));
    }

    LinkSegment::new(header, link_message, attrs)
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn link_flag_update_honors_the_change_mask() {
        let old = InterfaceFlags::UP | InterfaceFlags::RUNNING;
        let new = updated_link_flags(old, InterfaceFlags::empty(), InterfaceFlags::UP);
        assert_eq!(new.bits(), InterfaceFlags::RUNNING.bits());
    }

    #[ktest]
    fn link_flag_update_with_empty_change_uses_administrative_bits() {
        let old = InterfaceFlags::BROADCAST;
        let new = updated_link_flags(old, InterfaceFlags::UP, InterfaceFlags::empty());
        assert_eq!(
            new.bits(),
            (InterfaceFlags::BROADCAST | InterfaceFlags::UP).bits()
        );
    }
}

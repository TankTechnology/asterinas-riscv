// SPDX-License-Identifier: MPL-2.0

//! IPv4 packet forwarding and stateful NAT (MASQUERADE) for container bridge networks.
//!
//! When `/proc/sys/net/ipv4/ip_forward` is enabled in the initial network namespace,
//! packets arriving on one interface destined for a non-local address are routed to
//! the egress interface. Traffic leaving a container bridge/veth toward an uplink
//! interface (such as `eth0`) is automatically source-NATed (MASQUERADE) for TCP,
//! UDP, and ICMP Echo, and matching replies are reverse-NATed back to the container.

use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};

use aster_bigtcp::{iface::InterfaceType, wire::Ipv4Address};
use aster_softirq::BottomHalfDisabled;

use super::{iface::Iface, net_ns::NetNamespace, route};
use crate::prelude::*;

const PROTO_ICMP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;

const MAX_NAT_ENTRIES: usize = 1024;
const NAT_PORT_MIN: u16 = 40000;
const NAT_PORT_MAX: u16 = 60000;

#[derive(Clone)]
struct NatEntry {
    proto: u8,
    orig_src_ip: Ipv4Address,
    orig_src_port: u16,
    remote_ip: Ipv4Address,
    remote_port: u16,
    nat_port: u16,
    in_iface: Weak<Iface>,
    last_used: u64,
}

static NAT_TABLE: SpinLock<Vec<NatEntry>, BottomHalfDisabled> = SpinLock::new(Vec::new());
static NEXT_NAT_PORT: AtomicU16 = AtomicU16::new(NAT_PORT_MIN);
static NAT_TICK: AtomicU64 = AtomicU64::new(1);

fn alloc_nat_port(table: &[NatEntry], proto: u8, remote_ip: Ipv4Address, remote_port: u16) -> u16 {
    for _ in 0..(NAT_PORT_MAX - NAT_PORT_MIN + 1) {
        let mut p = NEXT_NAT_PORT.fetch_add(1, Ordering::Relaxed);
        if p < NAT_PORT_MIN || p > NAT_PORT_MAX {
            NEXT_NAT_PORT.store(NAT_PORT_MIN + 1, Ordering::Relaxed);
            p = NAT_PORT_MIN;
        }
        let in_use = table.iter().any(|e| {
            e.proto == proto
                && e.remote_ip == remote_ip
                && e.remote_port == remote_port
                && e.nat_port == p
        });
        if !in_use {
            return p;
        }
    }
    NAT_PORT_MIN
}

fn rfc1071_checksum(chunks: &[&[u8]]) -> u16 {
    let mut sum: u32 = 0;
    for chunk in chunks {
        let mut i = 0;
        while i + 1 < chunk.len() {
            sum += u16::from_be_bytes([chunk[i], chunk[i + 1]]) as u32;
            i += 2;
        }
        if i < chunk.len() {
            sum += (chunk[i] as u32) << 8;
        }
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn update_ipv4_checksum(pkt: &mut [u8], ihl: usize) {
    pkt[10] = 0;
    pkt[11] = 0;
    let csum = rfc1071_checksum(&[&pkt[..ihl]]);
    let bytes = csum.to_be_bytes();
    pkt[10] = bytes[0];
    pkt[11] = bytes[1];
}

fn update_l4_checksum(pkt: &mut [u8], ihl: usize, proto: u8) {
    let payload = &mut pkt[ihl..];
    match proto {
        PROTO_TCP if payload.len() >= 20 => {
            payload[16] = 0;
            payload[17] = 0;
            let len_bytes = (payload.len() as u16).to_be_bytes();
            let pseudo = [
                pkt[12],
                pkt[13],
                pkt[14],
                pkt[15],
                pkt[16],
                pkt[17],
                pkt[18],
                pkt[19],
                0,
                proto,
                len_bytes[0],
                len_bytes[1],
            ];
            let csum = rfc1071_checksum(&[&pseudo, &pkt[ihl..]]);
            let bytes = csum.to_be_bytes();
            pkt[ihl + 16] = bytes[0];
            pkt[ihl + 17] = bytes[1];
        }
        PROTO_UDP if payload.len() >= 8 => {
            payload[6] = 0;
            payload[7] = 0;
            let len_bytes = (payload.len() as u16).to_be_bytes();
            let pseudo = [
                pkt[12],
                pkt[13],
                pkt[14],
                pkt[15],
                pkt[16],
                pkt[17],
                pkt[18],
                pkt[19],
                0,
                proto,
                len_bytes[0],
                len_bytes[1],
            ];
            let mut csum = rfc1071_checksum(&[&pseudo, &pkt[ihl..]]);
            if csum == 0 {
                csum = 0xffff;
            }
            let bytes = csum.to_be_bytes();
            pkt[ihl + 6] = bytes[0];
            pkt[ihl + 7] = bytes[1];
        }
        PROTO_ICMP if payload.len() >= 8 => {
            payload[2] = 0;
            payload[3] = 0;
            let csum = rfc1071_checksum(&[&pkt[ihl..]]);
            let bytes = csum.to_be_bytes();
            pkt[ihl + 2] = bytes[0];
            pkt[ihl + 3] = bytes[1];
        }
        _ => {}
    }
}

/// Handles IPv4 forwarding and stateful NAT (MASQUERADE) for incoming IPv4 packets.
///
/// Returns `true` if the packet was forwarded/consumed and must not be delivered locally.
pub(super) fn handle_ipv4_packet(in_iface_index: u32, is_local_dst: bool, raw: &[u8]) -> bool {
    let Some(net_ns) = NetNamespace::initial_if_ready() else {
        return false;
    };
    if !net_ns.ipv4_forward() {
        return false;
    }
    if raw.len() < 20 {
        return false;
    }
    let version = raw[0] >> 4;
    let ihl = ((raw[0] & 0x0f) as usize) * 4;
    let total_len = u16::from_be_bytes([raw[2], raw[3]]) as usize;
    if version != 4 || ihl < 20 || total_len < ihl || raw.len() < total_len {
        return false;
    }
    let raw = &raw[..total_len];
    let ttl = raw[8];
    let proto = raw[9];
    let src_ip = Ipv4Address::new(raw[12], raw[13], raw[14], raw[15]);
    let dst_ip = Ipv4Address::new(raw[16], raw[17], raw[18], raw[19]);

    // 1. Reverse NAT (DNAT) for replies returning to a host uplink IP.
    if is_local_dst {
        return try_reverse_nat(raw, ihl, ttl, proto, src_ip);
    }

    // 2. Forward non-local IPv4 packets across interfaces in the initial netns.
    if ttl <= 1 {
        return true;
    }
    let Some(route_snap) = route::lookup_ipv4_route(net_ns, dst_ip) else {
        return false;
    };
    let out_iface = route_snap.iface;
    if out_iface.index() == in_iface_index || out_iface.type_() == InterfaceType::LOOPBACK {
        return false;
    }
    let Some(in_iface) = net_ns.find_iface_by_index(in_iface_index) else {
        return false;
    };

    let mut pkt = raw.to_vec();
    pkt[8] = ttl - 1;

    // Apply MASQUERADE (SNAT) whenever we have an egress IPv4 address.
    if let Some(out_cidr) = out_iface.ipv4_cidr() {
        let out_ip = out_cidr.address();
        match proto {
            PROTO_TCP | PROTO_UDP if pkt.len() >= ihl + 8 => {
                let src_port = u16::from_be_bytes([pkt[ihl], pkt[ihl + 1]]);
                let dst_port = u16::from_be_bytes([pkt[ihl + 2], pkt[ihl + 3]]);
                let nat_port =
                    get_or_create_nat(proto, src_ip, src_port, dst_ip, dst_port, &in_iface);
                pkt[12..16].copy_from_slice(&out_ip.octets());
                pkt[ihl..ihl + 2].copy_from_slice(&nat_port.to_be_bytes());
                update_ipv4_checksum(&mut pkt, ihl);
                update_l4_checksum(&mut pkt, ihl, proto);
            }
            PROTO_ICMP if pkt.len() >= ihl + 8 && pkt[ihl] == 8 => {
                // ICMP Echo Request
                let icmp_id = u16::from_be_bytes([pkt[ihl + 4], pkt[ihl + 5]]);
                let nat_id = get_or_create_nat(PROTO_ICMP, src_ip, icmp_id, dst_ip, 0, &in_iface);
                pkt[12..16].copy_from_slice(&out_ip.octets());
                pkt[ihl + 4..ihl + 6].copy_from_slice(&nat_id.to_be_bytes());
                update_ipv4_checksum(&mut pkt, ihl);
                update_l4_checksum(&mut pkt, ihl, PROTO_ICMP);
            }
            _ => {
                update_ipv4_checksum(&mut pkt, ihl);
            }
        }
    } else {
        update_ipv4_checksum(&mut pkt, ihl);
    }

    let next_hop = route_snap.gateway.unwrap_or(dst_ip);
    out_iface.enqueue_raw_ipv4(next_hop, pkt);
    true
}

fn get_or_create_nat(
    proto: u8,
    orig_src_ip: Ipv4Address,
    orig_src_port: u16,
    remote_ip: Ipv4Address,
    remote_port: u16,
    in_iface: &Arc<Iface>,
) -> u16 {
    let tick = NAT_TICK.fetch_add(1, Ordering::Relaxed);
    let mut table = NAT_TABLE.lock();
    if let Some(entry) = table.iter_mut().find(|e| {
        e.proto == proto
            && e.orig_src_ip == orig_src_ip
            && e.orig_src_port == orig_src_port
            && e.remote_ip == remote_ip
            && e.remote_port == remote_port
    }) {
        entry.last_used = tick;
        entry.in_iface = Arc::downgrade(in_iface);
        return entry.nat_port;
    }

    if table.len() >= MAX_NAT_ENTRIES {
        if let Some((oldest_idx, _)) = table.iter().enumerate().min_by_key(|(_, e)| e.last_used) {
            table.swap_remove(oldest_idx);
        }
    }

    let nat_port = alloc_nat_port(&table, proto, remote_ip, remote_port);
    table.push(NatEntry {
        proto,
        orig_src_ip,
        orig_src_port,
        remote_ip,
        remote_port,
        nat_port,
        in_iface: Arc::downgrade(in_iface),
        last_used: tick,
    });
    nat_port
}

fn try_reverse_nat(raw: &[u8], ihl: usize, ttl: u8, proto: u8, src_ip: Ipv4Address) -> bool {
    let (remote_port, nat_port) = match proto {
        PROTO_TCP | PROTO_UDP if raw.len() >= ihl + 8 => (
            u16::from_be_bytes([raw[ihl], raw[ihl + 1]]),
            u16::from_be_bytes([raw[ihl + 2], raw[ihl + 3]]),
        ),
        PROTO_ICMP if raw.len() >= ihl + 8 && raw[ihl] == 0 => {
            // ICMP Echo Reply
            (0, u16::from_be_bytes([raw[ihl + 4], raw[ihl + 5]]))
        }
        _ => return false,
    };

    let matched = {
        let mut table = NAT_TABLE.lock();
        if table.is_empty() {
            return false;
        }
        let tick = NAT_TICK.fetch_add(1, Ordering::Relaxed);
        table.iter_mut().find_map(|e| {
            if e.proto == proto
                && e.remote_ip == src_ip
                && e.remote_port == remote_port
                && e.nat_port == nat_port
            {
                e.last_used = tick;
                Some((e.orig_src_ip, e.orig_src_port, e.in_iface.upgrade()))
            } else {
                None
            }
        })
    };

    let Some((orig_src_ip, orig_src_port, Some(in_iface))) = matched else {
        return false;
    };
    if ttl <= 1 {
        return true;
    }

    let mut pkt = raw.to_vec();
    pkt[8] = ttl - 1;
    pkt[16..20].copy_from_slice(&orig_src_ip.octets());
    match proto {
        PROTO_TCP | PROTO_UDP => {
            pkt[ihl + 2..ihl + 4].copy_from_slice(&orig_src_port.to_be_bytes());
        }
        PROTO_ICMP => {
            pkt[ihl + 4..ihl + 6].copy_from_slice(&orig_src_port.to_be_bytes());
        }
        _ => {}
    }
    update_ipv4_checksum(&mut pkt, ihl);
    update_l4_checksum(&mut pkt, ihl, proto);
    in_iface.enqueue_raw_ipv4(orig_src_ip, pkt);
    true
}

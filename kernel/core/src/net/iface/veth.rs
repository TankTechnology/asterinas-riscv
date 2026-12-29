// SPDX-License-Identifier: MPL-2.0

//! Virtual Ethernet (`veth`) device pairs for cross-namespace container networking.

use alloc::format;
use core::sync::atomic::{AtomicU64, Ordering};

use aster_bigtcp::{
    device::{
        AnyNetworkDevice, ChecksumCapabilities, DeviceCapabilities, Medium, NetError, WithDevice,
    },
    iface::{EtherIface, InterfaceFlags, InterfaceName, ScheduleNextPoll},
    packet::{FreshTxPacket, LinkLayer, RxPacket, TxPacket},
    wire::EthernetAddress,
};
use aster_softirq::BottomHalfDisabled;

use super::{
    Iface,
    bridge::{self, BridgePortBinding},
    init::SocketBindings,
    poll::spawn_poll_thread,
    sched::PollScheduler,
};
use crate::{events::IoEvents, net::net_ns::NetNamespace, prelude::*, process::signal::Pollee};

const VETH_MTU: usize = 1500;
const VETH_MAX_QUEUE_LEN: usize = 256;

static NEXT_VETH_ID: AtomicU64 = AtomicU64::new(1);

fn alloc_veth_mac() -> EthernetAddress {
    let id = NEXT_VETH_ID.fetch_add(1, Ordering::Relaxed);
    // Locally administered unicast MAC address (02:42:xx:xx:xx:xx).
    EthernetAddress([
        0x02,
        0x42,
        ((id >> 24) & 0xff) as u8,
        ((id >> 16) & 0xff) as u8,
        ((id >> 8) & 0xff) as u8,
        (id & 0xff) as u8,
    ])
}

pub(super) struct VethQueue {
    packets: SpinLock<VecDeque<RxPacket<LinkLayer>>, BottomHalfDisabled>,
    /// The interface that receives packets from this queue.
    receiver_iface: SpinLock<Option<Weak<Iface>>, BottomHalfDisabled>,
    /// Optional userspace pollee notified when packets are queued (for TUN/TAP).
    user_pollee: SpinLock<Option<Arc<Pollee>>, BottomHalfDisabled>,
    /// Optional master bridge intercepting frames arriving on this queue.
    bridge_master: SpinLock<Option<Arc<BridgePortBinding>>, BottomHalfDisabled>,
}

impl VethQueue {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            packets: SpinLock::new(VecDeque::new()),
            receiver_iface: SpinLock::new(None),
            user_pollee: SpinLock::new(None),
            bridge_master: SpinLock::new(None),
        })
    }

    pub(super) fn set_receiver(&self, iface: Weak<Iface>) {
        *self.receiver_iface.lock() = Some(iface);
    }

    pub(super) fn set_user_pollee(&self, pollee: Option<Arc<Pollee>>) {
        *self.user_pollee.lock() = pollee;
    }

    pub(super) fn clear_receiver(&self) {
        *self.receiver_iface.lock() = None;
        *self.user_pollee.lock() = None;
        *self.bridge_master.lock() = None;
        self.packets.lock().clear();
    }

    pub(super) fn set_bridge_master(&self, binding: Arc<BridgePortBinding>) {
        *self.bridge_master.lock() = Some(binding);
    }

    pub(super) fn clear_bridge_master(&self) -> Option<Arc<BridgePortBinding>> {
        self.bridge_master.lock().take()
    }

    pub(super) fn bridge_master(&self) -> Option<Arc<BridgePortBinding>> {
        self.bridge_master.lock().clone()
    }

    pub(super) fn push_and_wake(&self, packet: RxPacket<LinkLayer>) {
        if let Some(pollee) = self.user_pollee.lock().clone() {
            {
                let mut queue = self.packets.lock();
                if queue.len() >= VETH_MAX_QUEUE_LEN {
                    return;
                }
                queue.push_back(packet);
            }
            pollee.notify(IoEvents::IN);
            return;
        }

        let receiver = {
            let receiver = self.receiver_iface.lock().as_ref().and_then(Weak::upgrade);
            let Some(receiver) = receiver else {
                return;
            };
            if !receiver.flags().contains(InterfaceFlags::UP) {
                return;
            }
            if let Some(binding) = self.bridge_master.lock().clone() {
                drop(receiver);
                binding.bridge.ingress_from_port(binding.port_id, packet);
                return;
            }
            let mut queue = self.packets.lock();
            if queue.len() >= VETH_MAX_QUEUE_LEN {
                return;
            }
            queue.push_back(packet);
            receiver
        };
        receiver.sched_poll().schedule_next_poll(Some(0));
    }

    pub(super) fn can_receive(&self) -> bool {
        !self.packets.lock().is_empty()
    }

    pub(super) fn pop(&self) -> Result<RxPacket<LinkLayer>, NetError> {
        self.packets.lock().pop_front().ok_or(NetError::NotReady)
    }
}

#[derive(Debug)]
struct VethEndpoint {
    mac: EthernetAddress,
    tx_queue: Arc<VethQueue>,
    rx_queue: Arc<VethQueue>,
}

impl Debug for VethQueue {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VethQueue").finish()
    }
}

impl AnyNetworkDevice for VethEndpoint {
    fn mac_addr(&self) -> EthernetAddress {
        self.mac
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.max_transmission_unit = VETH_MTU;
        capabilities.medium = Medium::Ethernet;
        capabilities.checksum = ChecksumCapabilities::default();
        capabilities
    }

    fn can_receive(&self) -> bool {
        self.rx_queue.can_receive()
    }

    fn can_send(&self) -> bool {
        true
    }

    fn receive(&mut self) -> core::result::Result<RxPacket<LinkLayer>, NetError> {
        self.rx_queue.pop()
    }

    fn send(&mut self, packet: TxPacket<LinkLayer>) -> core::result::Result<(), NetError> {
        let rx_packet = match packet.to_rx_packet() {
            Some(rx) => rx,
            None => return Ok(()),
        };
        self.tx_queue.push_and_wake(rx_packet);
        Ok(())
    }

    fn alloc_tx_buffer(payload_len: usize) -> core::result::Result<FreshTxPacket, ostd::Error> {
        FreshTxPacket::alloc(payload_len)
    }

    fn free_processed_tx_buffers(&mut self) {}

    fn notify_poll_end(&mut self) {}
}

struct VethWrapper(Arc<SpinLock<VethEndpoint, BottomHalfDisabled>>);

impl WithDevice for VethWrapper {
    type Device = VethEndpoint;

    const RX_BUDGET: usize = 64;

    fn with<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut dyn AnyNetworkDevice) -> R,
    {
        let mut device = self.0.lock();
        f(&mut *device)
    }

    fn on_rx_exhausted() {}
}

struct VethRecord {
    iface: Weak<Iface>,
    net_ns: Weak<NetNamespace>,
    endpoint: Arc<SpinLock<VethEndpoint, BottomHalfDisabled>>,
    peer_endpoint: Weak<SpinLock<VethEndpoint, BottomHalfDisabled>>,
    mac: EthernetAddress,
}

static VETH_REGISTRY: Mutex<Vec<VethRecord>> = Mutex::new(Vec::new());

fn prune_dead_records(records: &mut Vec<VethRecord>) {
    records.retain(|rec| rec.iface.strong_count() > 0);
}

fn build_veth_iface(
    index: Option<u32>,
    endpoint: Arc<SpinLock<VethEndpoint, BottomHalfDisabled>>,
    mac: EthernetAddress,
    name: InterfaceName,
    bindings: Arc<SocketBindings>,
    flags: InterfaceFlags,
) -> Arc<Iface> {
    let rx_queue = endpoint.lock().rx_queue.clone();
    let iface = EtherIface::new_with_index(
        index,
        VethWrapper(endpoint),
        bindings,
        mac,
        None,
        None,
        &[],
        name,
        PollScheduler::new(),
        flags,
    ) as Arc<Iface>;
    rx_queue.set_receiver(Arc::downgrade(&iface));
    iface
}

fn default_veth_name(net_ns: &NetNamespace) -> InterfaceName {
    for n in 0u32..10000 {
        let candidate = format!("veth{}", n);
        let name = InterfaceName::from_str_truncated(&candidate);
        if net_ns.find_iface_by_name(name.as_cstr()).is_none() {
            return name;
        }
    }
    InterfaceName::from_str_truncated("veth")
}

/// Creates a connected `veth` interface pair.
///
/// The primary interface is registered in `primary_ns`, and the peer interface
/// is registered in `peer_ns`.
pub(crate) fn create_veth_pair(
    primary_ns: &Arc<NetNamespace>,
    primary_name: Option<InterfaceName>,
    peer_ns: &Arc<NetNamespace>,
    peer_name: Option<InterfaceName>,
) -> Result<(Arc<Iface>, Arc<Iface>)> {
    let name_a = primary_name.unwrap_or_else(|| default_veth_name(primary_ns));
    if primary_ns.find_iface_by_name(name_a.as_cstr()).is_some() {
        return Err(errno!(EEXIST, "the interface name already exists"));
    }

    let name_b = peer_name.unwrap_or_else(|| {
        if Arc::ptr_eq(primary_ns, peer_ns) {
            for n in 0u32..10000 {
                let candidate = format!("veth{}", n);
                let name = InterfaceName::from_str_truncated(&candidate);
                if name != name_a && peer_ns.find_iface_by_name(name.as_cstr()).is_none() {
                    return name;
                }
            }
            InterfaceName::from_str_truncated("veth1")
        } else {
            default_veth_name(peer_ns)
        }
    });
    if (Arc::ptr_eq(primary_ns, peer_ns) && name_a == name_b)
        || peer_ns.find_iface_by_name(name_b.as_cstr()).is_some()
    {
        return Err(errno!(EEXIST, "the peer interface name already exists"));
    }

    let q_a_to_b = VethQueue::new();
    let q_b_to_a = VethQueue::new();
    let mac_a = alloc_veth_mac();
    let mac_b = alloc_veth_mac();

    let ep_a = Arc::new(SpinLock::new(VethEndpoint {
        mac: mac_a,
        tx_queue: q_a_to_b.clone(),
        rx_queue: q_b_to_a.clone(),
    }));
    let ep_b = Arc::new(SpinLock::new(VethEndpoint {
        mac: mac_b,
        tx_queue: q_b_to_a,
        rx_queue: q_a_to_b,
    }));

    let base_flags = InterfaceFlags::BROADCAST | InterfaceFlags::MULTICAST;
    let iface_a = build_veth_iface(
        None,
        ep_a.clone(),
        mac_a,
        name_a,
        primary_ns.bindings().clone(),
        base_flags,
    );
    let iface_b = build_veth_iface(
        None,
        ep_b.clone(),
        mac_b,
        name_b,
        peer_ns.bindings().clone(),
        base_flags,
    );

    {
        let mut records = VETH_REGISTRY.lock();
        prune_dead_records(&mut records);
        records.push(VethRecord {
            iface: Arc::downgrade(&iface_a),
            net_ns: Arc::downgrade(primary_ns),
            endpoint: ep_a.clone(),
            peer_endpoint: Arc::downgrade(&ep_b),
            mac: mac_a,
        });
        records.push(VethRecord {
            iface: Arc::downgrade(&iface_b),
            net_ns: Arc::downgrade(peer_ns),
            endpoint: ep_b,
            peer_endpoint: Arc::downgrade(&ep_a),
            mac: mac_b,
        });
    }

    primary_ns.add_iface(iface_a.clone());
    spawn_poll_thread(iface_a.clone());
    peer_ns.add_iface(iface_b.clone());
    spawn_poll_thread(iface_b.clone());

    Ok((iface_a, iface_b))
}

/// Moves a `veth` interface from `src_ns` to `dst_ns` (or renames it within the same namespace).
pub(crate) fn move_veth_to_ns(
    src_ns: &Arc<NetNamespace>,
    iface: &Arc<Iface>,
    dst_ns: &Arc<NetNamespace>,
    new_name: Option<InterfaceName>,
) -> Result<Arc<Iface>> {
    let target_name = new_name.unwrap_or_else(|| *iface.name());
    let same_ns = Arc::ptr_eq(src_ns, dst_ns);
    if same_ns && target_name == *iface.name() {
        return Ok(iface.clone());
    }
    if dst_ns.find_iface_by_name(target_name.as_cstr()).is_some() {
        return Err(errno!(
            EEXIST,
            "an interface with the same name already exists in the target namespace"
        ));
    }

    let (endpoint, mac) = {
        let records = VETH_REGISTRY.lock();
        let rec = records
            .iter()
            .find(|rec| {
                rec.iface
                    .upgrade()
                    .is_some_and(|existing| Arc::ptr_eq(&existing, iface))
            })
            .ok_or_else(|| {
                errno!(
                    EINVAL,
                    "only veth interfaces can be moved between network namespaces"
                )
            })?;
        (rec.endpoint.clone(), rec.mac)
    };

    // Detach from any bridge and from source namespace.
    let _ = bridge::detach_port(iface);
    crate::net::route::remove_iface_routes(src_ns, iface);
    src_ns.remove_iface(iface.index());
    iface.sched_poll().stop();

    // Moving across network namespaces resets admin state to DOWN and allocates a fresh ifindex;
    // renaming within the same namespace preserves the existing ifindex and flags.
    let (preserved_index, new_flags) = if same_ns {
        (Some(iface.index()), iface.flags())
    } else {
        (None, InterfaceFlags::BROADCAST | InterfaceFlags::MULTICAST)
    };
    let new_iface = build_veth_iface(
        preserved_index,
        endpoint.clone(),
        mac,
        target_name,
        dst_ns.bindings().clone(),
        new_flags,
    );

    {
        let mut records = VETH_REGISTRY.lock();
        prune_dead_records(&mut records);
        if let Some(rec) = records
            .iter_mut()
            .find(|r| Arc::ptr_eq(&r.endpoint, &endpoint))
        {
            rec.iface = Arc::downgrade(&new_iface);
            rec.net_ns = Arc::downgrade(dst_ns);
        }
    }

    dst_ns.add_iface(new_iface.clone());
    spawn_poll_thread(new_iface.clone());
    sync_veth_carrier(&new_iface);

    Ok(new_iface)
}

/// Synchronizes `IFF_LOWER_UP | IFF_RUNNING` between a `veth` interface and its peer.
pub(crate) fn sync_veth_carrier(iface: &Arc<Iface>) {
    let peer_iface = {
        let records = VETH_REGISTRY.lock();
        let Some(rec) = records.iter().find(|r| {
            r.iface
                .upgrade()
                .is_some_and(|existing| Arc::ptr_eq(&existing, iface))
        }) else {
            return;
        };
        let Some(peer_ep) = rec.peer_endpoint.upgrade() else {
            return;
        };
        records
            .iter()
            .find(|r| Arc::ptr_eq(&r.endpoint, &peer_ep))
            .and_then(|r| r.iface.upgrade())
    };

    let Some(peer_iface) = peer_iface else {
        let mut flags = iface.flags();
        flags.remove(InterfaceFlags::LOWER_UP | InterfaceFlags::RUNNING);
        iface.set_flags(flags);
        return;
    };

    let both_up = iface.flags().contains(InterfaceFlags::UP)
        && peer_iface.flags().contains(InterfaceFlags::UP);

    for dev in [iface, &peer_iface] {
        let mut flags = dev.flags();
        flags.set(InterfaceFlags::LOWER_UP | InterfaceFlags::RUNNING, both_up);
        dev.set_flags(flags);
    }
}

/// Deletes a `veth` interface and its peer (even across namespaces).
pub(crate) fn delete_veth(net_ns: &NetNamespace, iface: &Arc<Iface>) -> Result<()> {
    let (self_ep, peer_info) = {
        let mut records = VETH_REGISTRY.lock();
        prune_dead_records(&mut records);
        let Some(pos) = records.iter().position(|r| {
            r.iface
                .upgrade()
                .is_some_and(|existing| Arc::ptr_eq(&existing, iface))
        }) else {
            return Err(errno!(EOPNOTSUPP, "only veth interfaces can be deleted"));
        };
        let rec = records.remove(pos);
        let peer_info = rec.peer_endpoint.upgrade().and_then(|peer_ep| {
            let peer_pos = records
                .iter()
                .position(|r| Arc::ptr_eq(&r.endpoint, &peer_ep))?;
            let peer_rec = records.remove(peer_pos);
            Some((
                peer_rec.endpoint,
                peer_rec.iface.upgrade(),
                peer_rec.net_ns.upgrade(),
            ))
        });
        (rec.endpoint, peer_info)
    };

    {
        let rx_queue = self_ep.lock().rx_queue.clone();
        bridge::detach_port_rx_queue(&rx_queue);
        rx_queue.clear_receiver();
    }
    crate::net::route::remove_iface_routes(net_ns, iface);
    net_ns.remove_iface(iface.index());
    iface.sched_poll().stop();

    if let Some((peer_ep, Some(peer_iface), Some(peer_ns))) = peer_info {
        {
            let rx_queue = peer_ep.lock().rx_queue.clone();
            bridge::detach_port_rx_queue(&rx_queue);
            rx_queue.clear_receiver();
        }
        crate::net::route::remove_iface_routes(&peer_ns, &peer_iface);
        peer_ns.remove_iface(peer_iface.index());
        peer_iface.sched_poll().stop();
    }

    Ok(())
}

/// Returns `true` if `iface` is a `veth` interface.
pub(crate) fn is_veth(iface: &Arc<Iface>) -> bool {
    let records = VETH_REGISTRY.lock();
    records.iter().any(|r| {
        r.iface
            .upgrade()
            .is_some_and(|existing| Arc::ptr_eq(&existing, iface))
    })
}

/// Returns `(rx_queue, tx_queue)` for a `veth` interface (used by `bridge` port attachment).
pub(super) fn veth_queues_for_iface(
    iface: &Arc<Iface>,
) -> Option<(Arc<VethQueue>, Arc<VethQueue>)> {
    let records = VETH_REGISTRY.lock();
    let rec = records.iter().find(|r| {
        r.iface
            .upgrade()
            .is_some_and(|existing| Arc::ptr_eq(&existing, iface))
    })?;
    let ep = rec.endpoint.lock();
    Some((ep.rx_queue.clone(), ep.tx_queue.clone()))
}

// SPDX-License-Identifier: MPL-2.0

//! Linux-compatible Layer-2 Ethernet bridge (`br0` / `docker0`) for multi-container networking.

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
    poll::spawn_poll_thread,
    sched::PollScheduler,
    veth::{self, VethQueue},
};
use crate::{net::net_ns::NetNamespace, prelude::*};

const BRIDGE_MTU: usize = 1500;
const BRIDGE_MAX_QUEUE_LEN: usize = 256;

static NEXT_BRIDGE_ID: AtomicU64 = AtomicU64::new(1);

fn alloc_bridge_mac() -> EthernetAddress {
    let id = NEXT_BRIDGE_ID.fetch_add(1, Ordering::Relaxed);
    // Locally administered unicast MAC address (02:42:b0:xx:xx:xx).
    EthernetAddress([
        0x02,
        0x42,
        0xb0,
        ((id >> 16) & 0xff) as u8,
        ((id >> 8) & 0xff) as u8,
        (id & 0xff) as u8,
    ])
}

/// Parses `(dst_mac, src_mac)` from an Ethernet frame.
fn parse_eth_addrs(packet: &RxPacket<LinkLayer>) -> Option<(EthernetAddress, EthernetAddress)> {
    if packet.len() < 14 {
        return None;
    }
    let mut hdr = [0u8; 12];
    let mut reader = packet.reader();
    let mut writer = VmWriter::from(hdr.as_mut_slice());
    reader.read(&mut writer);
    let dst = EthernetAddress([hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5]]);
    let src = EthernetAddress([hdr[6], hdr[7], hdr[8], hdr[9], hdr[10], hdr[11]]);
    Some((dst, src))
}

fn is_multicast_or_broadcast(mac: EthernetAddress) -> bool {
    mac.0[0] & 1 != 0
}

struct BridgePort {
    port_id: u64,
    port_iface: Weak<Iface>,
    /// Queue that delivers frames OUT of this port to its peer (e.g., container `veth1`).
    egress_queue: Arc<VethQueue>,
}

/// Internal L2 switching state for one bridge interface.
pub(super) struct BridgeState {
    mac: EthernetAddress,
    host_iface: SpinLock<Option<Weak<Iface>>, BottomHalfDisabled>,
    host_rx: SpinLock<VecDeque<RxPacket<LinkLayer>>, BottomHalfDisabled>,
    ports: SpinLock<Vec<BridgePort>, BottomHalfDisabled>,
    fdb: SpinLock<BTreeMap<EthernetAddress, u64>, BottomHalfDisabled>,
}

impl BridgeState {
    fn new(mac: EthernetAddress) -> Arc<Self> {
        Arc::new(Self {
            mac,
            host_iface: SpinLock::new(None),
            host_rx: SpinLock::new(VecDeque::new()),
            ports: SpinLock::new(Vec::new()),
            fdb: SpinLock::new(BTreeMap::new()),
        })
    }

    fn set_host_iface(&self, iface: Weak<Iface>) {
        *self.host_iface.lock() = Some(iface);
    }

    fn host_iface(&self) -> Option<Arc<Iface>> {
        self.host_iface.lock().as_ref().and_then(Weak::upgrade)
    }

    fn is_up(&self) -> bool {
        self.host_iface()
            .is_some_and(|iface| iface.flags().contains(InterfaceFlags::UP))
    }

    fn deliver_to_host(&self, packet: RxPacket<LinkLayer>) {
        let host = {
            let Some(host) = self.host_iface() else {
                return;
            };
            if !host.flags().contains(InterfaceFlags::UP) {
                return;
            }
            let mut rx = self.host_rx.lock();
            if rx.len() >= BRIDGE_MAX_QUEUE_LEN {
                return;
            }
            rx.push_back(packet);
            host
        };
        host.sched_poll().schedule_next_poll(Some(0));
    }

    /// Switches a frame arriving from a bridge port (`ingress_port_id`).
    pub(super) fn ingress_from_port(&self, ingress_port_id: u64, packet: RxPacket<LinkLayer>) {
        if !self.is_up() {
            return;
        }
        let Some((dst_mac, src_mac)) = parse_eth_addrs(&packet) else {
            return;
        };

        // Learn source MAC -> ingress port.
        if !is_multicast_or_broadcast(src_mac) {
            self.fdb.lock().insert(src_mac, ingress_port_id);
        }

        // Unicast destined directly for the bridge host interface.
        if dst_mac == self.mac {
            self.deliver_to_host(packet);
            return;
        }

        // Unicast to a learned port.
        if !is_multicast_or_broadcast(dst_mac) {
            let learned_port = self.fdb.lock().get(&dst_mac).copied();
            if let Some(target_port_id) = learned_port {
                if target_port_id == ingress_port_id {
                    return;
                }
                let target_queue = self.ports.lock().iter().find_map(|p| {
                    if p.port_id == target_port_id
                        && p.port_iface
                            .upgrade()
                            .is_some_and(|i| i.flags().contains(InterfaceFlags::UP))
                    {
                        Some(p.egress_queue.clone())
                    } else {
                        None
                    }
                });
                if let Some(queue) = target_queue {
                    queue.push_and_wake(packet);
                    return;
                }
            }
        }

        // Broadcast, multicast, or unknown unicast: flood to host + all other UP ports.
        let targets: Vec<Arc<VethQueue>> = {
            let mut ports = self.ports.lock();
            ports.retain(|p| p.port_iface.strong_count() > 0);
            ports
                .iter()
                .filter(|p| {
                    p.port_id != ingress_port_id
                        && p.port_iface
                            .upgrade()
                            .is_some_and(|i| i.flags().contains(InterfaceFlags::UP))
                })
                .map(|p| p.egress_queue.clone())
                .collect()
        };

        for queue in targets {
            if let Ok(cloned) = packet.clone() {
                queue.push_and_wake(cloned);
            }
        }
        self.deliver_to_host(packet);
    }

    /// Switches a frame transmitted by the host IP stack on the bridge interface itself.
    fn egress_from_host(&self, packet: RxPacket<LinkLayer>) {
        if !self.is_up() {
            return;
        }
        let Some((dst_mac, _src_mac)) = parse_eth_addrs(&packet) else {
            return;
        };

        if !is_multicast_or_broadcast(dst_mac) {
            let learned_port = self.fdb.lock().get(&dst_mac).copied();
            if let Some(target_port_id) = learned_port {
                let target_queue = self.ports.lock().iter().find_map(|p| {
                    if p.port_id == target_port_id
                        && p.port_iface
                            .upgrade()
                            .is_some_and(|i| i.flags().contains(InterfaceFlags::UP))
                    {
                        Some(p.egress_queue.clone())
                    } else {
                        None
                    }
                });
                if let Some(queue) = target_queue {
                    queue.push_and_wake(packet);
                    return;
                }
            }
        }

        let targets: Vec<Arc<VethQueue>> = {
            let mut ports = self.ports.lock();
            ports.retain(|p| p.port_iface.strong_count() > 0);
            ports
                .iter()
                .filter(|p| {
                    p.port_iface
                        .upgrade()
                        .is_some_and(|i| i.flags().contains(InterfaceFlags::UP))
                })
                .map(|p| p.egress_queue.clone())
                .collect()
        };

        let last_idx = targets.len().saturating_sub(1);
        for (idx, queue) in targets.into_iter().enumerate() {
            if idx == last_idx {
                queue.push_and_wake(packet);
                return;
            }
            if let Ok(cloned) = packet.clone() {
                queue.push_and_wake(cloned);
            }
        }
    }

    fn detach_port_by_id(&self, port_id: u64) {
        self.ports.lock().retain(|p| p.port_id != port_id);
        let removed_macs: Vec<EthernetAddress> = {
            let mut fdb = self.fdb.lock();
            let macs: Vec<_> = fdb
                .iter()
                .filter_map(|(&mac, &pid)| (pid == port_id).then_some(mac))
                .collect();
            fdb.retain(|_, &mut pid| pid != port_id);
            macs
        };
        if let Some(host) = self.host_iface() {
            for mac in removed_macs {
                host.remove_arp_by_mac(mac);
            }
        }
    }
}

/// Binding stored on a `veth` interface's RX queue while it is enslaved to a bridge.
pub(super) struct BridgePortBinding {
    pub(super) bridge: Arc<BridgeState>,
    pub(super) port_id: u64,
}

struct BridgeHostDevice {
    state: Arc<BridgeState>,
}

impl Debug for BridgeHostDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BridgeHostDevice")
            .field("mac", &self.state.mac)
            .finish()
    }
}

impl AnyNetworkDevice for BridgeHostDevice {
    fn mac_addr(&self) -> EthernetAddress {
        self.state.mac
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.max_transmission_unit = BRIDGE_MTU;
        capabilities.medium = Medium::Ethernet;
        capabilities.checksum = ChecksumCapabilities::default();
        capabilities
    }

    fn can_receive(&self) -> bool {
        !self.state.host_rx.lock().is_empty()
    }

    fn can_send(&self) -> bool {
        true
    }

    fn receive(&mut self) -> core::result::Result<RxPacket<LinkLayer>, NetError> {
        self.state
            .host_rx
            .lock()
            .pop_front()
            .ok_or(NetError::NotReady)
    }

    fn send(&mut self, packet: TxPacket<LinkLayer>) -> core::result::Result<(), NetError> {
        let Some(rx_packet) = packet.to_rx_packet() else {
            return Ok(());
        };
        self.state.egress_from_host(rx_packet);
        Ok(())
    }

    fn alloc_tx_buffer(payload_len: usize) -> core::result::Result<FreshTxPacket, ostd::Error> {
        FreshTxPacket::alloc(payload_len)
    }

    fn free_processed_tx_buffers(&mut self) {}

    fn notify_poll_end(&mut self) {}
}

struct BridgeWrapper(SpinLock<BridgeHostDevice, BottomHalfDisabled>);

impl WithDevice for BridgeWrapper {
    type Device = BridgeHostDevice;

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

struct BridgeRecord {
    iface: Weak<Iface>,
    state: Arc<BridgeState>,
}

static BRIDGE_REGISTRY: Mutex<Vec<BridgeRecord>> = Mutex::new(Vec::new());
static NEXT_PORT_ID: AtomicU64 = AtomicU64::new(1);

fn prune_dead_bridges(records: &mut Vec<BridgeRecord>) {
    records.retain(|rec| rec.iface.strong_count() > 0);
}

fn default_bridge_name(net_ns: &NetNamespace) -> InterfaceName {
    for n in 0u32..10000 {
        let candidate = format!("br{}", n);
        let name = InterfaceName::from_str_truncated(&candidate);
        if net_ns.find_iface_by_name(name.as_cstr()).is_none() {
            return name;
        }
    }
    InterfaceName::from_str_truncated("br0")
}

/// Creates a new L2 bridge interface in `net_ns`.
pub(crate) fn create_bridge(
    net_ns: &Arc<NetNamespace>,
    name: Option<InterfaceName>,
) -> Result<Arc<Iface>> {
    let name = name.unwrap_or_else(|| default_bridge_name(net_ns));
    if net_ns.find_iface_by_name(name.as_cstr()).is_some() {
        return Err(errno!(EEXIST, "the bridge interface name already exists"));
    }

    let mac = alloc_bridge_mac();
    let state = BridgeState::new(mac);
    let device = BridgeHostDevice {
        state: state.clone(),
    };
    let flags = InterfaceFlags::BROADCAST | InterfaceFlags::MULTICAST;
    let iface = EtherIface::new(
        BridgeWrapper(SpinLock::new(device)),
        net_ns.bindings().clone(),
        mac,
        None,
        None,
        &[],
        name,
        PollScheduler::new(),
        flags,
    ) as Arc<Iface>;

    state.set_host_iface(Arc::downgrade(&iface));

    {
        let mut records = BRIDGE_REGISTRY.lock();
        prune_dead_bridges(&mut records);
        records.push(BridgeRecord {
            iface: Arc::downgrade(&iface),
            state,
        });
    }

    net_ns.add_iface(iface.clone());
    spawn_poll_thread(iface.clone());
    Ok(iface)
}

/// Attaches a `veth` interface as a port of a bridge interface.
pub(crate) fn attach_port(bridge_iface: &Arc<Iface>, port_iface: &Arc<Iface>) -> Result<()> {
    let bridge_state = {
        let mut records = BRIDGE_REGISTRY.lock();
        prune_dead_bridges(&mut records);
        records
            .iter()
            .find(|r| {
                r.iface
                    .upgrade()
                    .is_some_and(|existing| Arc::ptr_eq(&existing, bridge_iface))
            })
            .map(|r| r.state.clone())
            .ok_or_else(|| errno!(EINVAL, "master device is not a bridge"))?
    };

    // Detach from any previous bridge first.
    let _ = detach_port(port_iface);

    let (rx_queue, tx_queue) = veth::veth_queues_for_iface(port_iface)
        .or_else(|| super::tun::tun_queues_for_iface(port_iface))
        .ok_or_else(|| {
            errno!(
                EOPNOTSUPP,
                "only veth and tap interfaces can currently be attached to a bridge"
            )
        })?;

    let port_id = NEXT_PORT_ID.fetch_add(1, Ordering::Relaxed);
    bridge_state.ports.lock().push(BridgePort {
        port_id,
        port_iface: Arc::downgrade(port_iface),
        egress_queue: tx_queue,
    });
    rx_queue.set_bridge_master(Arc::new(BridgePortBinding {
        bridge: bridge_state,
        port_id,
    }));

    sync_bridge_carrier(bridge_iface);
    Ok(())
}

/// Detaches a port interface from its master bridge (if any).
pub(crate) fn detach_port(port_iface: &Arc<Iface>) -> Result<()> {
    let Some((rx_queue, _)) = veth::veth_queues_for_iface(port_iface)
        .or_else(|| super::tun::tun_queues_for_iface(port_iface))
    else {
        return Ok(());
    };
    detach_port_rx_queue(&rx_queue);
    Ok(())
}

/// Detaches a port's RX queue from its master bridge (if any).
pub(super) fn detach_port_rx_queue(rx_queue: &VethQueue) {
    if let Some(binding) = rx_queue.clear_bridge_master() {
        binding.bridge.detach_port_by_id(binding.port_id);
        if let Some(bridge_iface) = binding.bridge.host_iface() {
            sync_bridge_carrier(&bridge_iface);
        }
    }
}

/// Returns the interface index of the bridge that `iface` is enslaved to, if any.
pub(crate) fn master_index_of(iface: &Arc<Iface>) -> Option<u32> {
    let (rx_queue, _) = veth::veth_queues_for_iface(iface)
        .or_else(|| super::tun::tun_queues_for_iface(iface))?;
    let binding = rx_queue.bridge_master()?;
    binding.bridge.host_iface().map(|b| b.index())
}

/// Returns `true` if `iface` is a Linux-style software bridge.
pub(crate) fn is_bridge(iface: &Arc<Iface>) -> bool {
    let records = BRIDGE_REGISTRY.lock();
    records.iter().any(|r| {
        r.iface
            .upgrade()
            .is_some_and(|existing| Arc::ptr_eq(&existing, iface))
    })
}

/// Synchronizes `LOWER_UP | RUNNING` on a bridge interface based on its admin state.
pub(crate) fn sync_bridge_carrier(iface: &Arc<Iface>) {
    if !is_bridge(iface) {
        return;
    }

    let mut flags = iface.flags();
    let up = flags.contains(InterfaceFlags::UP);
    flags.set(InterfaceFlags::LOWER_UP | InterfaceFlags::RUNNING, up);
    iface.set_flags(flags);
}

/// Deletes a bridge interface and detaches all of its enslaved ports.
pub(crate) fn delete_bridge(net_ns: &NetNamespace, iface: &Arc<Iface>) -> Result<()> {
    let state = {
        let mut records = BRIDGE_REGISTRY.lock();
        prune_dead_bridges(&mut records);
        let Some(pos) = records.iter().position(|r| {
            r.iface
                .upgrade()
                .is_some_and(|existing| Arc::ptr_eq(&existing, iface))
        }) else {
            return Err(errno!(EOPNOTSUPP, "interface is not a bridge"));
        };
        records.remove(pos).state
    };

    let attached_ports: Vec<Arc<Iface>> = {
        let mut ports = state.ports.lock();
        ports
            .drain(..)
            .filter_map(|p| p.port_iface.upgrade())
            .collect()
    };
    for port in attached_ports {
        let _ = detach_port(&port);
    }

    *state.host_iface.lock() = None;
    state.host_rx.lock().clear();
    crate::net::route::remove_iface_routes(net_ns, iface);
    net_ns.remove_iface(iface.index());
    iface.sched_poll().stop();
    Ok(())
}

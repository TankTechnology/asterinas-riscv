// SPDX-License-Identifier: MPL-2.0

//! Linux-compatible TUN (L3) and TAP (L2) virtual network interfaces.
//!
//! Each TUN/TAP interface pairs a kernel-side network interface (`IpIface` for TUN,
//! `EtherIface` for TAP) with a pair of packet queues:
//! - `from_user`: frames written by userspace to `/dev/net/tun` and injected into
//!   the kernel IP stack (or switched into a master bridge when enslaved).
//! - `to_user`: frames transmitted by the kernel IP stack (or switched out from a
//!   master bridge) and read by userspace from `/dev/net/tun`.

use alloc::format;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use aster_bigtcp::{
    device::{
        AnyNetworkDevice, ChecksumCapabilities, DeviceCapabilities, Medium, NetError, WithDevice,
    },
    iface::{EtherIface, InterfaceFlags, InterfaceName, InterfaceType, IpIface},
    packet::{FreshTxPacket, LinkLayer, RxPacket, TxPacket},
    wire::EthernetAddress,
};
use aster_softirq::BottomHalfDisabled;

use super::{Iface, bridge, poll::spawn_poll_thread, sched::PollScheduler, veth::VethQueue};
use crate::{net::net_ns::NetNamespace, prelude::*, process::signal::Pollee};

const TUN_MTU: usize = 1500;
const TUN_ETH_HEADER_LEN: usize = 14;
const TUN_MAX_FRAME_LEN: usize = TUN_MTU + TUN_ETH_HEADER_LEN + 64;

static NEXT_TAP_MAC_ID: AtomicU64 = AtomicU64::new(1);

fn alloc_tap_mac() -> EthernetAddress {
    let id = NEXT_TAP_MAC_ID.fetch_add(1, Ordering::Relaxed);
    EthernetAddress([
        0x02,
        0x54,
        0x55,
        ((id >> 16) & 0xff) as u8,
        ((id >> 8) & 0xff) as u8,
        (id & 0xff) as u8,
    ])
}

fn copy_bytes_to_rx_packet(bytes: &[u8]) -> Result<RxPacket<LinkLayer>> {
    if bytes.is_empty() || bytes.len() > TUN_MAX_FRAME_LEN {
        return Err(errno!(EINVAL, "invalid TUN/TAP packet length"));
    }
    let fresh = FreshTxPacket::<LinkLayer>::alloc(bytes.len())
        .map_err(|_| errno!(ENOMEM, "failed to allocate TUN/TAP packet"))?;
    let mut builder = fresh.to_builder_at_layer::<LinkLayer>();
    builder.append_writer().write(&mut VmReader::from(bytes));
    builder.commit(bytes.len());
    builder
        .build()
        .to_rx_packet()
        .ok_or_else(|| errno!(ENOMEM, "failed to convert TUN/TAP packet"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TunMode {
    Tun,
    Tap,
}

#[derive(Debug)]
struct TunEndpoint {
    mode: TunMode,
    mac: EthernetAddress,
    from_user: Arc<VethQueue>,
    to_user: Arc<VethQueue>,
}

impl AnyNetworkDevice for TunEndpoint {
    fn mac_addr(&self) -> EthernetAddress {
        self.mac
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = match self.mode {
            TunMode::Tap => Medium::Ethernet,
            TunMode::Tun => Medium::Ip,
        };
        caps.max_transmission_unit = TUN_MTU;
        caps.checksum = ChecksumCapabilities::default();
        caps
    }

    fn can_receive(&self) -> bool {
        self.from_user.can_receive()
    }

    fn can_send(&self) -> bool {
        true
    }

    fn receive(&mut self) -> core::result::Result<RxPacket<LinkLayer>, NetError> {
        self.from_user.pop()
    }

    fn send(&mut self, packet: TxPacket<LinkLayer>) -> core::result::Result<(), NetError> {
        let Some(rx) = packet.to_rx_packet() else {
            return Ok(());
        };
        self.to_user.push_and_wake(rx);
        Ok(())
    }

    fn alloc_tx_buffer(payload_len: usize) -> core::result::Result<FreshTxPacket, ostd::Error> {
        FreshTxPacket::alloc(payload_len)
    }

    fn free_processed_tx_buffers(&mut self) {}

    fn notify_poll_end(&mut self) {}
}

struct TunWrapper(Arc<SpinLock<TunEndpoint, BottomHalfDisabled>>);

impl WithDevice for TunWrapper {
    type Device = TunEndpoint;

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

/// Live handle shared between a `/dev/net/tun` open file and the TUN/TAP registry.
pub(crate) struct TunDevice {
    mode: TunMode,
    iface: Arc<Iface>,
    net_ns: Arc<NetNamespace>,
    from_user: Arc<VethQueue>,
    to_user: Arc<VethQueue>,
    persist: AtomicBool,
    attached: AtomicBool,
}

impl TunDevice {
    pub(crate) fn mode(&self) -> TunMode {
        self.mode
    }

    pub(crate) fn name(&self) -> InterfaceName {
        *self.iface.name()
    }

    pub(crate) fn mac_addr(&self) -> Option<EthernetAddress> {
        self.iface.ethernet_addr()
    }

    pub(crate) fn set_persist(&self, persist: bool) {
        self.persist.store(persist, Ordering::Relaxed);
    }

    pub(crate) fn can_read(&self) -> bool {
        self.to_user.can_receive()
    }

    pub(crate) fn try_read_packet(&self) -> Option<Vec<u8>> {
        let pkt = self.to_user.pop().ok()?;
        let len = pkt.len();
        let mut buf = vec![0u8; len];
        let mut writer = VmWriter::from(buf.as_mut_slice());
        pkt.reader().read(&mut writer);
        Some(buf)
    }

    pub(crate) fn inject_packet(&self, bytes: &[u8]) -> Result<()> {
        let pkt = copy_bytes_to_rx_packet(bytes)?;
        self.from_user.push_and_wake(pkt);
        Ok(())
    }
}

struct TunRecord {
    dev: Arc<TunDevice>,
}

static TUN_REGISTRY: SpinLock<Vec<TunRecord>, BottomHalfDisabled> = SpinLock::new(Vec::new());

fn default_tun_name(net_ns: &NetNamespace, mode: TunMode) -> InterfaceName {
    let prefix = match mode {
        TunMode::Tun => "tun",
        TunMode::Tap => "tap",
    };
    for n in 0u32..10000 {
        let candidate = format!("{}{}", prefix, n);
        let name = InterfaceName::from_str_truncated(&candidate);
        if net_ns.find_iface_by_name(name.as_cstr()).is_none() {
            return name;
        }
    }
    InterfaceName::from_str_truncated(prefix)
}

/// Creates a new TUN/TAP interface or attaches to an existing persistent one.
pub(crate) fn create_or_attach(
    net_ns: &Arc<NetNamespace>,
    requested_name: Option<InterfaceName>,
    mode: TunMode,
    pollee: Arc<Pollee>,
) -> Result<Arc<TunDevice>> {
    if let Some(req_name) = requested_name {
        let existing = {
            let records = TUN_REGISTRY.lock();
            records
                .iter()
                .find(|r| Arc::ptr_eq(&r.dev.net_ns, net_ns) && *r.dev.iface.name() == req_name)
                .map(|r| r.dev.clone())
        };
        if let Some(dev) = existing {
            if dev.mode != mode {
                return Err(errno!(
                    EINVAL,
                    "TUN/TAP mode mismatch on existing interface"
                ));
            }
            if dev
                .attached
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(errno!(EBUSY, "TUN/TAP interface is already attached"));
            }
            dev.to_user.set_user_pollee(Some(pollee));
            sync_tun_carrier(&dev.iface);
            return Ok(dev);
        }

        if net_ns.find_iface_by_name(req_name.as_cstr()).is_some() {
            return Err(errno!(
                EINVAL,
                "interface exists and is not a TUN/TAP device"
            ));
        }
    }

    let name = requested_name.unwrap_or_else(|| default_tun_name(net_ns, mode));
    let from_user = VethQueue::new();
    let to_user = VethQueue::new();
    to_user.set_user_pollee(Some(pollee));
    let mac = alloc_tap_mac();

    let ep = Arc::new(SpinLock::new(TunEndpoint {
        mode,
        mac,
        from_user: from_user.clone(),
        to_user: to_user.clone(),
    }));

    let iface: Arc<Iface> = match mode {
        TunMode::Tap => {
            let flags = InterfaceFlags::BROADCAST | InterfaceFlags::MULTICAST;
            EtherIface::new(
                TunWrapper(ep),
                net_ns.bindings().clone(),
                mac,
                None,
                None,
                &[],
                name,
                PollScheduler::new(),
                flags,
            ) as Arc<Iface>
        }
        TunMode::Tun => {
            let flags = InterfaceFlags::POINTOPOINT | InterfaceFlags::MULTICAST;
            IpIface::new_optional(
                TunWrapper(ep),
                net_ns.bindings().clone(),
                None,
                None,
                name,
                PollScheduler::new(),
                InterfaceType::NONE,
                flags,
            ) as Arc<Iface>
        }
    };

    from_user.set_receiver(Arc::downgrade(&iface));

    let dev = Arc::new(TunDevice {
        mode,
        iface: iface.clone(),
        net_ns: net_ns.clone(),
        from_user,
        to_user,
        persist: AtomicBool::new(false),
        attached: AtomicBool::new(true),
    });

    TUN_REGISTRY.lock().push(TunRecord { dev: dev.clone() });
    net_ns.add_iface(iface.clone());
    spawn_poll_thread(iface);
    Ok(dev)
}

/// Detaches a `/dev/net/tun` file handle from its [`TunDevice`].
///
/// Non-persistent interfaces are automatically destroyed when detached.
pub(crate) fn detach(dev: &Arc<TunDevice>) {
    dev.to_user.set_user_pollee(None);
    dev.attached.store(false, Ordering::Release);

    if dev.persist.load(Ordering::Acquire) {
        sync_tun_carrier(&dev.iface);
        return;
    }

    let _ = delete_tun(&dev.net_ns, &dev.iface);
}

/// Synchronizes `LOWER_UP | RUNNING` on a TUN/TAP interface based on admin UP and attachment.
pub(crate) fn sync_tun_carrier(iface: &Arc<Iface>) {
    let attached = {
        let records = TUN_REGISTRY.lock();
        let Some(rec) = records.iter().find(|r| Arc::ptr_eq(&r.dev.iface, iface)) else {
            return;
        };
        rec.dev.attached.load(Ordering::Acquire)
    };

    let mut flags = iface.flags();
    let carrier = flags.contains(InterfaceFlags::UP) && attached;
    flags.set(InterfaceFlags::LOWER_UP | InterfaceFlags::RUNNING, carrier);
    iface.set_flags(flags);
}

/// Deletes a TUN/TAP interface and detaches it from any master bridge.
pub(crate) fn delete_tun(net_ns: &NetNamespace, iface: &Arc<Iface>) -> Result<()> {
    let dev = {
        let mut records = TUN_REGISTRY.lock();
        let Some(pos) = records
            .iter()
            .position(|r| Arc::ptr_eq(&r.dev.iface, iface))
        else {
            return Err(errno!(EOPNOTSUPP, "interface is not a TUN/TAP device"));
        };
        records.remove(pos).dev
    };

    bridge::detach_port_rx_queue(&dev.from_user);
    dev.from_user.clear_receiver();
    dev.to_user.clear_receiver();
    crate::net::route::remove_iface_routes(net_ns, iface);
    net_ns.remove_iface(iface.index());
    iface.sched_poll().stop();
    Ok(())
}

/// Returns `(rx_queue, egress_queue)` for a TAP interface (used by `bridge` port attachment).
pub(super) fn tun_queues_for_iface(iface: &Arc<Iface>) -> Option<(Arc<VethQueue>, Arc<VethQueue>)> {
    let records = TUN_REGISTRY.lock();
    let rec = records
        .iter()
        .find(|r| Arc::ptr_eq(&r.dev.iface, iface) && r.dev.mode == TunMode::Tap)?;
    Some((rec.dev.from_user.clone(), rec.dev.to_user.clone()))
}

// SPDX-License-Identifier: MPL-2.0

use alloc::format;
use core::{net::Ipv4Addr, slice::Iter, str::FromStr};

use aster_bigtcp::{
    device::{AnyNetworkDevice, Loopback, WithDevice},
    iface::{EtherIface, InterfaceFlags, InterfaceName, InterfaceType, IpIface},
    packet::FreshTxPacket,
    wire::{EthernetAddress, Ipv4Address, Ipv4Cidr, Ipv6Address, Ipv6Cidr},
};
use aster_softirq::BottomHalfDisabled;
use spin::Once;

use super::{Iface, poll::poll_ifaces};
use crate::{net::iface::sched::PollScheduler, prelude::*};

static IFACES: Once<Vec<Arc<Iface>>> = Once::new();
static INIT_BINDINGS: Once<Arc<SocketBindings>> = Once::new();
static NETWORK_PROFILES: Once<Vec<BootNetworkProfile>> = Once::new();
static NEIGHBOR_PROFILES: Once<Vec<BootNeighborProfile>> = Once::new();

aster_cmdline::define_repeatable_kv_param!("asterinas.net", NETWORK_PROFILES);
aster_cmdline::define_repeatable_kv_param!("asterinas.neighbor", NEIGHBOR_PROFILES);

pub(crate) fn iter_all_ifaces() -> Iter<'static, Arc<Iface>> {
    IFACES.get().unwrap().iter()
}

const VIRTIO_DEVICE_NAME: &str = aster_virtio::device::network::DEVICE_NAME;

#[derive(Clone, Debug, Eq, PartialEq)]
struct BootNetworkProfile {
    device_key: String,
    address: Ipv4Cidr,
    gateway: Option<Ipv4Address>,
}

impl BootNetworkProfile {
    fn device_key(&self) -> &str {
        &self.device_key
    }

    const fn address(&self) -> Ipv4Cidr {
        self.address
    }

    const fn gateway(&self) -> Option<Ipv4Address> {
        self.gateway
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BootProfileError {
    DuplicateDevice,
    InvalidValue,
    UnknownDevice,
}

impl FromStr for BootNetworkProfile {
    type Err = BootProfileError;

    fn from_str(value: &str) -> core::result::Result<Self, Self::Err> {
        let mut fields = value.split(',');
        let key = fields.next().ok_or(BootProfileError::InvalidValue)?;
        let cidr = fields.next().ok_or(BootProfileError::InvalidValue)?;
        let gateway = fields.next();
        if fields.next().is_some() || !is_valid_device_key(key) {
            return Err(BootProfileError::InvalidValue);
        }

        let (address, mask) = cidr.split_once('/').ok_or(BootProfileError::InvalidValue)?;
        if mask.contains('/') {
            return Err(BootProfileError::InvalidValue);
        }
        let address = parse_unicast_ipv4(address)?;
        let address = match mask.parse::<u8>() {
            Ok(prefix) if prefix <= 32 => Ipv4Cidr::new(address, prefix),
            _ => {
                // Megrez firmware passes its IPv4 netmask in dotted form.
                let netmask = mask
                    .parse::<Ipv4Addr>()
                    .map_err(|_| BootProfileError::InvalidValue)?;
                let [a, b, c, d] = netmask.octets();
                Ipv4Cidr::from_netmask(address, Ipv4Address::new(a, b, c, d))
                    .map_err(|_| BootProfileError::InvalidValue)?
            }
        };
        let gateway = gateway.map(parse_unicast_ipv4).transpose()?;
        if (address.prefix_len() < 31
            && (address.network().address() == address.address()
                || address.broadcast() == Some(address.address())))
            || gateway.is_some_and(|gateway| {
                !address.contains_addr(&gateway)
                    || gateway == address.address()
                    || gateway == address.network().address()
                    || address.broadcast() == Some(gateway)
            })
        {
            return Err(BootProfileError::InvalidValue);
        }

        Ok(Self {
            device_key: key.into(),
            address,
            gateway,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct BootNeighborProfile {
    device_key: String,
    address: Ipv4Address,
    hardware_address: [u8; 6],
}

impl BootNeighborProfile {
    fn device_key(&self) -> &str {
        &self.device_key
    }

    const fn address(&self) -> Ipv4Address {
        self.address
    }

    const fn hardware_address(&self) -> [u8; 6] {
        self.hardware_address
    }
}

impl FromStr for BootNeighborProfile {
    type Err = BootProfileError;

    fn from_str(value: &str) -> core::result::Result<Self, Self::Err> {
        let mut fields = value.split(',');
        let device_key = fields.next().ok_or(BootProfileError::InvalidValue)?;
        let address = fields.next().ok_or(BootProfileError::InvalidValue)?;
        let hardware_address = fields.next().ok_or(BootProfileError::InvalidValue)?;
        if fields.next().is_some() || !is_valid_device_key(device_key) {
            return Err(BootProfileError::InvalidValue);
        }

        Ok(Self {
            device_key: device_key.into(),
            address: parse_unicast_ipv4(address)?,
            hardware_address: parse_unicast_ethernet(hardware_address)?,
        })
    }
}

fn is_valid_device_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn parse_unicast_ipv4(value: &str) -> core::result::Result<Ipv4Address, BootProfileError> {
    let address = value
        .parse::<Ipv4Addr>()
        .map_err(|_| BootProfileError::InvalidValue)?;
    if address.is_unspecified() || address.is_multicast() || address.is_broadcast() {
        return Err(BootProfileError::InvalidValue);
    }
    let [a, b, c, d] = address.octets();
    Ok(Ipv4Address::new(a, b, c, d))
}

fn parse_unicast_ethernet(value: &str) -> core::result::Result<[u8; 6], BootProfileError> {
    let mut fields = value.split(':');
    let mut bytes = [0; 6];
    for byte in &mut bytes {
        let field = fields.next().ok_or(BootProfileError::InvalidValue)?;
        if field.len() != 2 {
            return Err(BootProfileError::InvalidValue);
        }
        *byte = u8::from_str_radix(field, 16).map_err(|_| BootProfileError::InvalidValue)?;
    }
    if fields.next().is_some() || bytes == [0; 6] || bytes[0] & 1 != 0 {
        return Err(BootProfileError::InvalidValue);
    }
    Ok(bytes)
}

fn validate_profiles(
    profiles: &[BootNetworkProfile],
    device_keys: &[&str],
) -> core::result::Result<(), BootProfileError> {
    for (index, profile) in profiles.iter().enumerate() {
        if !device_keys.contains(&profile.device_key()) {
            return Err(BootProfileError::UnknownDevice);
        }
        if profiles[..index]
            .iter()
            .any(|other| other.device_key == profile.device_key)
        {
            return Err(BootProfileError::DuplicateDevice);
        }
    }
    Ok(())
}

fn validate_neighbors(
    neighbors: &[BootNeighborProfile],
    profiles: &[BootNetworkProfile],
    device_keys: &[&str],
) -> core::result::Result<(), BootProfileError> {
    for (index, neighbor) in neighbors.iter().enumerate() {
        if !device_keys.contains(&neighbor.device_key()) {
            return Err(BootProfileError::UnknownDevice);
        }
        if neighbors[..index].iter().any(|other| {
            other.device_key == neighbor.device_key && other.address == neighbor.address
        }) {
            return Err(BootProfileError::DuplicateDevice);
        }
        let profile = profiles
            .iter()
            .find(|profile| profile.device_key() == neighbor.device_key())
            .ok_or(BootProfileError::InvalidValue)?;
        let address = profile.address();
        if !address.contains_addr(&neighbor.address())
            || neighbor.address() == address.address()
            || neighbor.address() == address.network().address()
            || address.broadcast() == Some(neighbor.address())
        {
            return Err(BootProfileError::InvalidValue);
        }
    }
    Ok(())
}

pub(crate) fn init() {
    IFACES.call_once(|| {
        let devices = aster_network::all_devices_with_link();
        let profiles = NETWORK_PROFILES.get().map(Vec::as_slice).unwrap_or(&[]);
        let device_keys: Vec<&str> = devices.iter().map(|(key, _, _)| key.as_str()).collect();
        let profiles = match validate_profiles(profiles, &device_keys) {
            Ok(()) => profiles,
            Err(error) => {
                warn!("ignoring invalid asterinas.net profiles: {:?}", error);
                &[]
            }
        };
        let neighbors = NEIGHBOR_PROFILES.get().map(Vec::as_slice).unwrap_or(&[]);
        let neighbors = match validate_neighbors(neighbors, profiles, &device_keys) {
            Ok(()) => neighbors,
            Err(error) => {
                warn!("ignoring invalid asterinas.neighbor profiles: {:?}", error);
                &[]
            }
        };

        let mut ifaces = Vec::with_capacity(devices.len() + 1);

        // Keep loopback first so physical interface indexes are deterministic.
        let bindings = INIT_BINDINGS
            .call_once(aster_bigtcp::iface::SocketBindings::new)
            .clone();
        ifaces.push(new_loopback(bindings.clone(), true));

        for (index, (key, is_link_up, device)) in devices.into_iter().enumerate() {
            let profile = profiles
                .iter()
                .find(|profile| profile.device_key() == key.as_str());
            let static_neighbors: Vec<_> = neighbors
                .iter()
                .filter(|neighbor| neighbor.device_key() == key.as_str())
                .map(|neighbor| {
                    (
                        neighbor.address(),
                        EthernetAddress(neighbor.hardware_address()),
                    )
                })
                .collect();

            let iface = new_ethernet(
                bindings.clone(),
                &key,
                is_link_up,
                device,
                index,
                profile,
                &static_neighbors,
            );
            let recv_iface = iface.clone();
            aster_network::register_recv_callback(&key, move || {
                super::poll::poll_iface(recv_iface.as_ref())
            });
            let send_iface = iface.clone();
            aster_network::register_send_callback(&key, move || {
                super::poll::poll_iface(send_iface.as_ref())
            });
            ifaces.push(iface);
        }

        ifaces
    });

    poll_ifaces();
}

pub(in crate::net) type SocketBindings = aster_bigtcp::iface::SocketBindings<super::ext::BigtcpExt>;

pub(in crate::net) fn init_bindings() -> Arc<SocketBindings> {
    INIT_BINDINGS
        .call_once(aster_bigtcp::iface::SocketBindings::new)
        .clone()
}

pub(in crate::net) fn new_ns_loopback(bindings: Arc<SocketBindings>) -> Arc<Iface> {
    new_loopback(bindings, false)
}

fn new_loopback(bindings: Arc<SocketBindings>, up: bool) -> Arc<Iface> {
    const LOOPBACK_ADDRESS: Ipv4Address = Ipv4Address::new(127, 0, 0, 1);
    const LOOPBACK_ADDRESS_PREFIX_LEN: u8 = 8;
    const LOOPBACK_IPV6_ADDRESS: Ipv6Address = Ipv6Address::new(0, 0, 0, 0, 0, 0, 0, 1);
    const LOOPBACK_IPV6_PREFIX_LEN: u8 = 128;

    struct Wrapper(Mutex<Loopback>);

    impl WithDevice for Wrapper {
        type Device = Loopback;

        const RX_BUDGET: usize = usize::MAX;

        fn with<F, R>(&self, f: F) -> R
        where
            F: FnOnce(&mut dyn AnyNetworkDevice) -> R,
        {
            let mut device = self.0.lock();
            f(&mut *device)
        }

        fn on_rx_exhausted() {
            debug_assert!(
                false,
                "this should never be reached because `RX_BUDGET` is `usize::MAX`"
            );
        }
    }

    let mut flags = InterfaceFlags::LOOPBACK;
    if up {
        flags |= InterfaceFlags::UP | InterfaceFlags::RUNNING | InterfaceFlags::LOWER_UP;
    }

    IpIface::new(
        Wrapper(Mutex::new(Loopback::new())),
        bindings,
        Ipv4Cidr::new(LOOPBACK_ADDRESS, LOOPBACK_ADDRESS_PREFIX_LEN),
        Some(Ipv6Cidr::new(
            LOOPBACK_IPV6_ADDRESS,
            LOOPBACK_IPV6_PREFIX_LEN,
        )),
        InterfaceName::from_str_truncated("lo"),
        PollScheduler::new(),
        InterfaceType::LOOPBACK,
        flags,
    ) as Arc<Iface>
}

fn new_ethernet(
    bindings: Arc<SocketBindings>,
    key: &str,
    is_link_up: bool,
    device: Arc<SpinLock<dyn AnyNetworkDevice, BottomHalfDisabled>>,
    index: usize,
    profile: Option<&BootNetworkProfile>,
    static_neighbors: &[(Ipv4Address, EthernetAddress)],
) -> Arc<Iface> {
    const VIRTIO_ADDRESS: Ipv4Address = Ipv4Address::new(10, 0, 2, 15);
    const VIRTIO_ADDRESS_PREFIX_LEN: u8 = 24;
    const VIRTIO_GATEWAY: Ipv4Address = Ipv4Address::new(10, 0, 2, 2);

    let ether_addr = device.lock().mac_addr();
    let is_virtio = key == VIRTIO_DEVICE_NAME;

    struct Wrapper {
        device: Arc<SpinLock<dyn AnyNetworkDevice, BottomHalfDisabled>>,
        is_virtio: bool,
    }

    impl WithDevice for Wrapper {
        type Device = Loopback;

        fn alloc_tx_buffer(
            &self,
            payload_len: usize,
        ) -> core::result::Result<FreshTxPacket, ostd::Error> {
            if self.is_virtio {
                <aster_virtio::device::network::device::NetworkDevice as AnyNetworkDevice>::alloc_tx_buffer(payload_len)
            } else {
                FreshTxPacket::alloc(payload_len)
            }
        }

        const RX_BUDGET: usize = 32;

        fn with<F, R>(&self, f: F) -> R
        where
            F: FnOnce(&mut dyn AnyNetworkDevice) -> R,
        {
            let mut device = self.device.lock();
            f(&mut *device)
        }

        fn on_rx_exhausted() {
            aster_network::raise_receive_softirq();
        }
    }

    let mut flags = InterfaceFlags::UP | InterfaceFlags::BROADCAST | InterfaceFlags::MULTICAST;
    if is_link_up {
        flags |= InterfaceFlags::RUNNING | InterfaceFlags::LOWER_UP;
    }

    let (ip_cidr, gateway) = match profile {
        Some(profile) => (Some(profile.address()), profile.gateway()),
        None if is_virtio => (
            Some(Ipv4Cidr::new(VIRTIO_ADDRESS, VIRTIO_ADDRESS_PREFIX_LEN)),
            Some(VIRTIO_GATEWAY),
        ),
        None => (None, None),
    };

    let name = format!("eth{}", index);

    EtherIface::new(
        Wrapper { device, is_virtio },
        bindings,
        ether_addr,
        ip_cidr,
        gateway,
        static_neighbors,
        InterfaceName::from_str_truncated(&name),
        PollScheduler::new(),
        flags,
    )
}

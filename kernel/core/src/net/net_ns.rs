// SPDX-License-Identifier: MPL-2.0

//! Network namespaces.
//!
//! A network namespace gives its member processes an isolated view of network
//! interfaces. The initial namespace sees the loopback interface plus any
//! real devices (e.g., virtio-net); a namespace created with
//! `clone(CLONE_NEWNET)` or `unshare(CLONE_NEWNET)` contains only a fresh
//! loopback interface, initially down (as in Linux), which can be brought up
//! from inside the namespace.
//!
//! IP socket bind/connect, interface ioctls, and netlink route requests use the
//! socket's namespace, captured at creation. Netlink port tables and multicast
//! groups are also per namespace. Packet polling of real devices stays global.

use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use spin::Once;

use super::iface::{self, Iface, SocketBindings};
use crate::{
    fs::pseudofs::{NsCommonOps, NsType, StashedDentry},
    prelude::*,
    process::{UserNamespace, posix_thread::AsPosixThread},
};

static INIT: Once<Arc<NetNamespace>> = Once::new();

/// A network namespace.
pub(crate) struct NetNamespace {
    /// The network interfaces visible in this namespace.
    ifaces: RwLock<Vec<Arc<Iface>>>,
    loopback: Arc<Iface>,
    bindings: Arc<SocketBindings>,
    default_ipv4_tag: AtomicI32,
    loopback_ipv4_tag: AtomicI32,
    ipv4_forward: AtomicBool,
    routes: Once<super::route::RoutingTables>,
    pub(in crate::net) unix_abstract_names: Arc<super::socket::unix::AbstractNameTable>,
    pub(in crate::net) netlink_sockets: super::socket::netlink::NetlinkSocketTable,
    /// The user namespace that owns this network namespace.
    owner: Arc<UserNamespace>,
    stashed_dentry: StashedDentry,
}

impl NetNamespace {
    /// Returns the IPv4 interface-tag default for newly created interfaces.
    pub(crate) fn default_ipv4_tag(&self) -> i32 {
        self.default_ipv4_tag.load(Ordering::Relaxed)
    }

    /// Updates the IPv4 interface-tag default in this network namespace.
    pub(crate) fn set_default_ipv4_tag(&self, value: i32) {
        self.default_ipv4_tag.store(value, Ordering::Relaxed);
    }

    /// Returns the loopback IPv4 tag in this network namespace.
    pub(crate) fn loopback_ipv4_tag(&self) -> i32 {
        self.loopback_ipv4_tag.load(Ordering::Relaxed)
    }

    /// Updates the loopback IPv4 tag in this network namespace.
    pub(crate) fn set_loopback_ipv4_tag(&self, value: i32) {
        self.loopback_ipv4_tag.store(value, Ordering::Relaxed);
    }

    /// Returns whether IPv4 packet forwarding is enabled in this network namespace.
    pub(crate) fn ipv4_forward(&self) -> bool {
        self.ipv4_forward.load(Ordering::Relaxed)
    }

    /// Enables or disables IPv4 packet forwarding in this network namespace.
    pub(crate) fn set_ipv4_forward(&self, enabled: bool) {
        self.ipv4_forward.store(enabled, Ordering::Relaxed);
        if INIT
            .get()
            .is_some_and(|init| core::ptr::eq(self, init.as_ref()))
        {
            aster_bigtcp::iface::set_ipv4_forward_enabled(enabled);
        }
    }

    /// Returns a reference to the singleton initial network namespace.
    pub(crate) fn get_init_singleton() -> &'static Arc<NetNamespace> {
        INIT.call_once(|| {
            let init_ifaces: Vec<Arc<Iface>> = iface::iter_all_ifaces().cloned().collect();
            let loopback = init_ifaces[0].clone();
            Arc::new(Self {
                ifaces: RwLock::new(init_ifaces),
                loopback,
                bindings: iface::init_bindings(),
                owner: UserNamespace::get_init_singleton().clone(),
                stashed_dentry: StashedDentry::new(),
                routes: Once::new(),
                default_ipv4_tag: AtomicI32::new(0),
                loopback_ipv4_tag: AtomicI32::new(0),
                ipv4_forward: AtomicBool::new(false),
                unix_abstract_names: Arc::new(super::socket::unix::AbstractNameTable::new()),
                netlink_sockets: super::socket::netlink::NetlinkSocketTable::new(),
            })
        })
    }

    pub(in crate::net) fn initial_if_ready() -> Option<&'static Arc<Self>> {
        INIT.get()
    }

    /// Creates a private loopback with independent address and port bindings.
    pub(crate) fn new_child(owner: Arc<UserNamespace>) -> Arc<Self> {
        let bindings = aster_bigtcp::iface::SocketBindings::new();
        let loopback = iface::new_ns_loopback(bindings.clone());
        iface::spawn_poll_thread(loopback.clone());

        Arc::new(Self {
            ifaces: RwLock::new(vec![loopback.clone()]),
            loopback,
            bindings,
            owner,
            stashed_dentry: StashedDentry::new(),
            routes: Once::new(),
            default_ipv4_tag: AtomicI32::new(0),
            loopback_ipv4_tag: AtomicI32::new(0),
            ipv4_forward: AtomicBool::new(false),
            unix_abstract_names: Arc::new(super::socket::unix::AbstractNameTable::new()),
            netlink_sockets: super::socket::netlink::NetlinkSocketTable::new(),
        })
    }

    pub(super) fn routes(&self) -> &super::route::RoutingTables {
        self.routes.call_once(|| {
            let ifaces = self.ifaces();
            super::route::RoutingTables::new(&ifaces)
        })
    }

    pub(crate) fn ifaces(&self) -> Vec<Arc<Iface>> {
        self.ifaces.read().clone()
    }

    pub(in crate::net) fn bindings(&self) -> &Arc<SocketBindings> {
        &self.bindings
    }

    pub(in crate::net) fn add_iface(&self, iface: Arc<Iface>) {
        self.ifaces.write().push(iface);
    }

    pub(in crate::net) fn remove_iface(&self, index: u32) -> Option<Arc<Iface>> {
        let mut ifaces = self.ifaces.write();
        let pos = ifaces.iter().position(|iface| iface.index() == index)?;
        Some(ifaces.remove(pos))
    }

    pub(in crate::net) fn find_iface_by_index(&self, index: u32) -> Option<Arc<Iface>> {
        self.ifaces
            .read()
            .iter()
            .find(|iface| iface.index() == index)
            .cloned()
    }

    pub(in crate::net) fn find_iface_by_name(&self, name: &CStr) -> Option<Arc<Iface>> {
        self.ifaces
            .read()
            .iter()
            .find(|iface| iface.name().as_cstr() == name)
            .cloned()
    }

    pub(crate) fn owner(&self) -> &Arc<UserNamespace> {
        &self.owner
    }

    /// Returns the loopback interface of this namespace.
    pub(crate) fn loopback(&self) -> &Arc<Iface> {
        &self.loopback
    }
}

/// Returns the network namespace of the current thread.
///
/// Falls back to the initial network namespace for kernel threads without a
/// POSIX context.
pub(crate) fn current_net_ns() -> Arc<NetNamespace> {
    let current_thread = current_thread!();
    let Some(posix_thread) = current_thread.as_posix_thread() else {
        return NetNamespace::get_init_singleton().clone();
    };

    let proxy = posix_thread.ns_proxy().lock();
    proxy.as_ref().map_or_else(
        || NetNamespace::get_init_singleton().clone(),
        |proxy| proxy.net_ns().clone(),
    )
}

impl Drop for NetNamespace {
    fn drop(&mut self) {
        // The initial namespace is static; each child owns its loopback and veth poll threads.
        for iface in self.ifaces.get_mut().iter() {
            iface.sched_poll().stop();
        }
    }
}

impl NsCommonOps for NetNamespace {
    const TYPE: NsType = NsType::Net;

    fn owner_user_ns(&self) -> Option<&Arc<UserNamespace>> {
        Some(&self.owner)
    }

    fn parent(&self) -> Result<&Arc<Self>> {
        return Err(errno!(
            EINVAL,
            "a network namespace does not have a parent namespace"
        ));
    }

    fn stashed_dentry(&self) -> &StashedDentry {
        &self.stashed_dentry
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;
    use crate::thread::Thread;

    #[ktest]
    fn child_netns_releases_loopback_after_tcp_close() {
        use aster_bigtcp::{
            iface::{BindPortConfig, InterfaceFlags},
            socket::RawTcpOption,
            wire::{IpEndpoint, Ipv4Address},
        };

        use crate::{
            net::{
                iface::{TcpConnection, TcpListener},
                socket::ip::StreamObserver,
            },
            process::signal::Pollee,
        };

        crate::time::clocks::init_for_ktest();
        let owner = UserNamespace::get_init_singleton();
        let net_ns = NetNamespace::new_child(owner.clone());
        let sibling = NetNamespace::new_child(owner.clone());
        let iface = net_ns.loopback();
        assert_eq!(iface.index(), 1);
        assert_eq!(sibling.loopback().index(), 1);
        assert!(!Arc::ptr_eq(iface, sibling.loopback()));
        drop(sibling);

        iface.set_flags(iface.flags() | InterfaceFlags::UP | InterfaceFlags::RUNNING);
        let server = IpEndpoint::new(Ipv4Address::LOCALHOST.into(), 30000);
        let client = IpEndpoint::new(Ipv4Address::LOCALHOST.into(), 30001);
        let observer = || StreamObserver::new(Pollee::new());
        let options = RawTcpOption {
            keep_alive: None,
            is_nagle_enabled: false,
        };
        let listener_port = iface.bind_tcp(BindPortConfig::new(server, false)).unwrap();
        let listener = TcpListener::new_listen(listener_port, 1, &options, observer())
            .map_err(|(_, error)| error)
            .unwrap();
        let client_port = iface.bind_tcp(BindPortConfig::new(client, false)).unwrap();
        let connection = TcpConnection::new_connect(client_port, server, &options, observer())
            .map_err(|(_, error)| error)
            .unwrap();

        for _ in 0..100 {
            iface.poll();
            if listener.can_accept() {
                break;
            }
            Thread::yield_now();
        }
        let (peer, _) = listener
            .accept()
            .expect("loopback handshake did not complete");
        peer.init_observer(observer());
        connection.close();
        iface.poll();
        peer.close();
        iface.poll();
        listener.close();
        drop((connection, peer, listener));

        let released = Arc::downgrade(iface);
        drop(net_ns);
        for _ in 0..1000 {
            if released.strong_count() == 0 {
                break;
            }
            Thread::yield_now();
        }
        assert!(
            released.upgrade().is_none(),
            "TCP state retained the retired loopback"
        );
    }

    #[ktest]
    fn child_netns_poll_thread_releases_loopback() {
        crate::time::clocks::init_for_ktest();
        let net_ns = NetNamespace::new_child(UserNamespace::get_init_singleton().clone());
        let loopback = Arc::downgrade(net_ns.loopback());
        drop(net_ns);

        for _ in 0..1000 {
            if loopback.strong_count() == 0 {
                break;
            }
            Thread::yield_now();
        }

        assert!(loopback.upgrade().is_none(), "loopback interface leaked");
    }
}

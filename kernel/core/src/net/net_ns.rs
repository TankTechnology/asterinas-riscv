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

use core::sync::atomic::{AtomicI32, Ordering};

use spin::Once;

use super::iface::{self, Iface};
use crate::{
    fs::pseudofs::{NsCommonOps, NsType, StashedDentry},
    prelude::*,
    process::{UserNamespace, posix_thread::AsPosixThread},
};

static INIT: Once<Arc<NetNamespace>> = Once::new();

/// A network namespace.
pub(crate) struct NetNamespace {
    /// The network interfaces visible in this namespace.
    ifaces: Vec<Arc<Iface>>,
    default_ipv4_tag: AtomicI32,
    loopback_ipv4_tag: AtomicI32,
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

    /// Returns a reference to the singleton initial network namespace.
    pub(crate) fn get_init_singleton() -> &'static Arc<NetNamespace> {
        INIT.call_once(|| {
            Arc::new(Self {
                ifaces: iface::iter_all_ifaces().cloned().collect(),
                owner: UserNamespace::get_init_singleton().clone(),
                stashed_dentry: StashedDentry::new(),
                routes: Once::new(),
                default_ipv4_tag: AtomicI32::new(0),
                loopback_ipv4_tag: AtomicI32::new(0),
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
        let loopback = iface::new_ns_loopback();
        iface::spawn_poll_thread(loopback.clone());

        Arc::new(Self {
            ifaces: vec![loopback],
            owner,
            stashed_dentry: StashedDentry::new(),
            routes: Once::new(),
            default_ipv4_tag: AtomicI32::new(0),
            loopback_ipv4_tag: AtomicI32::new(0),
            unix_abstract_names: Arc::new(super::socket::unix::AbstractNameTable::new()),
            netlink_sockets: super::socket::netlink::NetlinkSocketTable::new(),
        })
    }

    pub(super) fn routes(&self) -> &super::route::RoutingTables {
        self.routes
            .call_once(|| super::route::RoutingTables::new(&self.ifaces))
    }

    pub(crate) fn ifaces(&self) -> &[Arc<Iface>] {
        &self.ifaces
    }

    pub(crate) fn owner(&self) -> &Arc<UserNamespace> {
        &self.owner
    }

    /// Returns the loopback interface of this namespace.
    pub(crate) fn loopback(&self) -> &Arc<Iface> {
        &self.ifaces[0]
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
        // The initial namespace is static; each child owns its loopback poll thread.
        self.loopback().sched_poll().stop();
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

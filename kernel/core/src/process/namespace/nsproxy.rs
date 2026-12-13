// SPDX-License-Identifier: MPL-2.0

use spin::Once;

use crate::{
    fs::{cgroupfs::CgroupNamespace, vfs::path::MountNamespace},
    ipc::IpcNamespace,
    net::{net_ns::NetNamespace, uts_ns::UtsNamespace},
    prelude::*,
    process::{
        CloneFlags, PidNamespace, Process, UserNamespace, credentials::capabilities::CapSet,
        posix_thread::PosixThread,
    },
    security::lsm::hooks as lsm_hooks,
    time::namespace::TimeNamespace,
};

/// A struct that acts as a per-thread proxy to give access to most namespaces.
///
/// Each `PosixThread` owns an instance of `NsProxy`
/// and keeps a local copy in `ThreadLocal` for fast access.
/// `NsProxy` contains all types of namespaces except
/// 1. The user namespace, which is included in the `Process` struct.
/// 2. The active PID namespace, which is fixed on `Process`. This proxy holds
///    the PID namespace that future children will enter.
pub(crate) struct NsProxy {
    cgroup_ns: Arc<CgroupNamespace>,
    ipc_ns: Arc<IpcNamespace>,
    mnt_ns: Arc<MountNamespace>,
    net_ns: Arc<NetNamespace>,
    pid_ns_for_children: Arc<PidNamespace>,
    time_ns: Arc<TimeNamespace>,
    time_ns_for_children: Arc<TimeNamespace>,
    uts_ns: Arc<UtsNamespace>,
}

impl NsProxy {
    /// Returns a reference to the singleton initial `NsProxy`.
    pub(in crate::process) fn get_init_singleton() -> &'static Arc<Self> {
        static INIT: Once<Arc<NsProxy>> = Once::new();
        INIT.call_once(|| {
            Arc::new(NsProxy {
                cgroup_ns: CgroupNamespace::get_init_singleton().clone(),
                ipc_ns: IpcNamespace::get_init_singleton().clone(),
                mnt_ns: MountNamespace::get_init_singleton().clone(),
                net_ns: NetNamespace::get_init_singleton().clone(),
                pid_ns_for_children: PidNamespace::get_init_singleton().clone(),
                time_ns: TimeNamespace::initial().clone(),
                time_ns_for_children: TimeNamespace::initial().clone(),
                uts_ns: UtsNamespace::get_init_singleton().clone(),
            })
        })
    }

    /// Creates a new `NsProxy` by cloning from an existing `NsProxy`.
    ///
    /// If no namespaces need to be cloned, this method simply clones `self` and returns.
    /// Otherwise, a new `NsProxy` will be created
    /// by selectively cloning fields from the proxy and newly created namespaces.
    /// A new time namespace is staged for children. Only processes with a new
    /// address space enter it, at fork or exec.
    pub(in crate::process) fn new_clone(
        self: &Arc<Self>,
        user_ns: &Arc<UserNamespace>,
        process: &Process,
        posix_thread: &PosixThread,
        clone_flags: CloneFlags,
    ) -> Result<Arc<Self>> {
        let clone_ns_flags = (clone_flags & CloneFlags::CLONE_NS_FLAGS) - CloneFlags::CLONE_NEWUSER;

        // Fast path: If there are no new namespaces to clone,
        // we can directly clone the proxy and return.
        if clone_ns_flags.is_empty() {
            return Ok(self.clone());
        }

        // Slow path: One or more namespaces need to be cloned,
        // so a new `NsProxy` must be created.

        check_unsupported_ns_flags(clone_ns_flags)?;

        let mut builder = NsProxyBuilder::new(self);

        if clone_ns_flags.contains(CloneFlags::CLONE_NEWCGROUP) {
            let current_cgroup = process.cgroup().get().as_deref().map(Arc::clone);
            let new_cgroup_ns =
                CgroupNamespace::new_clone(current_cgroup, user_ns.clone(), posix_thread)?;
            builder.cgroup_ns(new_cgroup_ns);
        }

        if clone_ns_flags.contains(CloneFlags::CLONE_NEWIPC) {
            let new_ipc_ns = self.ipc_ns.new_clone(user_ns.clone(), posix_thread)?;
            builder.ipc_ns(new_ipc_ns);
        }

        if clone_ns_flags.contains(CloneFlags::CLONE_NEWNS) {
            let new_mnt_ns = self.mnt_ns.new_clone(user_ns.clone(), posix_thread)?;
            builder.mnt_ns(new_mnt_ns);
        }

        if clone_ns_flags.contains(CloneFlags::CLONE_NEWPID) {
            if !Arc::ptr_eq(process.pid_ns(), &self.pid_ns_for_children) {
                return Err(errno!(
                    EINVAL,
                    "the active and future PID namespaces differ"
                ));
            }
            lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                user_ns,
                posix_thread,
                CapSet::SYS_ADMIN,
            ))?;
            builder.pid_ns_for_children(
                self.pid_ns_for_children
                    .new_child(user_ns.clone(), posix_thread.credentials().euid())?,
            );
        }

        if clone_ns_flags.contains(CloneFlags::CLONE_NEWNET) {
            lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                user_ns,
                posix_thread,
                CapSet::SYS_ADMIN,
            ))?;
            builder.net_ns(NetNamespace::new_child(user_ns.clone()));
        }

        if clone_ns_flags.contains(CloneFlags::CLONE_NEWUTS) {
            let new_uts_ns = self.uts_ns.new_clone(user_ns.clone(), posix_thread)?;
            builder.uts_ns(new_uts_ns);
        }

        if clone_ns_flags.contains(CloneFlags::CLONE_NEWTIME) {
            lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                user_ns,
                posix_thread,
                CapSet::SYS_ADMIN,
            ))?;
            builder.time_ns_for_children =
                Some(TimeNamespace::new(user_ns.clone(), self.time_ns.offsets()));
        }

        Ok(Arc::new(builder.build()))
    }

    /// Returns the associated cgroup namespace.
    pub(crate) fn cgroup_ns(&self) -> &Arc<CgroupNamespace> {
        &self.cgroup_ns
    }

    /// Returns the associated IPC namespace.
    pub(crate) fn ipc_ns(&self) -> &Arc<IpcNamespace> {
        &self.ipc_ns
    }

    /// Returns the associated mount namespace.
    pub(crate) fn mnt_ns(&self) -> &Arc<MountNamespace> {
        &self.mnt_ns
    }

    /// Returns the network namespace used when this thread creates a socket.
    pub(crate) fn net_ns(&self) -> &Arc<NetNamespace> {
        &self.net_ns
    }

    /// The PID namespace used when this thread creates a process.
    pub(crate) fn pid_ns_for_children(&self) -> &Arc<PidNamespace> {
        &self.pid_ns_for_children
    }

    pub(crate) fn time_ns(&self) -> &Arc<TimeNamespace> {
        &self.time_ns
    }

    pub(crate) fn time_ns_for_children(&self) -> &Arc<TimeNamespace> {
        &self.time_ns_for_children
    }

    /// Select the child namespace only after the caller has a private VMAR.
    pub(crate) fn for_new_vm(self: &Arc<Self>) -> Arc<Self> {
        if Arc::ptr_eq(&self.time_ns, &self.time_ns_for_children) {
            return self.clone();
        }
        let mut builder = NsProxyBuilder::new(self);
        builder.time_ns(self.time_ns_for_children.clone());
        Arc::new(builder.build())
    }

    /// Returns the associated UTS namespace.
    pub(crate) fn uts_ns(&self) -> &Arc<UtsNamespace> {
        &self.uts_ns
    }
}

/// A builder for creating a new `NsProxy` by selectively cloning namespaces
/// from an existing one.
pub(crate) struct NsProxyBuilder<'a> {
    old_proxy: &'a NsProxy,

    // Fields for new namespaces.
    cgroup_ns: Option<Arc<CgroupNamespace>>,
    ipc_ns: Option<Arc<IpcNamespace>>,
    mnt_ns: Option<Arc<MountNamespace>>,
    net_ns: Option<Arc<NetNamespace>>,
    pid_ns_for_children: Option<Arc<PidNamespace>>,
    time_ns: Option<Arc<TimeNamespace>>,
    time_ns_for_children: Option<Arc<TimeNamespace>>,
    uts_ns: Option<Arc<UtsNamespace>>,
}

impl<'a> NsProxyBuilder<'a> {
    /// Creates a builder based on an existing `NsProxy`.
    pub(crate) fn new(old_proxy: &'a NsProxy) -> Self {
        Self {
            old_proxy,
            cgroup_ns: None,
            ipc_ns: None,
            mnt_ns: None,
            net_ns: None,
            pid_ns_for_children: None,
            time_ns: None,
            time_ns_for_children: None,
            uts_ns: None,
        }
    }

    /// Sets the new cgroup namespace for the context being built.
    pub(crate) fn cgroup_ns(&mut self, cgroup_ns: Arc<CgroupNamespace>) -> &mut Self {
        self.cgroup_ns = Some(cgroup_ns);
        self
    }

    /// Sets the new IPC namespace for the context being built.
    pub(crate) fn ipc_ns(&mut self, ipc_ns: Arc<IpcNamespace>) -> &mut Self {
        self.ipc_ns = Some(ipc_ns);
        self
    }

    /// Sets the new mount namespace for the context being built.
    pub(crate) fn mnt_ns(&mut self, mnt_ns: Arc<MountNamespace>) -> &mut Self {
        self.mnt_ns = Some(mnt_ns);
        self
    }

    /// Sets the network namespace for the context being built.
    pub(crate) fn net_ns(&mut self, net_ns: Arc<NetNamespace>) -> &mut Self {
        self.net_ns = Some(net_ns);
        self
    }

    pub(crate) fn pid_ns_for_children(&mut self, ns: Arc<PidNamespace>) -> &mut Self {
        self.pid_ns_for_children = Some(ns);
        self
    }

    pub(crate) fn time_ns(&mut self, ns: Arc<TimeNamespace>) {
        self.time_ns_for_children = Some(ns.clone());
        self.time_ns = Some(ns);
    }

    /// Sets the new UTS namespace for the context being built.
    pub(crate) fn uts_ns(&mut self, uts_ns: Arc<UtsNamespace>) -> &mut Self {
        self.uts_ns = Some(uts_ns);
        self
    }

    /// Builds the new `NsProxy`.
    pub(crate) fn build(self) -> NsProxy {
        let Self {
            old_proxy,
            cgroup_ns: new_cgroup,
            ipc_ns: new_ipc,
            mnt_ns: new_mnt,
            net_ns: new_net,
            pid_ns_for_children,
            time_ns,
            time_ns_for_children,
            uts_ns: new_uts,
        } = self;

        let new_cgroup = new_cgroup.unwrap_or_else(|| old_proxy.cgroup_ns.clone());
        let new_ipc = new_ipc.unwrap_or_else(|| old_proxy.ipc_ns.clone());
        let new_mnt = new_mnt.unwrap_or_else(|| old_proxy.mnt_ns.clone());
        let new_uts = new_uts.unwrap_or_else(|| old_proxy.uts_ns.clone());

        NsProxy {
            cgroup_ns: new_cgroup,
            ipc_ns: new_ipc,
            mnt_ns: new_mnt,
            net_ns: new_net.unwrap_or_else(|| old_proxy.net_ns.clone()),
            pid_ns_for_children: pid_ns_for_children
                .unwrap_or_else(|| old_proxy.pid_ns_for_children.clone()),
            time_ns: time_ns.unwrap_or_else(|| old_proxy.time_ns.clone()),
            time_ns_for_children: time_ns_for_children
                .unwrap_or_else(|| old_proxy.time_ns_for_children.clone()),
            uts_ns: new_uts,
        }
    }
}

/// Checks if the given `flags` contain any unsupported namespace-related flags.
///
/// This method does _not_ check `CLONE_NEWUSER` since it's handled separately.
pub(crate) fn check_unsupported_ns_flags(flags: CloneFlags) -> Result<()> {
    const SUPPORTED_FLAGS: CloneFlags = CloneFlags::CLONE_NEWCGROUP
        .union(CloneFlags::CLONE_NEWIPC)
        .union(CloneFlags::CLONE_NEWPID)
        .union(CloneFlags::CLONE_NEWNS)
        .union(CloneFlags::CLONE_NEWNET)
        .union(CloneFlags::CLONE_NEWTIME)
        .union(CloneFlags::CLONE_NEWUTS);

    let unsupported_flags =
        (flags & CloneFlags::CLONE_NS_FLAGS) - SUPPORTED_FLAGS - CloneFlags::CLONE_NEWUSER;
    if unsupported_flags.is_empty() {
        return Ok(());
    }

    warn!("unsupported clone ns flags: {:?}", unsupported_flags);
    Err(errno!(EINVAL, "unsupported clone namespace flags"))
}

/// Provides administrative APIs for switching to existing namespaces.
pub(crate) trait ContextSetNsAdminApi {
    /// Sets the namespace proxy for this context.
    fn set_ns_proxy(&self, ns_proxy: Arc<NsProxy>);
}

impl ContextSetNsAdminApi for Context<'_> {
    fn set_ns_proxy(&self, ns_proxy: Arc<NsProxy>) {
        let mut pthread_ns_proxy = self.posix_thread.ns_proxy().lock();
        let mut thread_local_ns_proxy = self.thread_local.borrow_ns_proxy_mut();

        // TODO: When setting a specific namespace,
        // other dependent fields of a POSIX thread may also need to be updated.

        if !Arc::ptr_eq(&thread_local_ns_proxy.mnt_ns, &ns_proxy.mnt_ns) {
            *self.thread_local.borrow_fs().resolver().write() = ns_proxy.mnt_ns.new_path_resolver();
        }

        *pthread_ns_proxy = Some(ns_proxy.clone());
        *thread_local_ns_proxy = ns_proxy;
    }
}

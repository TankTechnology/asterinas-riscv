// SPDX-License-Identifier: MPL-2.0

use spin::Once;

use crate::{
    fs::pseudofs::{NsCommonOps, NsType, StashedDentry},
    prelude::*,
    process::{Gid, Uid, credentials::capabilities::CapSet, posix_thread::PosixThread},
    security::lsm::hooks as lsm_hooks,
};

/// A single ID mapping extent, in the same shape as a line of
/// `/proc/[pid]/uid_map`: `count` IDs starting at `first` inside this
/// namespace map to IDs starting at `lower_first` in the parent namespace.
///
/// `lower_first` is stored as a global kernel ID (kuid/kgid); translation
/// from the parent-namespace view happens when the map is written.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IdMapExtent {
    pub first: u32,
    pub lower_first: u32,
    pub count: u32,
}

/// An ID map attached to a user namespace.
///
/// A map can be written only once (cgroup-v2-style "write once" rule),
/// matching Linux's behavior for `/proc/[pid]/{uid,gid}_map`.
#[derive(Clone)]
pub(crate) struct IdMap {
    extents: Vec<IdMapExtent>,
    written: bool,
}

impl IdMap {
    /// The identity map of the initial user namespace.
    fn identity() -> Self {
        Self {
            extents: vec![IdMapExtent {
                first: 0,
                lower_first: 0,
                count: u32::MAX,
            }],
            written: true,
        }
    }

    /// The empty map of a freshly created user namespace.
    fn empty() -> Self {
        Self {
            extents: Vec::new(),
            written: false,
        }
    }

    /// Whether the map has been written already.
    pub(crate) fn is_written(&self) -> bool {
        self.written
    }

    /// Writes the map. Fails with `EPERM` if the map was written before.
    pub(crate) fn write(&mut self, extents: Vec<IdMapExtent>) -> Result<()> {
        if self.written {
            return Err(errno!(EPERM, "the ID map has already been written"));
        }
        let ranges_overlap =
            |a: u32, b: u32, a_count: u32, b_count: u32| a < b + b_count && b < a + a_count;
        for (index, extent) in extents.iter().enumerate() {
            for other in &extents[..index] {
                if ranges_overlap(extent.first, other.first, extent.count, other.count)
                    || ranges_overlap(
                        extent.lower_first,
                        other.lower_first,
                        extent.count,
                        other.count,
                    )
                {
                    return Err(errno!(EINVAL, "ID map extents overlap"));
                }
            }
        }
        self.extents = extents;
        self.written = true;
        Ok(())
    }

    /// Returns the written extents.
    pub(crate) fn extents(&self) -> &[IdMapExtent] {
        &self.extents
    }

    /// Maps a global kernel ID to the ID visible inside this namespace.
    ///
    /// Returns `None` if the ID is not mapped.
    pub(crate) fn map_down(&self, kuid: u32) -> Option<u32> {
        for extent in &self.extents {
            let Some(delta) = kuid.checked_sub(extent.lower_first) else {
                continue;
            };
            if delta < extent.count {
                return extent.first.checked_add(delta);
            }
        }
        None
    }

    /// Maps an ID visible inside this namespace back to the global kernel ID.
    ///
    /// Returns `None` if the ID is not mapped.
    pub(crate) fn map_up(&self, uid: u32) -> Option<u32> {
        self.map_range_up(uid, 1)
    }

    /// Maps a complete contiguous ID range through a single parent extent.
    pub(crate) fn map_range_up(&self, first: u32, count: u32) -> Option<u32> {
        let end = first.checked_add(count)?;
        self.extents.iter().find_map(|extent| {
            (first >= extent.first && end <= extent.first + extent.count)
                .then(|| extent.lower_first + (first - extent.first))
        })
    }
}

/// The user namespace.
pub struct UserNamespace {
    stashed_dentry: StashedDentry,
    /// The parent namespace; `None` only for the initial user namespace.
    parent: Option<Arc<UserNamespace>>,
    /// The effective UID (in the parent namespace) of the creating process.
    owner_uid: Uid,
    creator_could_setfcap: bool,
    uid_map: Mutex<IdMap>,
    gid_map: Mutex<IdMap>,
    /// Whether `setgroups` has been disabled via `/proc/[pid]/setgroups`.
    ///
    /// `None` until the file is written; see Linux's `setgroups` handling in
    /// `kernel/user_namespace.c`.
    setgroups_denied: Mutex<bool>,
}

impl UserNamespace {
    #[cfg(ktest)]
    pub(crate) fn initial_for_ktest() -> &'static Arc<Self> {
        crate::time::clocks::init_for_ktest();
        Self::get_init_singleton()
    }

    /// Returns a reference to the singleton initial user namespace.
    pub fn get_init_singleton() -> &'static Arc<UserNamespace> {
        static INIT: Once<Arc<UserNamespace>> = Once::new();

        INIT.call_once(|| {
            Arc::new(Self {
                stashed_dentry: StashedDentry::new(),
                parent: None,
                owner_uid: Uid::new_root(),
                creator_could_setfcap: false,
                uid_map: Mutex::new(IdMap::identity()),
                gid_map: Mutex::new(IdMap::identity()),
                setgroups_denied: Mutex::new(false),
            })
        })
    }

    pub(crate) fn create_for(ctx: &Context) -> Result<Arc<Self>> {
        // Compare against the visible root, including mounts stacked on nullfs.
        let root = crate::fs::vfs::path::Path::new_root(
            ctx.thread_local.borrow_ns_proxy().mnt_ns().root().clone(),
        )
        .get_top_path();
        if ctx.thread_local.borrow_fs().resolver().read().root() != &root {
            return Err(errno!(
                EPERM,
                "cannot create a user namespace inside a chroot"
            ));
        }
        ctx.thread_local
            .borrow_user_ns()
            .new_child(ctx.posix_thread)
    }

    /// Creates a child user namespace owned by the creator's effective UID.
    fn new_child(self: &Arc<Self>, creator: &PosixThread) -> Result<Arc<Self>> {
        let mut level = 0;
        let mut parent = self.parent_ns();
        while let Some(ns) = parent {
            level += 1;
            if level >= 32 {
                return Err(errno!(ENOSPC, "user namespace nesting limit reached"));
            }
            parent = ns.parent_ns();
        }
        let creds = creator.credentials();
        if self.lock_uid_map().map_down(creds.euid().into()).is_none()
            || self.lock_gid_map().map_down(creds.egid().into()).is_none()
        {
            return Err(errno!(EPERM, "creator IDs must be mapped"));
        }
        let owner_uid = creator.credentials().euid();
        let creator_could_setfcap = lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            self,
            creator,
            CapSet::SETFCAP,
        ))
        .is_ok();
        Ok(Arc::new(Self {
            stashed_dentry: StashedDentry::new(),
            parent: Some(self.clone()),
            owner_uid,
            creator_could_setfcap,
            uid_map: Mutex::new(IdMap::empty()),
            gid_map: Mutex::new(IdMap::empty()),
            setgroups_denied: Mutex::new(self.is_setgroups_denied()),
        }))
    }

    /// Whether the creator could set file capabilities in the parent namespace.
    pub(crate) fn creator_could_setfcap(&self) -> bool {
        self.creator_could_setfcap
    }

    /// Returns the owner UID of the user namespace (a global kernel ID).
    pub(crate) fn owner_uid(&self) -> Result<Uid> {
        Ok(self.owner_uid)
    }

    /// Returns the parent user namespace, if any.
    pub(crate) fn parent_ns(&self) -> Option<&Arc<UserNamespace>> {
        self.parent.as_ref()
    }

    /// Returns whether this namespace is the same as, or an ancestor of, the other namespace.
    pub(crate) fn is_same_or_ancestor_of(self: &Arc<Self>, other: &Arc<Self>) -> bool {
        let mut current = other;
        loop {
            if Arc::ptr_eq(self, current) {
                return true;
            }
            let Some(parent) = current.parent_ns() else {
                return false;
            };
            current = parent;
        }
    }

    /// Returns whether this is the initial (root) user namespace.
    #[inline(always)]
    pub(crate) fn is_init(&self) -> bool {
        self.parent.is_none()
    }

    /// Maps a global kernel UID to the UID visible inside this namespace.
    ///
    /// Unmapped IDs become the overflow UID (65534), matching Linux's
    /// `from_kuid` behavior.
    pub(crate) fn map_kuid(&self, kuid: Uid) -> Uid {
        if self.parent.is_none() && kuid != Uid::INVALID {
            return kuid;
        }
        self.uid_map
            .lock()
            .map_down(u32::from(kuid))
            .map(Uid::new)
            .unwrap_or_else(Uid::new_overflow)
    }

    /// Maps a global kernel GID to the GID visible inside this namespace.
    pub(crate) fn map_kgid(&self, kgid: Gid) -> Gid {
        if self.parent.is_none() && kgid != Gid::INVALID {
            return kgid;
        }
        self.gid_map
            .lock()
            .map_down(u32::from(kgid))
            .map(Gid::new)
            .unwrap_or_else(Gid::new_overflow)
    }

    /// Maps a UID visible inside this namespace to a global kernel UID.
    ///
    /// Unmapped IDs fail, matching Linux's `make_kuid` behavior in the
    /// `setuid`-family system calls.
    pub(crate) fn make_kuid(&self, uid: u32) -> Result<Uid> {
        if self.parent.is_none() && uid != u32::MAX {
            return Ok(Uid::new(uid));
        }
        self.uid_map
            .lock()
            .map_up(uid)
            .map(Uid::new)
            .ok_or_else(|| errno!(EINVAL, "UID is not mapped in the user namespace"))
    }

    /// Maps a GID visible inside this namespace to a global kernel GID.
    pub(crate) fn make_kgid(&self, gid: u32) -> Result<Gid> {
        if self.parent.is_none() && gid != u32::MAX {
            return Ok(Gid::new(gid));
        }
        self.gid_map
            .lock()
            .map_up(gid)
            .map(Gid::new)
            .ok_or_else(|| errno!(EINVAL, "GID is not mapped in the user namespace"))
    }

    /// Locks the UID map of this namespace.
    pub(crate) fn lock_uid_map(&self) -> MutexGuard<'_, IdMap> {
        self.uid_map.lock()
    }

    /// Locks the GID map of this namespace.
    pub(crate) fn lock_gid_map(&self) -> MutexGuard<'_, IdMap> {
        self.gid_map.lock()
    }

    /// Returns whether `setgroups` has been denied in this namespace.
    pub(crate) fn is_setgroups_denied(&self) -> bool {
        *self.setgroups_denied.lock()
    }

    /// Whether supplementary groups may be changed in this namespace.
    pub(crate) fn may_setgroups(&self) -> bool {
        let map = self.gid_map.lock();
        map.is_written() && !self.is_setgroups_denied()
    }

    /// Denies `setgroups` in this namespace.
    ///
    /// Fails with `EPERM` if the GID map has already been written, matching
    /// Linux (setgroups can only be disabled before the GID map is set).
    pub(crate) fn deny_setgroups(&self) -> Result<()> {
        let gid_map = self.gid_map.lock();
        let mut denied = self.setgroups_denied.lock();
        if *denied {
            return Ok(());
        }
        if gid_map.is_written() {
            return Err(errno!(
                EPERM,
                "setgroups cannot be disabled after the GID map is written"
            ));
        }
        *denied = true;
        Ok(())
    }

    /// Writes the GID map while serializing against changes to setgroups.
    pub(crate) fn install_gid_map(
        &self,
        extents: Vec<IdMapExtent>,
        require_denial: bool,
    ) -> Result<()> {
        let mut gid_map = self.gid_map.lock();
        if require_denial && !self.is_setgroups_denied() {
            return Err(errno!(EPERM));
        }
        gid_map.write(extents)
    }
}

impl NsCommonOps for UserNamespace {
    const TYPE: NsType = NsType::User;

    fn owner_user_ns(&self) -> Option<&Arc<UserNamespace>> {
        // For user namespaces, `NS_GET_USERNS` returns the parent user namespace
        // rather than an "owner". The initial user namespace has no parent.
        // Reference: <https://elixir.bootlin.com/linux/v6.19/source/kernel/user_namespace.c#L1406>
        self.parent.as_ref()
    }

    fn parent(&self) -> Result<&Arc<Self>> {
        // User namespaces do not support `NS_GET_PARENT`.
        // Reference: <https://elixir.bootlin.com/linux/v6.19/source/kernel/user_namespace.c#L1407>
        return Err(errno!(
            EPERM,
            "user namespaces do not support NS_GET_PARENT"
        ));
    }

    fn stashed_dentry(&self) -> &StashedDentry {
        &self.stashed_dentry
    }
}

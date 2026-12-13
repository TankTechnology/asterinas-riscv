// SPDX-License-Identifier: MPL-2.0

//! PID namespaces.
//!
//! A PID namespace gives its member processes an isolated view of process
//! IDs: the first process in a namespace is PID 1 (the namespace init), and
//! every process is also visible — under a different PID — in all ancestor
//! namespaces up to the initial one.
//!
//! The global PID/TID allocator remains the source of truth for
//! kernel-unique IDs; a namespace only assigns *virtual* PIDs that are
//! translated at the system call and procfs boundaries.

use ostd::sync::WaitQueue;
use spin::Once;

use super::super::{
    Process, ProcessGroup, UserNamespace,
    credentials::capabilities::CapSet,
    pid_table::TidReservation,
    posix_thread::{AsPosixThread, PosixThread},
};
use crate::{
    fs::pseudofs::{NsCommonOps, NsType, StashedDentry},
    prelude::*,
    security::lsm::hooks as lsm_hooks,
    thread::Thread,
};

/// A PID namespace.
pub(crate) struct PidNamespace {
    /// Nesting level (zero for the initial namespace).
    level: u8,
    /// Charged to the creator's kernel UID until the last namespace handle closes.
    _creator_charge: Option<PidNamespaceCharge>,
    /// The parent namespace; `None` only for the initial PID namespace.
    parent: Option<Arc<PidNamespace>>,
    /// The user namespace that owns this PID namespace (the user namespace
    /// active when it was created).
    owner: Arc<UserNamespace>,
    stashed_dentry: StashedDentry,
    inner: Mutex<PidNsInner>,
    exit_waiters: WaitQueue,
}

struct PidNamespaceCharge(u32);

struct NamespaceCounts {
    total: usize,
    per_uid: BTreeMap<u32, usize>,
}

static NAMESPACE_COUNTS: SpinLock<NamespaceCounts> = SpinLock::new(NamespaceCounts {
    total: 0,
    per_uid: BTreeMap::new(),
});

impl PidNamespaceCharge {
    fn new(uid: crate::process::Uid) -> Result<Self> {
        let mut counts = NAMESPACE_COUNTS.lock();
        if counts.total >= 4096 {
            return Err(errno!(ENOSPC));
        }
        let uid = u32::from(uid);
        let count = counts.per_uid.entry(uid).or_default();
        if *count >= 1024 {
            return Err(errno!(ENOSPC));
        }
        *count += 1;
        counts.total += 1;
        Ok(Self(uid))
    }
}

impl Drop for PidNamespaceCharge {
    fn drop(&mut self) {
        let mut counts = NAMESPACE_COUNTS.lock();
        let count = counts.per_uid.get_mut(&self.0).unwrap();
        *count -= 1;
        if *count == 0 {
            counts.per_uid.remove(&self.0);
        }
        counts.total -= 1;
    }
}

struct PidNsInner {
    /// The next virtual PID to allocate in this namespace.
    ///
    /// Virtual PID 1 belongs to the namespace init process.
    next_vpid: u32,
    closing: bool,
    groups: BTreeMap<u32, Weak<ProcessGroup>>,
    /// Leaders and non-leader threads share the same numerical ID space.
    vpids: BTreeMap<u32, PidSlot>,
}

#[derive(Clone)]
enum PidSlot {
    Reserved,
    Process(Weak<Process>),
    Thread(Weak<Thread>),
}

impl PidSlot {
    fn process(&self) -> Option<Arc<Process>> {
        match self {
            Self::Process(process) => process.upgrade(),
            _ => None,
        }
    }
}

/// A PID stored in IPC metadata may still be read after a process is reaped.
#[derive(Clone, Default)]
pub(crate) struct SavedPid {
    global: u32,
    local: Option<Arc<[(Weak<PidNamespace>, u32)]>>,
}

impl SavedPid {
    pub(crate) fn new<'a>(
        global: u32,
        mut levels: impl Iterator<Item = (&'a Arc<PidNamespace>, u32)>,
    ) -> Self {
        let local = levels.next().map(|first| {
            core::iter::once(first)
                .chain(levels)
                .map(|(ns, id)| (Arc::downgrade(ns), id))
                .collect()
        });
        Self { global, local }
    }

    pub(crate) fn global(&self) -> u32 {
        self.global
    }

    pub(crate) fn in_namespace(&self, ns: &Arc<PidNamespace>) -> u32 {
        if ns.is_init() {
            return self.global;
        }
        self.local
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find_map(|(level, id)| (level.as_ptr() == Arc::as_ptr(ns)).then_some(*id))
            .unwrap_or(0)
    }
}

impl Debug for SavedPid {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.global.fmt(f)
    }
}

/// A set of virtual PIDs reserved for a process being created.
///
/// Non-initial namespaces contain placeholder entries until [`Self::commit`]
/// publishes the new process. Dropping an uncommitted reservation rolls every
/// placeholder back, so a failed clone cannot leak requested PIDs.
pub(in crate::process) struct PidNsReservation {
    entries: Vec<(Arc<PidNamespace>, u32)>,
    committed: bool,
}

impl PidNsReservation {
    pub(in crate::process) fn saved_pid(&self, global: u32) -> SavedPid {
        SavedPid::new(global, self.entries.iter().map(|(ns, id)| (ns, *id)))
    }

    pub(in crate::process) fn active_namespace(&self) -> &Arc<PidNamespace> {
        self.entries
            .first()
            .map(|(ns, _)| ns)
            .unwrap_or_else(|| PidNamespace::get_init_singleton())
    }

    /// Virtual PIDs from the active namespace outward, excluding the global PID.
    pub(in crate::process) fn local_ids(&self) -> Box<[u32]> {
        self.entries.iter().map(|(_, vpid)| *vpid).collect()
    }

    pub(in crate::process) fn id_in(&self, global_id: u32, ns: &Arc<PidNamespace>) -> Option<u32> {
        if ns.is_init() {
            return Some(global_id);
        }
        self.entries
            .iter()
            .find_map(|(level, id)| Arc::ptr_eq(level, ns).then_some(*id))
    }

    pub(in crate::process) fn commit(self, process: &Arc<Process>) -> bool {
        self.publish(PidSlot::Process(Arc::downgrade(process)))
    }

    pub(in crate::process) fn commit_thread(self, thread: &Arc<Thread>) -> bool {
        self.publish(PidSlot::Thread(Arc::downgrade(thread)))
    }

    /// Reports whether shutdown raced a reservation made before admission closed.
    fn publish(mut self, target: PidSlot) -> bool {
        let mut closing = false;
        for (namespace, vpid) in &self.entries {
            let mut inner = namespace.inner.lock();
            closing |= inner.closing;
            let entry = inner
                .vpids
                .get_mut(vpid)
                .expect("a reserved virtual PID must remain present until commit");
            debug_assert!(matches!(entry, PidSlot::Reserved));
            *entry = target.clone();
        }

        self.committed = true;
        closing
    }
}

impl Drop for PidNsReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }

        for (namespace, vpid) in &self.entries {
            let mut inner = namespace.inner.lock();
            let removed = inner.vpids.remove(vpid);
            if *vpid == 1 {
                // No other PID can be reserved before the namespace init is published.
                inner.next_vpid = 1;
            }
            debug_assert!(matches!(removed, Some(PidSlot::Reserved)));
            let closing = inner.closing;
            drop(inner);
            if closing {
                namespace.exit_waiters.wake_all();
            }
        }
    }
}

impl PidNamespace {
    /// Returns a reference to the singleton initial PID namespace.
    pub(crate) fn get_init_singleton() -> &'static Arc<PidNamespace> {
        static INIT: Once<Arc<PidNamespace>> = Once::new();

        INIT.call_once(|| {
            Arc::new(Self {
                level: 0,
                _creator_charge: None,
                parent: None,
                owner: UserNamespace::get_init_singleton().clone(),
                stashed_dentry: StashedDentry::for_initial_pid_namespace(),
                exit_waiters: WaitQueue::new(),
                inner: Mutex::new(PidNsInner {
                    // Virtual PIDs in the initial namespace are the global
                    // PIDs; the allocator here only serves as a fallback for
                    // defensive registration and is never actually used.
                    next_vpid: 1,
                    closing: false,
                    groups: BTreeMap::new(),
                    vpids: BTreeMap::new(),
                }),
            })
        })
    }

    /// Creates a child PID namespace owned by `owner`.
    pub(in crate::process) fn new_child(
        self: &Arc<Self>,
        owner: Arc<UserNamespace>,
        uid: crate::process::Uid,
    ) -> Result<Arc<Self>> {
        if self.level >= 32 {
            return Err(errno!(ENOSPC));
        }
        Ok(Arc::new(Self {
            level: self.level + 1,
            _creator_charge: Some(PidNamespaceCharge::new(uid)?),
            parent: Some(self.clone()),
            owner,
            stashed_dentry: StashedDentry::new(),
            exit_waiters: WaitQueue::new(),
            inner: Mutex::new(PidNsInner {
                next_vpid: 1,
                closing: false,
                groups: BTreeMap::new(),
                vpids: BTreeMap::new(),
            }),
        }))
    }

    /// Returns whether this namespace is the same as, or a descendant of,
    /// the given namespace.
    pub(crate) fn is_same_or_descendant_of(self: &Arc<Self>, ancestor: &Arc<Self>) -> bool {
        let mut current = self;
        loop {
            if Arc::ptr_eq(current, ancestor) {
                return true;
            }
            let Some(parent) = current.parent_ns() else {
                return false;
            };
            current = parent;
        }
    }

    /// Whether this namespace currently has a published child reaper.
    pub(crate) fn has_init(&self) -> bool {
        self.is_init()
            || self
                .inner
                .lock()
                .vpids
                .get(&1)
                .and_then(PidSlot::process)
                .is_some()
    }

    /// Returns whether this is the initial PID namespace.
    pub(crate) fn is_init(&self) -> bool {
        self.parent.is_none()
    }

    /// Returns the parent namespace, if any.
    pub(crate) fn parent_ns(&self) -> Option<&Arc<PidNamespace>> {
        self.parent.as_ref()
    }

    /// Check every namespace for which the caller explicitly selects an ID.
    /// Keep the global reservation alive through publication in the PID table.
    pub(in crate::process) fn reserve_child_ids(
        self: &Arc<Self>,
        set_tid: &[u32],
        thread: &PosixThread,
    ) -> Result<(TidReservation, PidNsReservation)> {
        let mut target = Some(self);
        for _ in set_tid {
            let ns = target.ok_or_else(|| errno!(EINVAL, "too many requested PIDs"))?;
            let check =
                |cap| lsm_hooks::on_capable(lsm_hooks::CapableContext::new(&ns.owner, thread, cap));
            check(CapSet::CHECKPOINT_RESTORE).or_else(|_| check(CapSet::SYS_ADMIN))?;
            target = ns.parent_ns();
        }
        let global = TidReservation::reserve(set_tid.get(self.level as usize).copied())?;
        let ids = self.reserve_process_ids(global.tid(), set_tid)?;
        Ok((global, ids))
    }

    /// Reserves a virtual PID in this namespace and all of its ancestors.
    ///
    /// In the initial namespace the virtual PID is the process's global PID.
    /// The `set_tid` array supplies requested PIDs from the innermost
    /// namespace outwards. Missing entries are allocated automatically.
    ///
    /// The returned reservation must be committed when the process object is
    /// published. Until then, requested IDs are not visible to lookups.
    pub(in crate::process) fn reserve_process_ids(
        self: &Arc<Self>,
        global_pid: u32,
        set_tid: &[u32],
    ) -> Result<PidNsReservation> {
        let mut reservation = PidNsReservation {
            entries: Vec::new(),
            committed: false,
        };
        let mut current = self;
        let mut level = 0;
        loop {
            if current.is_init() {
                if set_tid
                    .get(level)
                    .is_some_and(|requested| *requested != global_pid)
                {
                    return Err(errno!(
                        EINVAL,
                        "the requested initial-namespace PID differs from the global PID"
                    ));
                }
                break;
            }
            let vpid = {
                let mut inner = current.inner.lock();
                if inner.closing {
                    return Err(errno!(ENOMEM, "namespace init exited"));
                }
                let requested = set_tid.get(level).copied();
                if inner.next_vpid == 1 {
                    if requested.is_some_and(|vpid| vpid != 1) {
                        return Err(errno!(EINVAL, "the first PID must be 1"));
                    }
                } else {
                    match inner.vpids.get(&1) {
                        Some(PidSlot::Process(init)) if init.strong_count() != 0 => (),
                        Some(PidSlot::Reserved) => return Err(errno!(EAGAIN)),
                        _ => return Err(errno!(ENOMEM, "namespace init exited")),
                    }
                }
                let vpid = if let Some(requested) = requested {
                    if requested == 0 {
                        return Err(errno!(EINVAL));
                    }
                    if inner.vpids.contains_key(&requested) || inner.groups.contains_key(&requested)
                    {
                        return Err(errno!(EEXIST, "the requested PID is in use"));
                    }
                    // Explicit high IDs must not exhaust the automatic allocator.
                    if requested == inner.next_vpid {
                        inner.next_vpid += 1;
                    }
                    requested
                } else {
                    while inner.vpids.contains_key(&inner.next_vpid)
                        || inner.groups.contains_key(&inner.next_vpid)
                    {
                        inner.next_vpid = inner
                            .next_vpid
                            .checked_add(1)
                            .ok_or_else(|| errno!(EAGAIN, "PID namespace is exhausted"))?;
                    }
                    let allocated = inner.next_vpid;
                    inner.next_vpid = inner
                        .next_vpid
                        .checked_add(1)
                        .ok_or_else(|| errno!(EAGAIN, "PID namespace is exhausted"))?;
                    allocated
                };
                inner.vpids.insert(vpid, PidSlot::Reserved);
                vpid
            };
            reservation.entries.push((current.clone(), vpid));

            current = current.parent_ns().unwrap();
            level += 1;
        }

        if set_tid.len() > level + 1 {
            return Err(errno!(
                EINVAL,
                "set_tid has more entries than the PID namespace depth"
            ));
        }

        Ok(reservation)
    }

    /// Removes the process with the given virtual PID from this namespace.
    pub(crate) fn remove_vpid(&self, vpid: u32) {
        if self.is_init() {
            return;
        }
        let mut inner = self.inner.lock();
        inner.vpids.remove(&vpid);
        let closing = inner.closing;
        drop(inner);
        if closing {
            self.exit_waiters.wake_all();
        }
    }

    /// Returns the process with the given virtual PID in this namespace.
    pub(crate) fn process_of_vpid(&self, vpid: u32) -> Option<Arc<Process>> {
        if self.is_init() {
            return super::super::pid_table::pid_table_mut().get_process(vpid as _);
        }
        self.inner
            .lock()
            .vpids
            .get(&vpid)
            .and_then(PidSlot::process)
    }

    /// Converts a userspace PID or TID into an ID in the global PID table.
    /// May be called with that table locked.
    pub(crate) fn global_id(&self, id: u32) -> Option<u32> {
        if self.is_init() {
            return Some(id);
        }
        match self.inner.lock().vpids.get(&id)? {
            PidSlot::Process(process) => Some(process.upgrade()?.pid()),
            PidSlot::Thread(thread) => Some(thread.upgrade()?.as_posix_thread()?.tid()),
            PidSlot::Reserved => None,
        }
    }

    pub(in crate::process) fn register_group(&self, id: u32, group: &Arc<ProcessGroup>) {
        self.inner.lock().groups.insert(id, Arc::downgrade(group));
    }

    pub(in crate::process) fn unregister_group(&self, id: u32) {
        self.inner.lock().groups.remove(&id);
    }

    pub(crate) fn group_of_vpgid(&self, id: u32) -> Option<Arc<ProcessGroup>> {
        if self.is_init() {
            return super::super::pid_table::pid_table_mut().get_process_group(&id);
        }
        self.inner.lock().groups.get(&id).and_then(Weak::upgrade)
    }

    /// Closes admission atomically with taking the snapshot. A clone with a reservation
    /// in flight observes the same flag at publication and kills its own child before run.
    pub(in crate::process) fn shut_down(&self) {
        debug_assert!(!self.is_init());
        let victims: Vec<_> = {
            let mut inner = self.inner.lock();
            inner.closing = true;
            inner
                .vpids
                .range(2..)
                .filter_map(|(_, slot)| slot.process())
                .collect()
        };
        for process in victims {
            process.kill_on_namespace_exit();
        }
        self.exit_waiters.wait_until(|| {
            self.inner
                .lock()
                .vpids
                .range(2..)
                .all(|(_, slot)| match slot {
                    PidSlot::Process(process) => process
                        .upgrade()
                        .is_none_or(|process| process.status().is_zombie()),
                    PidSlot::Reserved | PidSlot::Thread(_) => false,
                })
                .then_some(())
        });
    }

    pub(in crate::process) fn notify_process_exit(&self) {
        if self.inner.lock().closing {
            self.exit_waiters.wake_all();
        }
    }

    /// Resolves a userspace TID to a task visible from this namespace.
    pub(crate) fn thread_of_vtid(&self, vtid: u32) -> Option<Arc<Thread>> {
        if self.is_init() {
            return super::super::pid_table::pid_table_mut().get_thread(vtid);
        }
        // Do not take a process's task-set lock while holding the namespace lock.
        let slot = self.inner.lock().vpids.get(&vtid)?.clone();
        match slot {
            PidSlot::Process(process) => process.upgrade().map(|process| process.main_thread()),
            PidSlot::Thread(thread) => thread.upgrade(),
            PidSlot::Reserved => None,
        }
    }

    /// Returns the virtual PIDs and processes currently registered in this
    /// namespace (not including ancestors).
    pub(crate) fn vpids_snapshot(&self) -> Vec<(u32, Arc<Process>)> {
        self.inner
            .lock()
            .vpids
            .iter()
            .filter_map(|(vpid, slot)| slot.process().map(|process| (*vpid, process)))
            .collect()
    }
}

impl NsCommonOps for PidNamespace {
    const TYPE: NsType = NsType::Pid;

    fn owner_user_ns(&self) -> Option<&Arc<UserNamespace>> {
        Some(&self.owner)
    }

    fn parent(&self) -> Result<&Arc<Self>> {
        // NS_GET_PARENT only exposes parents within the caller's active namespace subtree.
        let current = current!();
        self.parent
            .as_ref()
            .filter(|parent| parent.is_same_or_descendant_of(current.pid_ns()))
            .ok_or_else(|| errno!(EPERM, "no visible parent PID namespace"))
    }

    fn stashed_dentry(&self) -> &StashedDentry {
        &self.stashed_dentry
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn pid_namespace_depth_and_charge_follow_lifetime() {
        let owner = UserNamespace::initial_for_ktest();
        let uid = crate::process::Uid::new(27991);
        let mut parent = PidNamespace::get_init_singleton().clone();
        for _ in 0..32 {
            parent = parent.new_child(owner.clone(), uid).unwrap();
        }
        assert!(
            matches!(parent.new_child(owner.clone(), uid), Err(e) if e.error() == Errno::ENOSPC)
        );
        drop(parent);
        assert!(
            !NAMESPACE_COUNTS
                .lock()
                .per_uid
                .contains_key(&u32::from(uid))
        );

        let mut held = Vec::new();
        for _ in 0..1024 {
            held.push(PidNamespaceCharge::new(uid).unwrap());
        }
        assert!(matches!(PidNamespaceCharge::new(uid), Err(e) if e.error() == Errno::ENOSPC));
        held.pop();
        assert!(PidNamespaceCharge::new(uid).is_ok());
        drop(held);
        assert!(
            !NAMESPACE_COUNTS
                .lock()
                .per_uid
                .contains_key(&u32::from(uid))
        );
    }

    #[ktest]
    fn namespace_init_reservation_survives_failed_clone() {
        let user_ns = UserNamespace::initial_for_ktest();
        let ns = PidNamespace::get_init_singleton()
            .new_child(user_ns.clone(), crate::process::Uid::new(0))
            .unwrap();
        assert!(matches!(
            ns.reserve_process_ids(40, &[2]),
            Err(e) if e.error() == Errno::EINVAL
        ));

        // The inner allocation succeeds, then the outer requested PID mismatches.
        assert!(matches!(
            ns.reserve_process_ids(40, &[1, 41]),
            Err(e) if e.error() == Errno::EINVAL
        ));
        let first = ns.reserve_process_ids(42, &[]).unwrap();
        assert_eq!(first.entries[0].1, 1);
        assert!(matches!(
            ns.reserve_process_ids(43, &[]),
            Err(e) if e.error() == Errno::EAGAIN
        ));
        drop(first);
        assert_eq!(ns.reserve_process_ids(44, &[]).unwrap().entries[0].1, 1);
    }
}

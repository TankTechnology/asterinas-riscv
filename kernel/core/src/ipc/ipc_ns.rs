// SPDX-License-Identifier: MPL-2.0

//! Defines the IPC namespace abstraction.
//!
//! An IPC namespace isolates System V IPC resources from other namespaces.
//! It manages semaphore sets, shared-memory segments and message queues.
//!
//! Each namespace stores its semaphore sets in a per-namespace map keyed by
//! IPC key and uses a dedicated ID allocator to assign semaphore identifiers.

use core::sync::atomic::{AtomicUsize, Ordering};

use aster_rights::ReadOp;
use spin::Once;

use super::{
    IPC_PRIVATE, IpcFlags, IpcId, IpcKey,
    ipc_ids::IpcIds,
    message_queue::MessageQueues,
    posix_queue::QueueNames,
    semaphore::system_v::{
        PermissionMode,
        sem_set::{SEMMNI, SEMMNS, SEMMSL, SEMOPM, SemInfo, SemaphoreSet, SemidDs},
        undo::UndoList,
    },
    shared_memory::shm_set::ShmRegistry,
};
use crate::{
    fs::pseudofs::{NsCommonOps, NsType, StashedDentry},
    prelude::*,
    process::{
        Credentials, UserNamespace, credentials::capabilities::CapSet, posix_thread::PosixThread,
    },
    security::lsm::hooks as lsm_hooks,
};

/// The IPC namespace.
///
/// An IPC namespace isolates System V IPC objects
/// (semaphores, message queues, shared memory).
/// Each namespace maintains its own independent set
/// of IPC resources and identifier allocator.
///
/// Lock ordering:
/// `sem_keys` -> `sem_ids` -> `SemaphoreSet::inner`.
pub(crate) struct IpcNamespace {
    message_queues: Arc<MessageQueues>,
    posix_queues: QueueNames,
    /// Semaphore sets within this namespace.
    sem_ids: IpcIds<SemaphoreSet>,
    /// Maps non-private IPC keys to semaphore IDs; also serializes key index updates.
    sem_keys: Mutex<BTreeMap<IpcKey, IpcId>>,
    /// Maximum number of semaphore sets (`/proc/sys/kernel/sem` fourth field).
    semmni: AtomicUsize,
    /// Shared memory segments within this namespace.
    shm_registry: Arc<ShmRegistry>,
    /// Owner user namespace.
    owner: Arc<UserNamespace>,
    /// Stashed dentry for nsfs.
    stashed_dentry: StashedDentry,
}

impl IpcNamespace {
    /// Returns a reference to the singleton initial IPC namespace.
    pub(crate) fn get_init_singleton() -> &'static Arc<IpcNamespace> {
        static INIT: Once<Arc<IpcNamespace>> = Once::new();

        INIT.call_once(|| {
            let owner = UserNamespace::get_init_singleton().clone();
            Self::new(owner)
        })
    }

    fn new(owner: Arc<UserNamespace>) -> Arc<Self> {
        const MAX_SEM_ID: IpcId = {
            assert!(SEMMNI <= u32::MAX as usize);
            IpcId::new(SEMMNI as u32)
        };

        let sem_ids = IpcIds::new(MAX_SEM_ID);
        let stashed_dentry = StashedDentry::new();

        Arc::new(Self {
            sem_ids,
            sem_keys: Mutex::new(BTreeMap::new()),
            semmni: AtomicUsize::new(SEMMNI),
            shm_registry: ShmRegistry::new(owner.clone()),
            message_queues: MessageQueues::new(owner.clone()),
            posix_queues: QueueNames::new(),
            owner,
            stashed_dentry,
        })
    }

    pub(crate) fn sysctl_owner(&self) -> Result<crate::process::Uid> {
        self.owner.owner_uid()
    }

    pub(crate) fn posix_queues(&self) -> &QueueNames {
        &self.posix_queues
    }

    pub(crate) fn message_queues(&self) -> &Arc<MessageQueues> {
        &self.message_queues
    }

    /// Clones a new IPC namespace from `self`.
    ///
    /// The new namespace starts with an empty set of IPC resources.
    pub(crate) fn new_clone(
        &self,
        owner: Arc<UserNamespace>,
        posix_thread: &PosixThread,
    ) -> Result<Arc<Self>> {
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            owner.as_ref(),
            posix_thread,
            CapSet::SYS_ADMIN,
        ))?;
        Ok(Self::new(owner))
    }

    /// Calls `op` with the semaphore set identified by `semid`.
    pub(crate) fn with_sem_set<T, F>(
        &self,
        semid: IpcId,
        required_perm: PermissionMode,
        posix_thread: &PosixThread,
        op: F,
    ) -> Result<T>
    where
        F: FnOnce(&SemaphoreSet) -> Result<T>,
    {
        self.sem_ids.with(semid, |sem_set| {
            self.validate_sem_set(sem_set, required_perm, posix_thread)?;
            op(sem_set)
        })?
    }

    /// Prepares a semop request under the table lock. Linux attaches the undo
    /// record before checking indices and checks indices before permissions.
    /// Only the authorized callback can perform the operation on the set.
    pub(super) fn with_semop_set<T>(
        self: &Arc<Self>,
        id: IpcId,
        max_num: u16,
        undo: Option<&UndoList>,
        required_perm: PermissionMode,
        thread: &PosixThread,
        op: impl FnOnce(&SemaphoreSet) -> Result<T>,
    ) -> Result<T> {
        self.sem_ids.with(id, |set| {
            if let Some(undo) = undo {
                undo.register(self, id, set);
            }
            if usize::from(max_num) >= set.num_sems() {
                return Err(errno!(EFBIG, "the semaphore number is out of bounds"));
            }
            self.validate_sem_set(set, required_perm, thread)?;
            op(set)
        })?
    }

    pub(super) fn apply_sem_undo(
        &self,
        id: IpcId,
        identity: &Weak<()>,
        owner: u64,
        pid: crate::process::SavedPid,
    ) {
        let _ = self.sem_ids.with(id, |set| {
            if Weak::ptr_eq(identity, &Arc::downgrade(&set.identity)) {
                set.apply_undo(owner, pid);
            }
        });
    }

    /// Removes the semaphore set identified by `semid`.
    ///
    /// The caller (`posix_thread`) should be the creator or the owner of the
    /// semaphore set, or hold `CAP_SYS_ADMIN` in the owner user namespace.
    /// Otherwise, this method will fail.
    pub(crate) fn remove_sem_set(&self, semid: IpcId, posix_thread: &PosixThread) -> Result<()> {
        let mut sem_keys = self.sem_keys.lock();
        let mut removed_key = None;
        self.sem_ids.remove(semid, |set| {
            let result = self.check_sem_owner(set, posix_thread);
            if result.is_ok() {
                removed_key = Some(set.permission().key());
            }
            result
        })?;
        if let Some(key) = removed_key {
            sem_keys.remove(&key);
        }
        Ok(())
    }

    pub(crate) fn read_sem_limits(&self) -> (u64, u64, u64, u64) {
        (
            SEMMSL as u64,
            SEMMNS as u64,
            SEMOPM as u64,
            self.semmni.load(Ordering::Relaxed) as u64,
        )
    }

    pub(crate) fn write_sem_limits(
        &self,
        posix_thread: &PosixThread,
        limits: (u64, u64, u64, u64),
    ) -> Result<()> {
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            self.owner.as_ref(),
            posix_thread,
            CapSet::SYS_RESOURCE,
        ))?;
        if limits.3 == 0 || limits.3 > SEMMNI as u64 {
            return Err(errno!(EINVAL, "invalid SEMMNI value"));
        }
        self.semmni.store(limits.3 as usize, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn set_sem_permission(
        &self,
        semid: IpcId,
        entry: SemidDs,
        posix_thread: &PosixThread,
    ) -> Result<()> {
        self.sem_ids.with_mut(semid, |set| {
            self.check_sem_owner(set, posix_thread)?;
            set.set_permission(entry)
        })
    }

    pub(crate) fn proc_sem_snapshot(&self) -> String {
        use core::fmt::Write;
        self.sem_ids.with_objects(|sets| {
            let mut out = String::from(
                "key shmid perms nsems uid gid cuid cgid otime ctime
",
            );
            for (id, set) in sets.iter() {
                let p = set.permission();
                let _ = writeln!(
                    out,
                    "{} {} {} {} {} {} {} {} {} {}",
                    p.key(),
                    id.get(),
                    p.mode(),
                    set.num_sems(),
                    u32::from(p.uid()),
                    u32::from(p.gid()),
                    u32::from(p.cuid()),
                    u32::from(p.cguid()),
                    set.otime_secs(),
                    set.ctime_secs()
                );
            }
            out
        })
    }

    pub(crate) fn sem_info(&self, usage: bool) -> (i32, SemInfo) {
        self.sem_ids.with_objects(|sets| {
            let highest = sets.last_key_value().map_or(0, |(id, _)| id.get() as i32);
            let stats = usage.then(|| {
                let num_sems = sets.values().map(|set| set.num_sems() as i32).sum();
                (sets.len() as i32, num_sems)
            });
            (highest, SemInfo::new(stats))
        })
    }

    fn check_sem_owner(&self, sem_set: &SemaphoreSet, posix_thread: &PosixThread) -> Result<()> {
        let euid = posix_thread.credentials().euid();
        let permission = sem_set.permission();
        if euid == permission.uid() || euid == permission.cuid() {
            return Ok(());
        }
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            self.owner.as_ref(),
            posix_thread,
            CapSet::SYS_ADMIN,
        ))
        .map_err(|_| errno!(EPERM, "semaphore ownership is required"))
    }

    /// Returns the existing semaphore set or creates a new one.
    pub(crate) fn get_or_create_sem_set(
        &self,
        key: IpcKey,
        num_sems: usize,
        flags: IpcFlags,
        mode: u16,
        posix_thread: &PosixThread,
    ) -> Result<IpcId> {
        let credentials = posix_thread.credentials();
        if key == IPC_PRIVATE {
            return self.create_sem_set(num_sems, mode, credentials);
        }

        let mut sem_keys = self.sem_keys.lock();
        if let Some(&semid) = sem_keys.get(&key) {
            let lookup = self.sem_ids.with(semid, |sem_set| -> Result<IpcId> {
                if flags.contains(IpcFlags::IPC_CREAT | IpcFlags::IPC_EXCL) {
                    return Err(errno!(
                        EEXIST,
                        "the semaphore set already exists with IPC_EXCL"
                    ));
                }

                // Linux ipcperms collapses the requested owner/group/other bits.
                // A lookup with mode zero requests no access to the set itself.
                let requested = (mode | (mode >> 3) | (mode >> 6)) & 0o7;
                self.validate_sem_set(
                    sem_set,
                    PermissionMode::from_bits_truncate(requested),
                    posix_thread,
                )?;

                if sem_set.num_sems() < num_sems {
                    return Err(errno!(EINVAL, "the semaphore set is too small"));
                }

                Ok(semid)
            });
            match lookup {
                Ok(result) => return result,
                Err(_) => {
                    // Stale index entry (IDs are otherwise managed under sem_keys).
                    sem_keys.remove(&key);
                }
            }
        }

        if !flags.contains(IpcFlags::IPC_CREAT) {
            return Err(errno!(ENOENT, "the key does not exist"));
        }

        let semmni = self.semmni.load(Ordering::Relaxed);
        let count = self.sem_ids.with_objects(|sets| sets.len());
        if count >= semmni {
            return Err(errno!(ENOSPC, "maximum number of semaphore sets reached"));
        }

        let semid = self
            .sem_ids
            .insert_auto(|_| SemaphoreSet::new(key, num_sems, mode, &credentials))?;
        sem_keys.insert(key, semid);
        Ok(semid)
    }

    fn validate_sem_set(
        &self,
        sem_set: &SemaphoreSet,
        required_perm: PermissionMode,
        posix_thread: &PosixThread,
    ) -> Result<()> {
        if required_perm.is_empty() {
            return Ok(());
        }

        let permission = sem_set.permission();
        // Fast path: check cached euid without cloning `Credentials` Arc.
        let fast_euid = posix_thread.fsuid();
        if (fast_euid == permission.uid() || fast_euid == permission.cuid())
            && ((permission.mode() >> 6) & required_perm.bits() == required_perm.bits())
        {
            return Ok(());
        }
        let credentials = posix_thread.credentials();
        let euid = credentials.euid();
        let egid = credentials.egid();
        let granted = if euid == permission.uid() || euid == permission.cuid() {
            permission.mode() >> 6
        } else if egid == permission.gid() || egid == permission.cguid() || {
            let groups = credentials.groups();
            groups.contains(&permission.gid()) || groups.contains(&permission.cguid())
        } {
            permission.mode() >> 3
        } else {
            permission.mode()
        };
        if granted & required_perm.bits() == required_perm.bits() {
            return Ok(());
        }

        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            self.owner.as_ref(),
            posix_thread,
            CapSet::IPC_OWNER,
        ))
        .map_err(|_| errno!(EACCES, "semaphore access is denied"))
    }

    /// Creates a new semaphore set and returns its ID.
    fn create_sem_set(
        &self,
        num_sems: usize,
        mode: u16,
        credentials: Credentials<ReadOp>,
    ) -> Result<IpcId> {
        let semmni = self.semmni.load(Ordering::Relaxed);
        let count = self.sem_ids.with_objects(|sets| sets.len());
        if count >= semmni {
            return Err(errno!(ENOSPC, "maximum number of semaphore sets reached"));
        }
        self.sem_ids
            .insert_auto(|_| SemaphoreSet::new(IPC_PRIVATE, num_sems, mode, &credentials))
    }

    pub(crate) fn shared_memory(&self) -> &Arc<ShmRegistry> {
        &self.shm_registry
    }
}

impl NsCommonOps for IpcNamespace {
    const TYPE: NsType = NsType::Ipc;

    fn owner_user_ns(&self) -> Option<&Arc<UserNamespace>> {
        Some(&self.owner)
    }

    fn parent(&self) -> Result<&Arc<Self>> {
        Err(errno!(
            EINVAL,
            "an IPC namespace does not have a parent namespace"
        ))
    }

    fn stashed_dentry(&self) -> &StashedDentry {
        &self.stashed_dentry
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Defines the IPC namespace abstraction.
//!
//! An IPC namespace isolates System V IPC resources from other namespaces.
//! It currently manages semaphore sets and shared memory, while message queues
//! remain to be added.
//!
//! Each namespace stores its semaphore sets in a per-namespace map keyed by
//! IPC key and uses a dedicated ID allocator to assign semaphore identifiers.

use aster_rights::ReadOp;
use spin::Once;

use super::{
    IPC_PRIVATE, IpcFlags, IpcId, IpcKey,
    ipc_ids::IpcIds,
    semaphore::system_v::{
        PermissionMode,
        sem_set::{SEMMNI, SemaphoreSet, SemidDs},
        undo::UndoList,
    },
    shared_memory::{
        PermissionMode as ShmPermissionMode,
        shm_set::{SHMMNI, ShmSet},
    },
};
use crate::{
    fs::pseudofs::{NsCommonOps, NsType, StashedDentry},
    prelude::*,
    process::{
        Credentials, Pid, UserNamespace,
        credentials::capabilities::CapSet,
        posix_thread::{AsPosixThread, PosixThread},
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
/// Shared-memory lock ordering:
/// `shm_keys` -> `shm_ids` -> `shm_attachments`.
pub struct IpcNamespace {
    /// Semaphore sets within this namespace.
    sem_ids: IpcIds<SemaphoreSet>,
    /// Shared memory segments within this namespace.
    shm_ids: IpcIds<ShmSet>,
    /// Discoverable non-private shared memory keys.
    shm_keys: RwMutex<BTreeMap<IpcKey, IpcId>>,
    /// Attachments of shared memory segments, keyed by `(pid, address)`.
    shm_attachments: RwMutex<BTreeMap<(Pid, Vaddr), IpcId>>,
    /// Owner user namespace.
    owner: Arc<UserNamespace>,
    /// Stashed dentry for nsfs.
    stashed_dentry: StashedDentry,
}

impl IpcNamespace {
    /// Returns a reference to the singleton initial IPC namespace.
    pub fn get_init_singleton() -> &'static Arc<IpcNamespace> {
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
        const MAX_SHM_ID: IpcId = {
            assert!(SHMMNI <= u32::MAX as usize);
            IpcId::new(SHMMNI as u32)
        };

        let sem_ids = IpcIds::new(MAX_SEM_ID);
        let shm_ids = IpcIds::new(MAX_SHM_ID);
        let stashed_dentry = StashedDentry::new();

        Arc::new(Self {
            sem_ids,
            shm_ids,
            shm_keys: RwMutex::new(BTreeMap::new()),
            shm_attachments: RwMutex::new(BTreeMap::new()),
            owner,
            stashed_dentry,
        })
    }

    /// Clones a new IPC namespace from `self`.
    ///
    /// The new namespace starts with an empty set of IPC resources.
    pub fn new_clone(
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
    pub fn with_sem_set<T, F>(
        &self,
        semid: IpcId,
        required_perm: PermissionMode,
        thread: &PosixThread,
        op: F,
    ) -> Result<T>
    where
        F: FnOnce(&SemaphoreSet) -> Result<T>,
    {
        self.sem_ids.with(semid, |sem_set| {
            self.validate_sem_access(sem_set, required_perm, thread)?;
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
                return_errno_with_message!(Errno::EFBIG, "the semaphore number is out of bounds");
            }
            self.validate_sem_access(set, required_perm, thread)?;
            op(set)
        })?
    }

    pub(super) fn apply_sem_undo(
        &self,
        id: IpcId,
        identity: &Weak<()>,
        owner: u64,
        pid: crate::process::Pid,
    ) {
        let _ = self.sem_ids.with(id, |set| {
            if Weak::ptr_eq(identity, &Arc::downgrade(&set.identity)) {
                set.apply_undo(owner, pid);
            }
        });
    }

    /// Removes the semaphore set identified by `semid`.
    pub fn remove_sem_set<F>(&self, semid: IpcId, may_remove: F) -> Result<()>
    where
        F: FnOnce(&SemaphoreSet) -> Result<()>,
    {
        self.sem_ids.remove(semid, may_remove)
    }

    /// Returns the existing semaphore set or creates a new one.
    pub fn get_or_create_sem_set(
        &self,
        key: IpcKey,
        num_sems: usize,
        flags: IpcFlags,
        mode: u16,
        credentials: Credentials<ReadOp>,
    ) -> Result<IpcId> {
        if key == IPC_PRIVATE {
            return self.create_sem_set(num_sems, mode, credentials);
        }

        // For now, we compute `semid` by hashing `key`. If the hash conflicts, we will simply
        // return an error. See the TODO below.
        const { assert!(SEMMNI <= u32::MAX as usize) };
        let semid = IpcId::new(key.cast_unsigned() % SEMMNI as u32 + 1);

        loop {
            match self.sem_ids.with(semid, |sem_set| {
                if sem_set.permission().key() != key {
                    if flags.contains(IpcFlags::IPC_CREAT) {
                        // TODO: Manage all keys in a data structure (e.g., a map)
                        return_errno_with_message!(Errno::ENOSPC, "key hashes conflict");
                    }
                    return_errno_with_message!(Errno::ENOENT, "the key does not exist");
                }

                Self::validate_sem_set(sem_set, PermissionMode::ALTER | PermissionMode::READ)?;

                if flags.contains(IpcFlags::IPC_CREAT | IpcFlags::IPC_EXCL) {
                    return_errno_with_message!(
                        Errno::EEXIST,
                        "the semaphore set already exists with IPC_EXCL"
                    );
                }

                if sem_set.num_sems() < num_sems {
                    return_errno_with_message!(Errno::EINVAL, "the semaphore set is too small");
                }

                Ok(semid)
            }) {
                Err(_id_not_exist) if flags.contains(IpcFlags::IPC_CREAT) => {}
                Err(_id_not_exist) => {
                    return_errno_with_message!(Errno::ENOENT, "the key does not exist");
                }
                Ok(result) => return result,
            }

            match self.sem_ids.insert_at(semid, |_| {
                SemaphoreSet::new(key, num_sems, mode, &credentials)
            }) {
                Ok(()) => return Ok(semid),
                Err(err) if err.error() == Errno::EEXIST => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn validate_sem_set(_sem_set: &SemaphoreSet, required_perm: PermissionMode) -> Result<()> {
        if !required_perm.is_empty() {
            // TODO: Support permission check
            warn!("Semaphore doesn't support permission check now");
        }

        Ok(())
    }

    fn validate_sem_access(
        &self,
        set: &SemaphoreSet,
        required: PermissionMode,
        thread: &PosixThread,
    ) -> Result<()> {
        if required.is_empty()
            || set
                .permission()
                .allows(required.bits(), &thread.credentials())
        {
            return Ok(());
        }
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            self.owner.as_ref(),
            thread,
            CapSet::IPC_OWNER,
        ))
        .map_err(|_| Error::with_message(Errno::EACCES, "semaphore access is denied"))
    }

    pub(crate) fn set_sem_permission(
        &self,
        id: IpcId,
        entry: SemidDs,
        user_ns: &UserNamespace,
        thread: &PosixThread,
    ) -> Result<()> {
        self.sem_ids.with_mut(id, |set| {
            let euid = thread.credentials().euid();
            if euid != set.permission().uid() && euid != set.permission().cuid() {
                lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                    &self.owner,
                    thread,
                    CapSet::SYS_ADMIN,
                ))?;
            }
            set.set_permission(entry, user_ns)
        })?
    }

    /// Creates a new semaphore set and returns its ID.
    fn create_sem_set(
        &self,
        num_sems: usize,
        mode: u16,
        credentials: Credentials<ReadOp>,
    ) -> Result<IpcId> {
        self.sem_ids
            .insert_auto(|_| SemaphoreSet::new(IPC_PRIVATE, num_sems, mode, &credentials))
    }

    /// Calls `op` with the shared memory segment identified by `shmid`.
    pub fn with_shm_set<T, F>(
        &self,
        shmid: IpcId,
        required_perm: ShmPermissionMode,
        op: F,
    ) -> Result<T>
    where
        F: FnOnce(&ShmSet) -> Result<T>,
    {
        self.shm_ids.with(shmid, |shm_set| {
            self.validate_shm_set(shm_set, required_perm)?;
            op(shm_set)
        })?
    }

    /// Marks a shared memory segment for removal.
    ///
    /// A segment with active attachments remains addressable by its ID until
    /// the last detach. Linux allows a new `shmat` during this interval.
    pub fn mark_shm_set_for_removal<F>(&self, shmid: IpcId, may_remove: F) -> Result<()>
    where
        F: FnOnce(&ShmSet) -> Result<()>,
    {
        let mut shm_keys = self.shm_keys.write();
        let mut removed_key = None;
        self.shm_ids.remove_if(shmid, |shm_set| {
            may_remove(shm_set)?;
            if shm_set.is_marked_for_removal() {
                return_errno_with_message!(Errno::EINVAL, "the segment is already removed");
            }
            removed_key = Some(shm_set.permission().key());
            Ok(shm_set.mark_for_removal())
        })?;
        if let Some(key) = removed_key.filter(|key| *key != IPC_PRIVATE) {
            let removed_shmid = shm_keys.remove(&key);
            debug_assert_eq!(removed_shmid, Some(shmid));
        }
        Ok(())
    }

    /// Returns the existing shared memory segment or creates a new one.
    pub fn get_or_create_shm_set(
        &self,
        key: IpcKey,
        size: usize,
        flags: IpcFlags,
        mode: u16,
        pid: Pid,
        credentials: Credentials<ReadOp>,
    ) -> Result<IpcId> {
        if key == IPC_PRIVATE {
            return self.create_shm_set(size, mode, pid, credentials);
        }

        let mut shm_keys = self.shm_keys.write();
        if let Some(&shmid) = shm_keys.get(&key) {
            return self.shm_ids.with(shmid, |shm_set| {
                self.validate_shm_set(shm_set, ShmPermissionMode::from_requested_mode(mode))?;

                if flags.contains(IpcFlags::IPC_CREAT | IpcFlags::IPC_EXCL) {
                    return_errno_with_message!(
                        Errno::EEXIST,
                        "the segment already exists with IPC_EXCL"
                    );
                }

                if shm_set.size() < size {
                    return_errno_with_message!(Errno::EINVAL, "the segment is too small");
                }

                Ok(shmid)
            })?;
        }
        if !flags.contains(IpcFlags::IPC_CREAT) {
            return_errno_with_message!(Errno::ENOENT, "the key does not exist");
        }

        let shmid = self
            .shm_ids
            .insert_auto(|_| ShmSet::new(key, size, mode, pid, &credentials))?;
        let previous = shm_keys.insert(key, shmid);
        debug_assert!(previous.is_none());
        Ok(shmid)
    }

    fn validate_shm_set(&self, shm_set: &ShmSet, required_perm: ShmPermissionMode) -> Result<()> {
        if required_perm.is_empty() {
            return Ok(());
        }

        let current = current_thread!();
        let posix_thread = current.as_posix_thread().unwrap();
        if shm_set
            .permission()
            .allows(required_perm.bits(), &posix_thread.credentials())
            || lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                self.owner.as_ref(),
                posix_thread,
                CapSet::IPC_OWNER,
            ))
            .is_ok()
        {
            return Ok(());
        }

        return_errno_with_message!(
            Errno::EACCES,
            "the process does not have permission to access the shared memory segment"
        );
    }

    /// Returns the user namespace that owns this IPC namespace.
    pub fn owner(&self) -> &Arc<UserNamespace> {
        &self.owner
    }

    /// Creates a new shared memory segment and returns its ID.
    fn create_shm_set(
        &self,
        size: usize,
        mode: u16,
        pid: Pid,
        credentials: Credentials<ReadOp>,
    ) -> Result<IpcId> {
        self.shm_ids
            .insert_auto(|_| ShmSet::new(IPC_PRIVATE, size, mode, pid, &credentials))
    }

    /// Records an attachment of `shmid` at `addr` by the process `pid`.
    pub fn record_shm_attachment(&self, pid: Pid, addr: Vaddr, shmid: IpcId) {
        let previous = self.shm_attachments.write().insert((pid, addr), shmid);
        debug_assert!(previous.is_none());
    }

    /// Atomically claims and removes the attachment at `addr` for `pid`.
    pub fn take_shm_attachment(&self, pid: Pid, addr: Vaddr) -> Option<IpcId> {
        self.shm_attachments.write().remove(&(pid, addr))
    }

    /// Releases an attachment and destroys a removed segment after its last
    /// attachment is gone.
    pub fn release_shm_attachment(&self, shmid: IpcId, pid: Pid) -> Result<()> {
        self.shm_ids.remove_if(shmid, |shm_set| {
            let is_last = shm_set.detach(pid);
            Ok(is_last && shm_set.is_marked_for_removal())
        })?;
        Ok(())
    }
}

impl NsCommonOps for IpcNamespace {
    const TYPE: NsType = NsType::Ipc;

    fn owner_user_ns(&self) -> Option<&Arc<UserNamespace>> {
        Some(&self.owner)
    }

    fn parent(&self) -> Result<&Arc<Self>> {
        return_errno_with_message!(
            Errno::EINVAL,
            "an IPC namespace does not have a parent namespace"
        );
    }

    fn stashed_dentry(&self) -> &StashedDentry {
        &self.stashed_dentry
    }
}

// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicU64, Ordering};

use aster_rights::ReadOp;

use super::sem::{
    PendingBlocker, PendingOp, Semaphore, Status, WakeQueue, update_pending_alter, wake_const_ops,
};
use crate::{
    ipc::{IpcKey, IpcPerm, IpcPermission},
    prelude::*,
    process::{Credentials, Gid, SavedPid, Uid},
    time::clocks::RealTimeCoarseClock,
};

// The following constant values are derived from the default values in Linux.

/// Maximum number of semaphore sets.
pub(crate) const SEMMNI: usize = 32000;
/// Maximum number of semaphores per semaphore ID.
pub(crate) const SEMMSL: usize = 32000;
/// Maximum number of semaphores in all semaphore sets.
pub(crate) const SEMMNS: usize = SEMMNI * SEMMSL;
/// Maximum number of operations for semop.
pub(crate) const SEMOPM: usize = 500;
/// Maximum semaphore value.
pub(crate) const SEMVMX: i32 = 32767;
/// Maximum value that can be recorded for semaphore adjustment (SEM_UNDO).
pub(crate) const SEMAEM: i32 = SEMVMX;

#[derive(Debug)]
pub(crate) struct SemaphoreSet {
    pub(in crate::ipc) identity: Arc<()>,
    /// Number of semaphores in the set
    num_sems: usize,
    /// Inner
    inner: SpinLock<SemSetInner>,
    /// Semaphore permission
    permission: IpcPermission,
    /// Creation time or last modification via `semctl`
    sem_ctime: AtomicU64,
    /// Last `semop` time
    sem_otime: AtomicU64,
}

// In Linux, most popular 64-bit architectures except x86_64 adopt the same
// layout of `semid_ds`.
// Reference: <https://elixir.bootlin.com/linux/v6.16.9/A/ident/semid64_ds>.
#[cfg(target_arch = "x86_64")]
#[padding_struct]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct SemidDs {
    sem_perm: IpcPerm,
    sem_otime: u64,
    _unused1: u64,
    sem_ctime: u64,
    _unused2: u64,
    sem_nsems: u64,
    _unused3: u64,
    _unused4: u64,
}

/// The Linux `struct seminfo` used by `IPC_INFO` and `SEM_INFO`.
#[repr(C)]
#[derive(Clone, Copy, Pod)]
pub(crate) struct SemInfo {
    semmap: i32,
    semmni: i32,
    semmns: i32,
    semmnu: i32,
    semmsl: i32,
    semopm: i32,
    semume: i32,
    semusz: i32,
    semvmx: i32,
    semaem: i32,
}

impl SemInfo {
    pub(in crate::ipc) fn new(usage: Option<(i32, i32)>) -> Self {
        // For IPC_INFO, semusz is a legacy ABI constant and semaem is the undo limit.
        let (semusz, semaem) = usage.unwrap_or((20, SEMAEM));
        Self {
            semmap: SEMMNS as i32,
            semmni: SEMMNI as i32,
            semmns: SEMMNS as i32,
            semmnu: SEMMNS as i32,
            semmsl: SEMMSL as i32,
            semopm: SEMOPM as i32,
            semume: SEMOPM as i32,
            semusz,
            semvmx: SEMVMX,
            semaem,
        }
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[padding_struct]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct SemidDs {
    sem_perm: IpcPerm,
    sem_otime: u64,
    sem_ctime: u64,
    sem_nsems: u64,
    _unused3: u64,
    _unused4: u64,
}

#[derive(Debug)]
pub(super) struct SemSetInner {
    /// Semaphores
    pub(super) sems: Box<[Semaphore]>,
    /// Pending alter operations.
    pub(super) pending_alter: VecDeque<PendingOp>,
    /// Pending zeros operations.
    pub(super) pending_const: VecDeque<PendingOp>,
}

impl SemSetInner {
    pub(super) fn field_mut(
        &mut self,
    ) -> (
        &mut Box<[Semaphore]>,
        &mut VecDeque<PendingOp>,
        &mut VecDeque<PendingOp>,
    ) {
        (
            &mut self.sems,
            &mut self.pending_alter,
            &mut self.pending_const,
        )
    }
}

impl SemaphoreSet {
    /// Counts the number of pending operations waiting for the semaphore at `sem_num` to become
    /// zero.
    pub(crate) fn pending_zero_count(&self, sem_num: usize) -> Result<usize> {
        if sem_num >= self.num_sems {
            return Err(errno!(EINVAL, "the semaphore number is out of bounds"));
        }

        let inner = self.inner.lock();
        let count_const = inner
            .pending_const
            .iter()
            .filter(|op| op.blocker(&inner.sems) == Ok(PendingBlocker::Zero(sem_num)))
            .count();
        let count_alter = inner
            .pending_alter
            .iter()
            .filter(|op| op.blocker(&inner.sems) == Ok(PendingBlocker::Zero(sem_num)))
            .count();
        Ok(count_const + count_alter)
    }

    /// Counts the number of pending operations waiting for the semaphore at `sem_num` to be able to
    /// decrease by a certain amount.
    pub(crate) fn pending_decrease_count(&self, sem_num: usize) -> Result<usize> {
        if sem_num >= self.num_sems {
            return Err(errno!(EINVAL, "the semaphore number is out of bounds"));
        }

        let inner = self.inner.lock();
        let count = inner
            .pending_alter
            .iter()
            .filter(|op| op.blocker(&inner.sems) == Ok(PendingBlocker::Decrease(sem_num)))
            .count();
        Ok(count)
    }

    pub(crate) fn num_sems(&self) -> usize {
        self.num_sems
    }

    pub(in crate::ipc) fn otime_secs(&self) -> u64 {
        self.sem_otime.load(Ordering::Relaxed)
    }

    pub(in crate::ipc) fn ctime_secs(&self) -> u64 {
        self.sem_ctime.load(Ordering::Relaxed)
    }

    pub(crate) fn setval(&self, sem_num: usize, val: i32, pid: SavedPid) -> Result<()> {
        if !(0..=SEMVMX).contains(&val) {
            return Err(errno!(ERANGE, "the semaphore value exceeds SEMVMX"));
        }

        let mut inner = self.inner();
        let Some(sem) = inner.sems.get_mut(sem_num) else {
            return Err(errno!(EINVAL, "the semaphore number is out of bounds"));
        };

        sem.set_val(val);
        sem.set_latest_modified_pid(pid);
        self.update_ctime();
        let wake_queue = self.finish_set(&mut inner, val == 0);
        drop(inner);
        wake_queue.wake_all();

        Ok(())
    }

    pub(crate) fn getall(&self) -> Result<Vec<u16>> {
        let mut values = Vec::new();
        values
            .try_reserve_exact(self.num_sems)
            .map_err(|_| errno!(ENOMEM))?;
        values.extend(self.inner().sems.iter().map(|sem| sem.val() as u16));
        Ok(values)
    }

    pub(crate) fn setall(&self, values: &[u16], pid: SavedPid) -> Result<()> {
        debug_assert_eq!(values.len(), self.num_sems);
        if values.iter().any(|&value| i32::from(value) > SEMVMX) {
            return Err(errno!(ERANGE, "a semaphore value exceeds SEMVMX"));
        }

        let mut inner = self.inner();
        for (sem, &value) in inner.sems.iter_mut().zip(values) {
            sem.set_val(i32::from(value));
            sem.set_latest_modified_pid(pid.clone());
        }
        self.update_ctime();
        let wake_queue = self.finish_set(&mut inner, values.contains(&0));
        drop(inner);
        wake_queue.wake_all();
        Ok(())
    }

    pub(in crate::ipc) fn apply_undo(&self, owner: u64, pid: SavedPid) {
        let mut inner = self.inner();
        for sem in &mut inner.sems {
            sem.apply_undo(owner, pid.clone());
        }
        let wake_queue = self.finish_set(&mut inner, true);
        self.update_otime();
        drop(inner);
        wake_queue.wake_all();
    }

    fn finish_set(&self, inner: &mut SemSetInner, check_zero: bool) -> WakeQueue {
        let (sems, pending_alter, pending_const) = inner.field_mut();
        let mut wake_queue = WakeQueue::new();
        let mut has_completed_op = false;
        if check_zero {
            has_completed_op |= wake_const_ops(sems, pending_const, &mut wake_queue);
        }
        has_completed_op |=
            update_pending_alter(sems, pending_alter, pending_const, &mut wake_queue);

        if has_completed_op {
            self.update_otime();
        }
        wake_queue
    }

    pub(crate) fn get<T>(&self, sem_num: usize, func: fn(&Semaphore) -> T) -> Result<T> {
        let inner = self.inner();
        let Some(sem) = inner.sems.get(sem_num) else {
            return Err(errno!(EINVAL, "the semaphore number is out of bounds"));
        };

        let result = func(sem);
        Ok(result)
    }

    pub(crate) fn permission(&self) -> &IpcPermission {
        &self.permission
    }

    pub(in crate::ipc) fn set_permission(&mut self, entry: SemidDs) -> Result<()> {
        if entry.sem_perm.uid == u32::MAX || entry.sem_perm.gid == u32::MAX {
            return Err(errno!(EINVAL, "invalid IPC owner"));
        }
        let uid = Uid::new(entry.sem_perm.uid);
        let gid = Gid::new(entry.sem_perm.gid);
        self.permission.uid = uid;
        self.permission.gid = gid;
        self.permission.mode = entry.sem_perm.mode & 0o777;
        self.update_ctime();
        Ok(())
    }

    fn update_ctime(&self) {
        self.sem_ctime.store(
            RealTimeCoarseClock::get().read_time().as_secs(),
            Ordering::Relaxed,
        );
    }

    pub(super) fn update_otime(&self) {
        self.sem_otime.store(
            RealTimeCoarseClock::get().read_time().as_secs(),
            Ordering::Relaxed,
        );
    }

    pub(super) fn inner(&self) -> SpinLockGuard<'_, SemSetInner, ostd::sync::PreemptDisabled> {
        self.inner.lock()
    }

    pub(in crate::ipc) fn new(
        key: IpcKey,
        num_sems: usize,
        mode: u16,
        credentials: &Credentials<ReadOp>,
    ) -> Result<Self> {
        if num_sems == 0 {
            return Err(errno!(EINVAL, "the number of semaphores is zero"));
        }
        if num_sems > SEMMSL {
            return Err(errno!(EINVAL, "the number of semaphores exceeds SEMMSL"));
        }

        let mut sems = Vec::with_capacity(num_sems);
        for _ in 0..num_sems {
            sems.push(Semaphore::new(0));
        }

        let permission =
            IpcPermission::new_sem_perm(key, credentials.euid(), credentials.egid(), mode);

        Ok(Self {
            identity: Arc::new(()),
            num_sems,
            inner: SpinLock::new(SemSetInner {
                sems: sems.into_boxed_slice(),
                pending_alter: VecDeque::new(),
                pending_const: VecDeque::new(),
            }),
            permission,
            sem_ctime: AtomicU64::new(RealTimeCoarseClock::get().read_time().as_secs()),
            sem_otime: AtomicU64::new(0),
        })
    }

    pub(crate) fn semid_ds(&self) -> SemidDs {
        let ipc_perm = IpcPerm {
            key: self.permission.key().cast_unsigned(),
            uid: self.permission.uid().into(),
            gid: self.permission.gid().into(),
            cuid: self.permission.cuid().into(),
            cgid: self.permission.cguid().into(),
            mode: self.permission.mode(),
            ..IpcPerm::default()
        };

        SemidDs {
            sem_perm: ipc_perm,
            sem_otime: self.sem_otime.load(Ordering::Relaxed),
            sem_ctime: self.sem_ctime.load(Ordering::Relaxed),
            sem_nsems: self.num_sems as u64,
            ..SemidDs::default()
        }
    }
}

impl Drop for SemaphoreSet {
    fn drop(&mut self) {
        let inner = self.inner.get_mut();

        let pending_alter = &mut inner.pending_alter;
        for pending_alter in pending_alter.iter_mut() {
            pending_alter.set_status(Status::Removed);
            if let Some(waker) = pending_alter.waker() {
                waker.wake_up();
            }
        }
        pending_alter.clear();

        let pending_const = &mut inner.pending_const;
        for pending_const in pending_const.iter_mut() {
            pending_const.set_status(Status::Removed);
            if let Some(waker) = pending_const.waker() {
                waker.wake_up();
            }
        }
        pending_const.clear();
    }
}

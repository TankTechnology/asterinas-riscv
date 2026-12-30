// SPDX-License-Identifier: MPL-2.0

use core::{
    slice::Iter,
    sync::atomic::{AtomicU16, Ordering},
    time::Duration,
};

use atomic_integer_wrapper::define_atomic_version_of_integer_like_type;
use ostd::sync::{Waiter, Waker};

use super::{
    PermissionMode,
    sem_set::{SEMVMX, SemSetInner},
};
use crate::{
    ipc::{IpcFlags, IpcId, IpcNamespace},
    prelude::*,
    process::SavedPid,
};

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SemBuf {
    sem_num: u16,
    sem_op: i16,
    sem_flags: i16,
}

impl SemBuf {
    fn undo(&self) -> bool {
        IpcFlags::from_bits_truncate(self.sem_flags as u32).contains(IpcFlags::SEM_UNDO)
    }
}

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, TryFromInt)]
pub(super) enum Status {
    Normal = 0,
    Pending = 1,
    Removed = 2,

    // Errors
    ErrWouldBlock = 4,
    ErrValRange = 5,
}

impl From<Status> for u16 {
    fn from(value: Status) -> Self {
        value as u16
    }
}

define_atomic_version_of_integer_like_type!(Status, try_from = true, {
    struct AtomicStatus(AtomicU16);
});

/// A pending semaphore operation.
pub(super) struct PendingOp {
    sops: Vec<SemBuf>,
    status: Arc<AtomicStatus>,
    waker: Option<Arc<Waker>>,
    pid: SavedPid,
    undo_owner: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PendingBlocker {
    Zero(usize),
    Decrease(usize),
    NotBlock,
}

impl PendingOp {
    fn new(sops: Vec<SemBuf>, pid: SavedPid, undo_owner: Option<u64>) -> Self {
        Self {
            sops,
            status: Arc::new(AtomicStatus::new(Status::Pending)),
            waker: None,
            pid,
            undo_owner,
        }
    }

    pub(super) fn sops_iter(&self) -> Iter<'_, SemBuf> {
        self.sops.iter()
    }

    pub(super) fn set_status(&self, status: Status) {
        self.status.store(status, Ordering::Relaxed);
    }

    pub(super) fn waker(&self) -> Option<&Arc<Waker>> {
        self.waker.as_ref()
    }

    /// Returns the ID of the semaphore that the operation is blocked on, if there is one.
    ///
    /// The caller should provide `sems` whose size matches the number used to construct this
    /// `PendingOp`. Otherwise, this method may panic.
    pub(super) fn blocker(&self, sems: &[Semaphore]) -> Result<PendingBlocker, Status> {
        // Fast path: when all ops target distinct semaphores (e.g. 1-op or 2-op
        // ping-pong on sem 0 & sem 1), no provisional BTreeMap is needed.
        let distinct = self.sops.len() <= 1
            || (self.sops.len() == 2 && self.sops[0].sem_num != self.sops[1].sem_num);
        let mut provisional = BTreeMap::new();
        for op in self.sops.iter() {
            let sem_num = op.sem_num as usize;
            let sem = sems.get(sem_num).unwrap();
            let (val, mut adjustment) = if distinct {
                (
                    sem.val(),
                    if op.undo() {
                        self.undo_owner
                            .and_then(|id| sem.undo.get(&id).copied())
                            .unwrap_or(0)
                    } else {
                        0
                    },
                )
            } else {
                provisional.get(&sem_num).copied().unwrap_or_else(|| {
                    (
                        sem.val(),
                        if op.undo() {
                            self.undo_owner
                                .and_then(|id| sem.undo.get(&id).copied())
                                .unwrap_or(0)
                        } else {
                            0
                        },
                    )
                })
            };

            let flags = IpcFlags::from_bits_truncate(op.sem_flags as u32);

            // Zero condition
            if op.sem_op == 0 && val != 0 {
                if flags.contains(IpcFlags::IPC_NOWAIT) {
                    return Err(Status::ErrWouldBlock);
                }
                return Ok(PendingBlocker::Zero(sem_num));
            }

            if i32::from(op.sem_op) < -val {
                if flags.contains(IpcFlags::IPC_NOWAIT) {
                    return Err(Status::ErrWouldBlock);
                }
                return Ok(PendingBlocker::Decrease(sem_num));
            }
            let delta = i32::from(op.sem_op);
            if delta > SEMVMX - val {
                return Err(Status::ErrValRange);
            }
            if op.undo() {
                adjustment -= delta;
                if !(-super::sem_set::SEMAEM - 1..=super::sem_set::SEMAEM).contains(&adjustment) {
                    return Err(Status::ErrValRange);
                }
            }
            if !distinct {
                provisional.insert(sem_num, (val + delta, adjustment));
            }
        }

        Ok(PendingBlocker::NotBlock)
    }
}

impl Debug for PendingOp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PendingOp")
            .field("sops", &self.sops)
            .field("status", &(self.status.load(Ordering::Relaxed)))
            .field("pid", &self.pid)
            .finish()
    }
}

#[derive(Debug)]
pub(crate) struct Semaphore {
    val: i32,
    undo: BTreeMap<u64, i32>,
    /// The PID of the process that last modified the semaphore.
    ///
    /// This includes the following cases:
    /// - through `semop` with a zero or non-zero `sem_op`,
    /// - through `semctl` with `SETVAL` and `SETALL`, and
    /// - through `SEM_UNDO` on process exit.
    latest_modified_pid: SavedPid,
}

impl Semaphore {
    pub(super) fn set_val(&mut self, val: i32) {
        self.val = val;
        self.undo.clear();
    }

    pub(super) fn apply_undo(&mut self, owner: u64, pid: SavedPid) {
        if let Some(delta) = self.undo.remove(&owner)
            && delta != 0
        {
            self.val = (self.val + delta).clamp(0, SEMVMX);
            self.latest_modified_pid = pid;
        }
    }

    pub(crate) fn val(&self) -> i32 {
        self.val
    }

    pub(super) fn set_latest_modified_pid(&mut self, pid: SavedPid) {
        self.latest_modified_pid = pid;
    }

    pub(crate) fn latest_modified_pid(&self) -> &SavedPid {
        &self.latest_modified_pid
    }

    pub(super) fn new(val: i32) -> Self {
        Self {
            val,
            undo: BTreeMap::new(),
            latest_modified_pid: SavedPid::default(),
        }
    }
}

pub(crate) fn sem_op(
    sem_id: i32,
    sops: &[SemBuf],
    timeout: Option<Duration>,
    ipc_ns: &Arc<IpcNamespace>,
    ctx: &Context,
) -> Result<()> {
    if sem_id < 0 {
        return Err(errno!(EINVAL, "negative semaphore IDs are invalid"));
    }
    let max_num = sops
        .iter()
        .map(|op| op.sem_num)
        .max()
        .ok_or(Errno::EINVAL)?;
    // A well-formed SEM_UNDO request creates the task list even if lookup later fails.
    let undo = sops
        .iter()
        .any(SemBuf::undo)
        .then(|| ctx.posix_thread.sem_undo().get_or_create());
    let sem_id = IpcId::try_from(sem_id as u32).map_err(|_| errno!(EINVAL))?;
    let is_alter = check_alter_sop(&sops);

    let required_perm = if is_alter {
        PermissionMode::ALTER
    } else {
        PermissionMode::READ
    };

    enum SemOpResult {
        Completed {
            status: Status,
        },
        Pending {
            status: Arc<AtomicStatus>,
            waiter: Waiter,
        },
    }

    let sem_op_result = ipc_ns.with_semop_set(
        sem_id,
        max_num,
        undo.as_deref(),
        required_perm,
        ctx.posix_thread,
        |sem_set| {
            let mut inner = sem_set.inner();

            // Zero-allocation fast path for 1-op or 2-op distinct-semaphore
            // operations when no waiters are queued (covers `lat_sem`).
            let distinct_pair = sops.len() == 2 && sops[0].sem_num != sops[1].sem_num;
            if (sops.len() == 1 || distinct_pair)
                && inner.pending_alter.is_empty()
                && inner.pending_const.is_empty()
            {
                let mut can_apply = true;
                let mut immediate_err = None;
                for &op in sops {
                    let sem = &inner.sems[op.sem_num as usize];
                    let val = sem.val();
                    let delta = i32::from(op.sem_op);
                    if delta == 0 {
                        if val != 0 {
                            if IpcFlags::from_bits_truncate(op.sem_flags as u32)
                                .contains(IpcFlags::IPC_NOWAIT)
                            {
                                immediate_err = Some(Status::ErrWouldBlock);
                            }
                            can_apply = false;
                            break;
                        }
                    } else if delta < -val {
                        if IpcFlags::from_bits_truncate(op.sem_flags as u32)
                            .contains(IpcFlags::IPC_NOWAIT)
                        {
                            immediate_err = Some(Status::ErrWouldBlock);
                        }
                        can_apply = false;
                        break;
                    } else {
                        if delta > SEMVMX - val {
                            immediate_err = Some(Status::ErrValRange);
                            can_apply = false;
                            break;
                        }
                        if op.undo() {
                            let id = undo.as_ref().unwrap().id();
                            let cur_adj = sem.undo.get(&id).copied().unwrap_or(0);
                            let next_adj = cur_adj - delta;
                            if !(-super::sem_set::SEMAEM - 1..=super::sem_set::SEMAEM)
                                .contains(&next_adj)
                            {
                                immediate_err = Some(Status::ErrValRange);
                                can_apply = false;
                                break;
                            }
                        }
                    }
                }
                if let Some(status) = immediate_err {
                    return Ok(SemOpResult::Completed { status });
                }
                if can_apply {
                    let pid = ctx.process.saved_pid();
                    for &op in sops {
                        let sem = &mut inner.sems[op.sem_num as usize];
                        let delta = i32::from(op.sem_op);
                        if op.undo() && delta != 0 {
                            let id = undo.as_ref().unwrap().id();
                            let entry = sem.undo.entry(id).or_default();
                            *entry -= delta;
                        }
                        sem.val += delta;
                        sem.set_latest_modified_pid(pid.clone());
                    }
                    sem_set.update_otime();
                    return Ok(SemOpResult::Completed {
                        status: Status::Normal,
                    });
                }
            }

            let mut pending_op = PendingOp::new(
                sops.to_vec(),
                ctx.process.saved_pid(),
                undo.as_ref().map(|list| list.id()),
            );

            // Try to perform the operation without blocking
            if let Some(status) = perform_atomic_semop(&mut inner.sems, &mut pending_op) {
                if status != Status::Normal {
                    return Ok(SemOpResult::Completed { status });
                }

                let wake_queue = if is_alter {
                    do_smart_update(&mut inner, &pending_op)
                } else {
                    LinkedList::new()
                };

                sem_set.update_otime();
                drop(inner);

                for wake_op in wake_queue {
                    if let Some(waker) = wake_op.waker {
                        waker.wake_up();
                    }
                }

                return Ok(SemOpResult::Completed { status });
            }

            // Prepare to wait
            let status = pending_op.status.clone();
            let (waiter, waker) = Waiter::new_pair();
            pending_op.waker = Some(waker);

            // Insert the operation to the pending list
            if is_alter {
                inner.pending_alter.push_back(pending_op);
            } else {
                inner.pending_const.push_back(pending_op);
            }

            Ok(SemOpResult::Pending { status, waiter })
        },
    )?;

    fn map_status_to_result(status: Status, waiter_error: Option<Error>) -> Result<()> {
        match status {
            Status::Normal => Ok(()),
            Status::Removed => {
                return Err(errno!(EIDRM, "the semaphore set is removed"));
            }
            Status::Pending => {
                if let Some(err) = waiter_error
                    && err.error() == Errno::ETIME
                {
                    return Err(errno!(EAGAIN, "the time limit is reached"));
                } else {
                    return Err(errno!(
                        EINTR,
                        "the current thread is interrupted by a signal"
                    ));
                }
            }
            Status::ErrWouldBlock => {
                return Err(errno!(EAGAIN, "the semaphore operation would block"));
            }
            Status::ErrValRange => {
                return Err(errno!(ERANGE, "the semaphore value exceeds SEMVMX"));
            }
        }
    }

    let (waiter_result, status) = match sem_op_result {
        SemOpResult::Completed { status } => return map_status_to_result(status, None),
        SemOpResult::Pending { status, waiter } => {
            let result = waiter.pause_timeout(&timeout.as_ref().into());
            (result, status)
        }
    };

    if matches!(status.load(Ordering::Relaxed), Status::Pending) {
        // Remove and check again to avoid race conditions
        let _ = ipc_ns.with_sem_set(
            sem_id,
            PermissionMode::empty(),
            ctx.posix_thread,
            |sem_set| {
                let mut inner = sem_set.inner();
                let pending_ops = if is_alter {
                    &mut inner.pending_alter
                } else {
                    &mut inner.pending_const
                };
                // FIXME: This may be time-consuming
                pending_ops.retain(|op| !Arc::ptr_eq(&op.status, &status));

                Ok(())
            },
        );
    }

    map_status_to_result(status.load(Ordering::Relaxed), waiter_result.err())
}

/// Checks whether there is an operation that will change the value of a semaphore.
fn check_alter_sop(sops: &[SemBuf]) -> bool {
    sops.iter().any(|op| op.sem_op != 0)
}

/// Looks for operations that can be completed after an alteration operation and then completes
/// them.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.0.9/source/ipc/sem.c#L1029>
fn do_smart_update(inner: &mut SemSetInner, pending_op: &PendingOp) -> LinkedList<PendingOp> {
    let mut wake_queue = LinkedList::new();

    let (sems, pending_alter, pending_const) = inner.field_mut();

    if !pending_const.is_empty() {
        do_smart_wakeup_zero(sems, pending_const, pending_op, &mut wake_queue);
    }
    if !pending_alter.is_empty() {
        let _ = update_pending_alter(sems, pending_alter, pending_const, &mut wake_queue);
    }

    wake_queue
}

/// Looks for alteration operations that can be completed and then completes them.
///
/// This method returns whether at least one operation has been completed. The caller should update
/// the semaphore set's `otime`.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.0.9/source/ipc/sem.c#L949>
#[must_use]
pub(super) fn update_pending_alter(
    sems: &mut [Semaphore],
    pending_alter: &mut LinkedList<PendingOp>,
    pending_const: &mut LinkedList<PendingOp>,
    wake_queue: &mut LinkedList<PendingOp>,
) -> bool {
    let mut has_completed = false;

    let mut cursor = pending_alter.cursor_front_mut();
    while let Some(alter_op) = cursor.current() {
        let Some(status) = perform_atomic_semop(sems, alter_op) else {
            cursor.move_next();
            continue;
        };
        alter_op.set_status(status);

        let mut alter_op = cursor.remove_current_as_list().unwrap();
        if status != Status::Normal {
            wake_queue.append(&mut alter_op);
            continue;
        }
        has_completed = true;

        do_smart_wakeup_zero(sems, pending_const, alter_op.front().unwrap(), wake_queue);
        wake_queue.append(&mut alter_op);

        // Retry from the beginning since we've performed some alteration.
        cursor = pending_alter.cursor_front_mut();
    }

    has_completed
}

/// Wakes up pending tasks on constant operations if an alteration operation made those constant
/// operations possible to complete.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.0.9/source/ipc/sem.c#L893>
fn do_smart_wakeup_zero(
    sems: &mut [Semaphore],
    pending_const: &mut LinkedList<PendingOp>,
    pending_op: &PendingOp,
    wake_queue: &mut LinkedList<PendingOp>,
) {
    for sop in pending_op.sops_iter() {
        if sems.get(sop.sem_num as usize).unwrap().val == 0 {
            let _ = wake_const_ops(sems, pending_const, wake_queue);
            return;
        }
    }
}

/// Wakes up pending tasks on constant operations if they can be completed.
///
/// This method returns whether at least one operation has been completed. The caller should update
/// the semaphore set's `otime`.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.0.9/source/ipc/sem.c#L854>
#[must_use]
pub(super) fn wake_const_ops(
    sems: &mut [Semaphore],
    pending_const: &mut LinkedList<PendingOp>,
    wake_queue: &mut LinkedList<PendingOp>,
) -> bool {
    let mut has_completed = false;

    let mut cursor = pending_const.cursor_front_mut();
    while let Some(const_op) = cursor.current() {
        if let Some(status) = perform_atomic_semop(sems, const_op) {
            has_completed |= status == Status::Normal;
            const_op.set_status(status);
            wake_queue.append(&mut cursor.remove_current_as_list().unwrap());
        } else {
            cursor.move_next();
        }
    }

    has_completed
}

/// Performs atomic semaphore operations.
///
/// 1. Return `Some(Status::Normal)` if all the operations succeed.
/// 2. Return `None` if the caller needs to wait.
/// 3. Return `Some(error_status)` if the operations cause an error.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.0.9/source/ipc/sem.c#L719>
fn perform_atomic_semop(sems: &mut [Semaphore], pending_op: &mut PendingOp) -> Option<Status> {
    match pending_op.blocker(sems) {
        Ok(PendingBlocker::NotBlock) => (),
        Ok(PendingBlocker::Zero(_) | PendingBlocker::Decrease(_)) => return None,
        Err(status) => return Some(status),
    }

    // Success, do operation
    for op in pending_op.sops_iter() {
        let sem = &mut sems[op.sem_num as usize];
        let delta = i32::from(op.sem_op);
        if op.undo() && delta != 0 {
            let id = pending_op.undo_owner.unwrap();
            let value = sem.undo.entry(id).or_default();
            *value -= delta;
            if *value == 0 {
                sem.undo.remove(&id);
            }
        }
        sem.val += delta;
        sem.latest_modified_pid = pending_op.pid.clone();
    }

    Some(Status::Normal)
}

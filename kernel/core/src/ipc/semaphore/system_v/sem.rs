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

/// Inline storage for up to 2 `SemBuf` operations (avoiding heap allocation
/// in the common 1-op and 2-op ping-pong cases).
#[derive(Debug)]
enum InlineSops {
    Inline { buf: [SemBuf; 2], len: u8 },
    Heap(Vec<SemBuf>),
}

impl InlineSops {
    fn from_slice(sops: &[SemBuf]) -> Self {
        if sops.len() <= 2 {
            let mut buf = [SemBuf::new_zeroed(); 2];
            buf[..sops.len()].copy_from_slice(sops);
            Self::Inline {
                buf,
                len: sops.len() as u8,
            }
        } else {
            Self::Heap(sops.to_vec())
        }
    }

    fn as_slice(&self) -> &[SemBuf] {
        match self {
            Self::Inline { buf, len } => &buf[..usize::from(*len)],
            Self::Heap(vec) => vec.as_slice(),
        }
    }
}

/// Zero-allocation stack-backed queue of wakers to notify after dropping locks.
pub(super) struct WakeQueue {
    inline: [Option<Arc<Waker>>; 8],
    inline_len: usize,
    overflow: Vec<Arc<Waker>>,
}

impl WakeQueue {
    pub(super) const fn new() -> Self {
        Self {
            inline: [const { None }; 8],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    fn push(&mut self, waker: Option<Arc<Waker>>) {
        let Some(waker) = waker else {
            return;
        };
        if self.inline_len < self.inline.len() {
            self.inline[self.inline_len] = Some(waker);
            self.inline_len += 1;
        } else {
            self.overflow.push(waker);
        }
    }

    pub(super) fn wake_all(mut self) {
        for slot in self.inline[..self.inline_len].iter_mut() {
            if let Some(waker) = slot.take() {
                waker.wake_up();
            }
        }
        for waker in self.overflow {
            waker.wake_up();
        }
    }
}

/// A pending semaphore operation.
pub(super) struct PendingOp {
    sops: InlineSops,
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
    fn new(sops: &[SemBuf], pid: SavedPid, undo_owner: Option<u64>) -> Self {
        Self {
            sops: InlineSops::from_slice(sops),
            status: Arc::new(AtomicStatus::new(Status::Pending)),
            waker: None,
            pid,
            undo_owner,
        }
    }

    pub(super) fn sops_slice(&self) -> &[SemBuf] {
        self.sops.as_slice()
    }

    pub(super) fn sops_iter(&self) -> Iter<'_, SemBuf> {
        self.sops.as_slice().iter()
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
        let sops = self.sops.as_slice();
        // Fast path: when all ops target distinct semaphores (e.g. 1-op or 2-op
        // ping-pong on sem 0 & sem 1), no provisional BTreeMap is needed.
        let distinct = sops.len() <= 1 || (sops.len() == 2 && sops[0].sem_num != sops[1].sem_num);
        let mut provisional = BTreeMap::new();
        for op in sops.iter() {
            let sem_num = op.sem_num as usize;
            let sem = sems.get(sem_num).unwrap();
            let (val, mut adjustment) = if distinct {
                (
                    sem.val(),
                    if op.undo() {
                        self.undo_owner.map(|id| sem.undo_adj(id)).unwrap_or(0)
                    } else {
                        0
                    },
                )
            } else {
                provisional.get(&sem_num).copied().unwrap_or_else(|| {
                    (
                        sem.val(),
                        if op.undo() {
                            self.undo_owner.map(|id| sem.undo_adj(id)).unwrap_or(0)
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
    /// Inline single-owner `SEM_UNDO` cache to avoid `BTreeMap` node
    /// allocations/frees in single-process or ping-pong `semop(..., SEM_UNDO)`.
    inline_undo: Option<(u64, i32)>,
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
        self.inline_undo = None;
        self.undo.clear();
    }

    pub(super) fn undo_adj(&self, owner: u64) -> i32 {
        if let Some((id, adj)) = self.inline_undo
            && id == owner
        {
            return adj;
        }
        self.undo.get(&owner).copied().unwrap_or(0)
    }

    pub(super) fn add_undo_adj(&mut self, owner: u64, delta: i32) {
        match self.inline_undo {
            Some((id, adj)) if id == owner => {
                let next = adj - delta;
                if next == 0 {
                    self.inline_undo = None;
                } else {
                    self.inline_undo = Some((id, next));
                }
            }
            None if self.undo.is_empty() => {
                let next = -delta;
                if next != 0 {
                    self.inline_undo = Some((owner, next));
                }
            }
            _ => {
                let entry = self.undo.entry(owner).or_default();
                *entry -= delta;
                if *entry == 0 {
                    self.undo.remove(&owner);
                }
            }
        }
    }

    pub(super) fn apply_undo(&mut self, owner: u64, pid: SavedPid) {
        let delta = if let Some((id, adj)) = self.inline_undo
            && id == owner
        {
            self.inline_undo = None;
            Some(adj)
        } else {
            self.undo.remove(&owner)
        };
        if let Some(delta) = delta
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
            inline_undo: None,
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
            wake_queue: WakeQueue,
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
            // operations (covers both uncontended and contended `lat_sem`).
            let distinct_pair = sops.len() == 2 && sops[0].sem_num != sops[1].sem_num;
            if sops.len() == 1 || distinct_pair {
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
                            let cur_adj = sem.undo_adj(id);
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
                    return Ok(SemOpResult::Completed {
                        status,
                        wake_queue: WakeQueue::new(),
                    });
                }
                if can_apply {
                    let pid = ctx.process.saved_pid();
                    for &op in sops {
                        let sem = &mut inner.sems[op.sem_num as usize];
                        let delta = i32::from(op.sem_op);
                        if op.undo() && delta != 0 {
                            let id = undo.as_ref().unwrap().id();
                            sem.add_undo_adj(id, delta);
                        }
                        sem.val += delta;
                        sem.set_latest_modified_pid(pid.clone());
                    }
                    let mut wake_queue = WakeQueue::new();
                    if is_alter
                        && (!inner.pending_const.is_empty() || !inner.pending_alter.is_empty())
                    {
                        do_smart_update_slice(&mut inner, sops, &mut wake_queue);
                    }
                    sem_set.update_otime();
                    return Ok(SemOpResult::Completed {
                        status: Status::Normal,
                        wake_queue,
                    });
                }
            }

            let mut pending_op = PendingOp::new(
                sops,
                ctx.process.saved_pid(),
                undo.as_ref().map(|list| list.id()),
            );

            // Try to perform the operation without blocking
            if let Some(status) = perform_atomic_semop(&mut inner.sems, &mut pending_op) {
                if status != Status::Normal {
                    return Ok(SemOpResult::Completed {
                        status,
                        wake_queue: WakeQueue::new(),
                    });
                }

                let mut wake_queue = WakeQueue::new();
                if is_alter {
                    do_smart_update_slice(&mut inner, pending_op.sops_slice(), &mut wake_queue);
                }

                sem_set.update_otime();

                return Ok(SemOpResult::Completed { status, wake_queue });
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
        SemOpResult::Completed { status, wake_queue } => {
            wake_queue.wake_all();
            return map_status_to_result(status, None);
        }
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
fn do_smart_update_slice(inner: &mut SemSetInner, sops: &[SemBuf], wake_queue: &mut WakeQueue) {
    let (sems, pending_alter, pending_const) = inner.field_mut();

    if !pending_const.is_empty() {
        do_smart_wakeup_zero_slice(sems, pending_const, sops, wake_queue);
    }
    if !pending_alter.is_empty() {
        let _ = update_pending_alter(sems, pending_alter, pending_const, wake_queue);
    }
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
    pending_alter: &mut VecDeque<PendingOp>,
    pending_const: &mut VecDeque<PendingOp>,
    wake_queue: &mut WakeQueue,
) -> bool {
    let mut has_completed = false;

    let mut idx = 0;
    while idx < pending_alter.len() {
        let Some(status) = perform_atomic_semop(sems, &mut pending_alter[idx]) else {
            idx += 1;
            continue;
        };
        let mut alter_op = pending_alter.remove(idx).unwrap();
        alter_op.set_status(status);
        let waker = alter_op.waker.take();

        if status != Status::Normal {
            wake_queue.push(waker);
            continue;
        }
        has_completed = true;

        if !pending_const.is_empty() {
            do_smart_wakeup_zero_slice(sems, pending_const, alter_op.sops_slice(), wake_queue);
        }
        wake_queue.push(waker);

        // Retry from the beginning since we've performed some alteration.
        idx = 0;
    }

    has_completed
}

/// Wakes up pending tasks on constant operations if an alteration operation made those constant
/// operations possible to complete.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.0.9/source/ipc/sem.c#L893>
fn do_smart_wakeup_zero_slice(
    sems: &mut [Semaphore],
    pending_const: &mut VecDeque<PendingOp>,
    sops: &[SemBuf],
    wake_queue: &mut WakeQueue,
) {
    for sop in sops {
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
    pending_const: &mut VecDeque<PendingOp>,
    wake_queue: &mut WakeQueue,
) -> bool {
    let mut has_completed = false;

    let mut idx = 0;
    while idx < pending_const.len() {
        if let Some(status) = perform_atomic_semop(sems, &mut pending_const[idx]) {
            has_completed |= status == Status::Normal;
            let mut const_op = pending_const.remove(idx).unwrap();
            const_op.set_status(status);
            wake_queue.push(const_op.waker.take());
        } else {
            idx += 1;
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
            sem.add_undo_adj(id, delta);
        }
        sem.val += delta;
        sem.latest_modified_pid = pending_op.pid.clone();
    }

    Some(Status::Normal)
}

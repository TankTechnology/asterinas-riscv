// SPDX-License-Identifier: MPL-2.0

use core::fmt;

use ostd::sync::{RwMutexWriteGuard, WaitQueue, Waiter, Waker};
pub(crate) use range::{FileRange, OFFSET_MAX};
use range::{FileRangeChange, OverlapWith};

use crate::{prelude::*, process::Pid};

mod range;

/// Identifies the owner domain of a [`RangeLock`].
///
/// POSIX locks are owned by a file table, whereas OFD locks are owned by an open
/// file description. The `is_ofd` tag keeps the two namespaces disjoint and lets
/// conflict rules distinguish them even in the same process.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct RangeLockOwner {
    id: usize,
    is_ofd: bool,
}

impl RangeLockOwner {
    pub(in crate::fs) fn from_address(address: usize) -> Self {
        Self {
            id: address,
            is_ofd: false,
        }
    }

    pub(crate) fn ofd_from_address(address: usize) -> Self {
        Self {
            id: address,
            is_ofd: true,
        }
    }

    pub(crate) fn is_ofd(&self) -> bool {
        self.is_ofd
    }
}

/// The metadata of a POSIX advisory file range lock.
#[derive(Clone, Debug)]
struct RangeLock {
    /// File-table identity that owns the lock.
    owner: RangeLockOwner,
    /// PID associated with this lock.
    pid: Pid,
    /// Type of the lock: `F_RDLCK` (read lock), `F_WRLCK` (write lock), or `F_UNLCK` (unlock).
    type_: RangeLockType,
    /// Range of the lock which specifies the portion of the file being locked.
    range: FileRange,
}

/// Represents a POSIX advisory file range lock in the kernel.
/// Contains metadata about the lock and the processes waiting for it.
/// The lock is associated with a specific range of the file.
pub(crate) struct RangeLockItem {
    /// The lock data including its properties.
    lock: RangeLock,
    /// Waiters that are being blocked by this lock.
    waitqueue: Arc<WaitQueue>,
}

impl RangeLockItem {
    /// Creates a new range lock instance.
    ///
    /// The new instance will be associated with the current process and the given lock owner.
    pub(crate) fn new(
        owner: RangeLockOwner,
        pid: Pid,
        type_: RangeLockType,
        range: FileRange,
    ) -> Self {
        let lock = RangeLock {
            owner,
            pid,
            type_,
            range,
        };
        Self {
            lock,
            waitqueue: Arc::new(WaitQueue::new()),
        }
    }

    /// Returns the file-table identity that owns the lock.
    pub(crate) fn owner(&self) -> RangeLockOwner {
        self.lock.owner
    }

    /// Sets the file-table identity that owns the lock.
    pub(crate) fn set_owner(&mut self, owner: RangeLockOwner) {
        self.lock.owner = owner;
    }

    /// Returns the process ID reported for the lock.
    pub(crate) fn pid(&self) -> Pid {
        self.lock.pid
    }

    /// Sets the process ID reported for the lock.
    pub(crate) fn set_pid(&mut self, pid: Pid) {
        self.lock.pid = pid;
    }

    /// Returns the type of the lock (READ/WRITE/UNLOCK)
    pub(crate) fn type_(&self) -> RangeLockType {
        self.lock.type_
    }

    /// Sets the type of the lock to the specified type
    pub(crate) fn set_type(&mut self, type_: RangeLockType) {
        self.lock.type_ = type_;
    }

    /// Returns the range of the lock
    pub(crate) fn range(&self) -> FileRange {
        self.lock.range
    }

    /// Sets the range of the lock to the specified range
    pub(crate) fn set_range(&mut self, range: FileRange) {
        self.lock.range = range;
    }

    /// Checks if this lock conflicts with another lock
    /// Returns true if there is a conflict, otherwise false
    pub(crate) fn conflict_with(&self, other: &Self) -> bool {
        // If the ranges do not overlap, they do not conflict.
        if self.overlap_with(other).is_none() {
            return false;
        }
        // Two read locks do not conflict.
        if self.type_() != RangeLockType::WriteLock && other.type_() != RangeLockType::WriteLock {
            return false;
        }
        // Same-kind locks with the same owner do not conflict: POSIX locks of one
        // file table, or OFD locks of one open file description. POSIX and OFD
        // locks never share an owner domain, so they always conflict with each
        // other when ranges overlap and at least one is a write lock.
        if self.owner().is_ofd() == other.owner().is_ofd() && self.owner() == other.owner() {
            return false;
        }
        true
    }

    /// Checks if this lock overlaps with another lock
    /// Returns an Option that contains the overlap details if they overlap
    pub(crate) fn overlap_with(&self, other: &Self) -> Option<OverlapWith> {
        self.range().overlap_with(&other.range())
    }

    /// Merges the range of this lock with another lock's range
    /// If the merge fails, it will trigger a panic
    pub(crate) fn merge_with(&mut self, other: &Self) {
        self.lock
            .range
            .merge(&other.range())
            .expect("merge range failed");
    }

    /// Returns the starting position of the lock range
    pub(crate) fn start(&self) -> usize {
        self.range().start()
    }

    /// Returns the ending position of the lock range
    pub(crate) fn end(&self) -> usize {
        self.range().end()
    }

    /// Sets a new starting position for the lock range
    /// If the range shrinks, it will wake all waiting processes
    pub(crate) fn set_start(&mut self, new_start: usize) {
        let change = self
            .lock
            .range
            .set_start(new_start)
            .expect("invalid new start");
        if let FileRangeChange::Shrunk = change {
            self.waitqueue.wake_all();
        }
    }

    /// Sets a new ending position for the lock range
    /// If the range shrinks, it will wake all waiting processes
    pub(crate) fn set_end(&mut self, new_end: usize) {
        let change = self.lock.range.set_end(new_end).expect("invalid new end");
        if let FileRangeChange::Shrunk = change {
            self.waitqueue.wake_all();
        }
    }
}

/// Implements the drop trait for RangeLockItem
/// Ensures that all waiting processes are woken when this item goes out of scope
impl Drop for RangeLockItem {
    fn drop(&mut self) {
        self.waitqueue.wake_all();
    }
}

/// Implements the Debug trait for RangeLockItem
/// Customizes the output when the item is printed in debug mode
impl Debug for RangeLockItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RangeLock")
            .field("owner", &self.owner())
            .field("pid", &self.pid())
            .field("type_", &self.type_())
            .field("range", &self.range())
            .finish()
    }
}

/// Implements the Clone trait for RangeLockItem
/// Allows creating a copy of the item with the same properties
impl Clone for RangeLockItem {
    fn clone(&self) -> Self {
        Self {
            lock: self.lock.clone(),
            waitqueue: self.waitqueue.clone(),
        }
    }
}

/// List of File POSIX advisory range locks.
///
/// Rule of ordering:
/// Locks are sorted by file-table owner, then by the starting offset.
///
/// Rule of merging:
/// Adjacent and overlapping locks with same owner and type will be merged.
///
/// Rule of updating:
/// New locks with different type will replace or split the overlapping locks
/// if they have same owner.
pub(crate) struct RangeLockList {
    inner: RwMutex<Vec<RangeLockItem>>,
    // Lock ordering: `inner` before `wait_graph`; never acquire `inner` while
    // holding `wait_graph`.
    wait_graph: Mutex<BTreeMap<RangeLockOwner, BTreeSet<RangeLockOwner>>>,
}

impl RangeLockList {
    pub(crate) fn new() -> Self {
        Self {
            inner: RwMutex::new(Vec::new()),
            wait_graph: Mutex::new(BTreeMap::new()),
        }
    }

    /// Test whether `lock` may be set.
    ///
    /// If there is a conflict, return the conflicting lock.
    /// Otherwise, return a lock with type `Unlock`.
    pub(crate) fn test_lock(&self, lock: RangeLockItem) -> RangeLockItem {
        debug!("test_lock with RangeLock: {:?}", lock);
        let mut req_lock = lock.clone();
        let list = self.inner.read();
        for existing_lock in list.iter() {
            if lock.conflict_with(existing_lock) {
                req_lock.set_owner(existing_lock.owner());
                req_lock.set_pid(existing_lock.pid());
                req_lock.set_type(existing_lock.type_());
                req_lock.set_range(existing_lock.range());
                return req_lock;
            }
        }
        req_lock.set_type(RangeLockType::Unlock);
        req_lock
    }

    /// Attempts to set a lock on the file.
    ///
    /// If no conflicting locks exist, the lock is set and the function returns `Ok(())`.
    /// If a conflicting lock exists:
    /// - If waker is not `None`, it is added to the conflicting lock's waitqueue, and the function returns `EAGAIN`.
    /// - If waker is `None`, the function returns `EAGAIN`.
    fn try_set_lock(&self, req_lock: &RangeLockItem, waker: Option<&Arc<Waker>>) -> Result<()> {
        let mut list = self.inner.write();
        if let Some(conflict_lock) = list.iter().find(|l| req_lock.conflict_with(l)) {
            if let Some(waker) = waker {
                let requester = req_lock.owner();
                let blocker = conflict_lock.owner();
                let mut graph = self.wait_graph.lock();
                // A requester waits on at most one blocker at a time. Replacing
                // any previous edge prevents stale blockers accumulated across
                // `pause_until` retries from forming phantom deadlock cycles.
                graph.remove(&requester);
                if requester != blocker && owners_reach(&graph, &blocker, &requester) {
                    return Err(errno!(EDEADLK, "file lock request would cause a deadlock"));
                }
                graph.entry(requester).or_default().insert(blocker);
                conflict_lock.waitqueue.enqueue(waker.clone());
            }
            Err(errno!(EAGAIN, "the file is locked"))
        } else {
            // Clear outgoing wait edges while `list` is still write-locked. If
            // cleared only after `set_lock` returns, another CPU could observe
            // this owner holding a lock in `list` while its stale wait edge is
            // still in `graph`, yielding a phantom EDEADLK cycle.
            self.wait_graph.lock().remove(&req_lock.owner());
            Self::insert_lock_into_list(&mut list, req_lock);
            Ok(())
        }
    }

    /// Sets a lock on the file.
    ///
    /// If the lock is non-blocking and there is a conflict, return `Err(Errno::EAGAIN)`.
    /// Otherwise, block the current process until the lock can be set or it is interrupted by a signal.
    pub(crate) fn set_lock(&self, req_lock: &RangeLockItem, is_nonblocking: bool) -> Result<()> {
        debug!(
            "set_lock with RangeLock: {:?}, is_nonblocking: {}",
            req_lock, is_nonblocking
        );
        if is_nonblocking {
            self.try_set_lock(req_lock, None)
        } else {
            // Fast path: avoid allocating `Waiter`/`Waker` and touching the global
            // deadlock graph when the lock is immediately available.
            match self.try_set_lock(req_lock, None) {
                Err(err) if err.error() == Errno::EAGAIN => {}
                res => return res,
            }
            let _wait_guard = WaitGraphGuard {
                list: self,
                owner: req_lock.owner(),
            };
            let (waiter, waker) = Waiter::new_pair();
            waiter.pause_until(|| {
                let result = self.try_set_lock(req_lock, Some(&waker));
                if result.is_err_and(|err| err.error() == Errno::EAGAIN) {
                    None
                } else {
                    Some(result)
                }
            })?
        }
    }

    /// Insert a lock into the list.
    fn insert_lock_into_list(
        list: &mut RwMutexWriteGuard<Vec<RangeLockItem>>,
        lock: &RangeLockItem,
    ) {
        let first_same_owner_idx = match list.iter().position(|lk| lk.owner() == lock.owner()) {
            Some(idx) => idx,
            None => {
                // Can't find existing locks with same owner.
                list.push(lock.clone());
                return;
            }
        };
        // Insert the lock at the start position with same owner, may breaking
        // the rules of RangeLockList.
        // We will handle the inserted lock with next one to adjust the list to
        // obey the rules.
        list.insert(first_same_owner_idx, lock.clone());
        let mut pre_idx = first_same_owner_idx;
        let mut next_idx = pre_idx + 1;
        loop {
            if next_idx >= list.len() {
                break;
            }

            let (left, right) = list.split_at_mut(next_idx);
            let pre_lock = &mut left[pre_idx];
            let next_lock = &mut right[0];

            if next_lock.owner() != pre_lock.owner() {
                break;
            }
            if next_lock.type_() == pre_lock.type_() {
                // Same type
                if pre_lock.end() < next_lock.start() {
                    break;
                } else if next_lock.end() < pre_lock.start() {
                    list.swap(pre_idx, next_idx);
                    pre_idx += 1;
                    next_idx += 1;
                } else {
                    // Merge adjacent or overlapping locks
                    next_lock.merge_with(pre_lock);
                    list.remove(pre_idx);
                }
            } else {
                // Different type
                if pre_lock.end() <= next_lock.start() {
                    break;
                } else if next_lock.end() <= pre_lock.start() {
                    list.swap(pre_idx, next_idx);
                    pre_idx += 1;
                    next_idx += 1;
                } else {
                    // Split overlapping locks
                    let overlap_with = pre_lock.overlap_with(next_lock).unwrap();
                    match overlap_with {
                        OverlapWith::ToLeft => {
                            next_lock.set_start(pre_lock.end());
                            break;
                        }
                        OverlapWith::InMiddle => {
                            let right_lk = {
                                let mut r_lk = next_lock.clone();
                                r_lk.set_start(pre_lock.end());
                                r_lk
                            };
                            next_lock.set_end(pre_lock.start());
                            list.swap(pre_idx, next_idx);
                            list.insert(next_idx + 1, right_lk);
                            break;
                        }
                        OverlapWith::ToRight => {
                            next_lock.set_end(pre_lock.start());
                            list.swap(pre_idx, next_idx);
                            pre_idx += 1;
                            next_idx += 1;
                        }
                        OverlapWith::Includes => {
                            // New lock can replace the old one
                            list.remove(next_idx);
                        }
                    }
                }
            }
        }
    }

    /// Unlock the lock.
    ///
    /// The lock will be removed from the list.
    /// Adjacent locks will be merged if they have the same owner and type.
    /// Overlapping locks will be split or merged if they have the same owner.
    pub(crate) fn unlock(&self, lock: &RangeLockItem) {
        debug!("unlock with RangeLock: {:?}", lock);
        let mut list = self.inner.write();
        let mut skipped = 0;
        while let Some(idx) = list
            .iter()
            .skip(skipped)
            .position(|lk| lk.owner() == lock.owner())
        {
            // (idx + skipped) is the original position in list
            let idx = idx + skipped;
            let existing_lock = &mut list[idx];

            let overlap_with = match lock.overlap_with(existing_lock) {
                Some(overlap) => overlap,
                None => {
                    skipped = idx + 1;
                    continue;
                }
            };

            match overlap_with {
                OverlapWith::ToLeft => {
                    existing_lock.set_start(lock.end());
                    break;
                }
                OverlapWith::InMiddle => {
                    // Split the lock
                    let right_lk = {
                        let mut r_lk = existing_lock.clone();
                        r_lk.set_start(lock.end());
                        r_lk
                    };
                    existing_lock.set_end(lock.start());
                    list.insert(idx + 1, right_lk);
                    break;
                }
                OverlapWith::ToRight => {
                    existing_lock.set_end(lock.start());
                    skipped = idx + 1;
                }
                OverlapWith::Includes => {
                    // The lock can be deleted from the list
                    list.remove(idx);
                    skipped = idx;
                }
            }
        }
    }

    /// Removes all locks belonging to `owner`.
    pub(crate) fn unlock_all(&self, owner: RangeLockOwner) {
        let mut list = self.inner.write();
        list.retain(|lock| lock.owner() != owner);
    }
}

impl Default for RangeLockList {
    fn default() -> Self {
        Self::new()
    }
}

struct WaitGraphGuard<'a> {
    list: &'a RangeLockList,
    owner: RangeLockOwner,
}

impl Drop for WaitGraphGuard<'_> {
    fn drop(&mut self) {
        let mut graph = self.list.wait_graph.lock();
        graph.remove(&self.owner);
        for targets in graph.values_mut() {
            targets.remove(&self.owner);
        }
        graph.retain(|_, targets| !targets.is_empty());
    }
}

fn owners_reach(
    graph: &BTreeMap<RangeLockOwner, BTreeSet<RangeLockOwner>>,
    start: &RangeLockOwner,
    goal: &RangeLockOwner,
) -> bool {
    if start == goal {
        return true;
    }
    let mut visited = BTreeSet::new();
    let mut stack = alloc::vec![*start];
    while let Some(current) = stack.pop() {
        if !visited.insert(current) {
            continue;
        }
        if let Some(targets) = graph.get(&current) {
            for next in targets {
                if next == goal {
                    return true;
                }
                if !visited.contains(next) {
                    stack.push(*next);
                }
            }
        }
    }
    false
}

/// Type of file range lock, aligned with Linux kernel.
/// F_RDLCK = 0, F_WRLCK = 1, F_UNLCK = 2,
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, TryFromInt)]
pub(crate) enum RangeLockType {
    ReadLock = 0,
    WriteLock = 1,
    Unlock = 2,
}

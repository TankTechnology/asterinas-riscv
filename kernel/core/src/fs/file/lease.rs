// SPDX-License-Identifier: MPL-2.0

//! File leases and admission of conflicting opens on the same inode.

use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use ostd::sync::{LocalIrqDisabled, WaitQueue};

use super::{FileLike, file_table::RawFileDesc};
use crate::{
    fs::vfs::{inode::Inode, inode_ext::InodeExt},
    prelude::*,
    time::{clocks::MonotonicClock, timer::Timeout, wait::ManagedTimeout},
};

const BREAK_TIME: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, Debug, Eq, PartialEq, TryFromInt)]
#[repr(i32)]
pub(crate) enum LeaseType {
    Read = 0,
    Write = 1,
    Unlock = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OpenKind {
    Read,
    Write,
    Execute,
}

const FAST_READ_ID: usize = usize::MAX;

/// One admitted use of a regular inode. Duplicated descriptors share the
/// permit and the lease because they share the open file description.
#[derive(Debug)]
pub(crate) struct OpenPermit {
    inode: Arc<dyn Inode>,
    kind: OpenKind,
    id: AtomicUsize,
}

impl OpenPermit {
    pub(crate) fn acquire(
        inode: &Arc<dyn Inode>,
        kind: OpenKind,
        nonblocking: bool,
    ) -> Result<Self> {
        let leases = inode.fs_lock_context_or_init().leases();
        if kind == OpenKind::Read && !leases.has_leases.load(Ordering::Acquire) {
            leases.fast_readers.fetch_add(1, Ordering::AcqRel);
            if !leases.has_leases.load(Ordering::Acquire) {
                return Ok(Self {
                    inode: inode.clone(),
                    kind,
                    id: AtomicUsize::new(FAST_READ_ID),
                });
            }
            leases.fast_readers.fetch_sub(1, Ordering::Release);
        }
        let id = leases.admit(kind, nonblocking)?;
        Ok(Self {
            inode: inode.clone(),
            kind,
            id: AtomicUsize::new(id),
        })
    }

    pub(crate) fn set_lease(
        &self,
        mode: LeaseType,
        file: Weak<dyn FileLike>,
        fd: RawFileDesc,
    ) -> Result<()> {
        let leases = self.inode.fs_lock_context_or_init().leases();
        let mut id = self.id.load(Ordering::Acquire);
        if id == FAST_READ_ID {
            id = leases.promote_fast_reader(&self.id)?;
        }
        leases.set(id, self.kind, mode, LeaseNotice { file, fd })
    }

    pub(crate) fn lease_type(&self) -> LeaseType {
        let id = self.id.load(Ordering::Acquire);
        if id == FAST_READ_ID {
            return LeaseType::Unlock;
        }
        let mut state = self.inode.fs_lock_context_or_init().leases().state.lock();
        state.expire(now());
        state
            .leases
            .get(&id)
            .map_or(LeaseType::Unlock, Lease::target_type)
    }
}

impl Drop for OpenPermit {
    fn drop(&mut self) {
        let context = self.inode.fs_lock_context_or_init().leases();
        let id = *self.id.get_mut();
        if id == FAST_READ_ID {
            context.fast_readers.fetch_sub(1, Ordering::Release);
            return;
        }
        let removed = {
            let mut state = context.state.lock();
            match self.kind {
                OpenKind::Read => state.readers -= 1,
                OpenKind::Write => state.writers -= 1,
                OpenKind::Execute => state.executors -= 1,
            }
            let removed = if state.leases.is_empty() {
                None
            } else {
                let r = state.leases.remove(&id);
                if r.is_some() {
                    state.changed();
                    if state.leases.is_empty() {
                        context.has_leases.store(false, Ordering::Release);
                    }
                }
                r
            };
            removed
        };
        if removed.is_some() {
            context.waiting.wake_all();
        }
    }
}

pub(crate) struct LeaseContext {
    // A last reference can be released in atomic context. File-owner locks
    // and signal delivery are taken only after releasing this lock.
    state: SpinLock<OpenState, LocalIrqDisabled>,
    waiting: WaitQueue,
    has_leases: AtomicBool,
    fast_readers: AtomicUsize,
}

impl LeaseContext {
    pub(crate) fn new() -> Self {
        Self {
            state: SpinLock::new(OpenState::default()),
            waiting: WaitQueue::new(),
            has_leases: AtomicBool::new(false),
            fast_readers: AtomicUsize::new(0),
        }
    }

    fn promote_fast_reader(&self, slot: &AtomicUsize) -> Result<usize> {
        let mut state = self.state.lock();
        let cur = slot.load(Ordering::Relaxed);
        if cur != FAST_READ_ID {
            return Ok(cur);
        }
        let id = state.register(OpenKind::Read)?;
        slot.store(id, Ordering::Release);
        self.fast_readers.fetch_sub(1, Ordering::Release);
        Ok(id)
    }

    fn admit(&self, kind: OpenKind, nonblocking: bool) -> Result<usize> {
        loop {
            let (notices, generation, deadline) = {
                let mut state = self.state.lock();
                if (kind == OpenKind::Write && state.executors != 0)
                    || (kind == OpenKind::Execute && state.writers != 0)
                {
                    return Err(errno!(ETXTBSY, "the executable has a conflicting use"));
                }
                if state.leases.is_empty() {
                    return state.register(kind);
                }

                let now = now();
                state.expire(now);
                let mut notices = Vec::new();
                let mut deadline = None;
                for lease in state.leases.values_mut() {
                    if kind != OpenKind::Write && lease.mode != LeaseType::Write {
                        continue;
                    }
                    if kind == OpenKind::Write {
                        if lease.unlock_deadline.is_none() {
                            lease.unlock_deadline = Some(now.saturating_add(BREAK_TIME));
                            notices.push(lease.notice.clone());
                        }
                    } else if lease.unlock_deadline.is_none() && lease.downgrade_deadline.is_none()
                    {
                        lease.downgrade_deadline = Some(now.saturating_add(BREAK_TIME));
                        notices.push(lease.notice.clone());
                    }
                    let expires = if kind == OpenKind::Write {
                        lease.unlock_deadline
                    } else {
                        earliest(lease.unlock_deadline, lease.downgrade_deadline)
                    };
                    deadline = earliest(deadline, expires);
                }
                match deadline {
                    Some(deadline) => (notices, state.generation, deadline),
                    None => return state.register(kind),
                }
            };
            for notice in notices {
                if let Some(file) = notice.file.upgrade() {
                    file.common().owner().notify_message(notice.fd);
                }
            }
            if nonblocking {
                return Err(errno!(EAGAIN, "a file lease conflicts with this open"));
            }
            let timeout = ManagedTimeout::new_with_manager(
                Timeout::When(deadline),
                MonotonicClock::timer_manager(),
            );
            let result = self.waiting.pause_until_or_timeout(
                || (self.state.lock().generation != generation).then_some(()),
                timeout,
            );
            match result {
                Ok(()) => (),
                Err(err) if err.error() == Errno::ETIME => (),
                Err(err) if err.error() == Errno::EINTR => {
                    return Err(Error::new(Errno::ERESTARTSYS));
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn set(&self, id: usize, kind: OpenKind, mode: LeaseType, notice: LeaseNotice) -> Result<()> {
        let removed = {
            let mut state = self.state.lock();
            state.expire(now());
            let old = if mode == LeaseType::Unlock {
                Some(
                    state
                        .leases
                        .remove(&id)
                        .ok_or_else(|| Error::new(Errno::EAGAIN))?,
                )
            } else {
                // Publish `has_leases = true` before checking `fast_readers` so any
                // concurrent `OpenPermit::acquire` either sees `has_leases == true`
                // and falls back to `admit()`, or has already incremented `fast_readers`.
                let prev_has_leases = self.has_leases.swap(true, Ordering::AcqRel);
                let total_readers = state.readers + self.fast_readers.load(Ordering::Acquire);
                if (mode == LeaseType::Read && state.writers != 0)
                    || (mode == LeaseType::Write
                        && (state.writers != usize::from(kind == OpenKind::Write)
                            || total_readers != usize::from(kind == OpenKind::Read)
                            || state.executors != 0))
                    || state.leases.iter().any(|(&holder, entry)| {
                        holder != id
                            && (mode == LeaseType::Write || entry.unlock_deadline.is_some())
                    })
                {
                    if !prev_has_leases && state.leases.is_empty() {
                        self.has_leases.store(false, Ordering::Release);
                    }
                    return Err(errno!(
                        EAGAIN,
                        "the requested lease conflicts with another use"
                    ));
                }
                let mut next = Lease {
                    mode,
                    unlock_deadline: None,
                    downgrade_deadline: None,
                    notice,
                };
                if let Some(previous) = state.leases.get(&id) {
                    next.unlock_deadline = previous.unlock_deadline;
                    if mode == LeaseType::Write {
                        next.downgrade_deadline = previous.downgrade_deadline;
                    }
                }
                state.leases.insert(id, next)
            };
            state.changed();
            self.has_leases
                .store(!state.leases.is_empty(), Ordering::Release);
            old
        };
        drop(removed);
        self.waiting.wake_all();
        Ok(())
    }
}

#[derive(Default)]
struct OpenState {
    readers: usize,
    writers: usize,
    executors: usize,
    next_id: usize,
    generation: u64,
    leases: BTreeMap<usize, Lease>,
}

impl OpenState {
    fn register(&mut self, kind: OpenKind) -> Result<usize> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or_else(|| Error::new(Errno::ENFILE))?;
        match kind {
            OpenKind::Read => self.readers += 1,
            OpenKind::Write => self.writers += 1,
            OpenKind::Execute => self.executors += 1,
        }
        Ok(id)
    }

    fn changed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    fn expire(&mut self, now: Duration) {
        let mut changed = false;
        self.leases.retain(|_, lease| {
            if lease.unlock_deadline.is_some_and(|time| time <= now) {
                changed = true;
                return false;
            }
            if lease.downgrade_deadline.is_some_and(|time| time <= now) {
                lease.downgrade_deadline = None;
                lease.mode = LeaseType::Read;
                changed = true;
            }
            true
        });
        if changed {
            self.changed();
        }
    }
}

struct Lease {
    mode: LeaseType,
    unlock_deadline: Option<Duration>,
    downgrade_deadline: Option<Duration>,
    notice: LeaseNotice,
}

impl Lease {
    fn target_type(&self) -> LeaseType {
        if self.unlock_deadline.is_some() {
            LeaseType::Unlock
        } else if self.downgrade_deadline.is_some() {
            LeaseType::Read
        } else {
            self.mode
        }
    }
}

#[derive(Clone)]
struct LeaseNotice {
    file: Weak<dyn FileLike>,
    fd: RawFileDesc,
}

fn earliest(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        _ => a.or(b),
    }
}

fn now() -> Duration {
    MonotonicClock::get().read_time()
}

// SPDX-License-Identifier: MPL-2.0

//! State shared by all references to a file description.

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicUsize, Ordering};

use super::{AtomicStatusFlags, FileLike, StatusFlags, file_handle::StatusFlagsUpdate};
use crate::{
    events::{IoEvents, Observer},
    fs::vfs::{inode_ext::InodeExt, path::Path, range_lock::RangeLockOwner},
    prelude::*,
    process::{
        Pid, Process, Uid, check_sigpending_limit,
        posix_thread::AsPosixThread,
        signal::{
            PollAdaptor,
            c_types::siginfo_t,
            constants::{
                SI_SIGIO, SIGBUS, SIGCHLD, SIGFPE, SIGILL, SIGIO, SIGSEGV, SIGSYS, SIGTRAP,
            },
            sig_num::SigNum,
            signals::{kernel::KernelSignal, raw::RawSignal},
        },
    },
    thread::work_queue,
};

/// Common fields for a file description.
///
/// This type is intended to collect state that belongs to the file description rather than to a
/// specific file descriptor.
pub struct FileCommon {
    path: Path,
    status_flags: AtomicStatusFlags,
    owner: FileOwner,
    ofd_lock_id: usize,
    /// The lease this open file description holds, if any.
    ///
    /// Linux keeps leases on the inode; this port keeps them on the open file
    /// description, which is enough for the `fcntl(2)` lease commands that are
    /// supported. Lease breaks (`SIGIO` + a blocking `open`) are not
    /// implemented, so a conflicting `open` does not wait for the holder.
    lease_type: AtomicU16,
}

static NEXT_OFD_LOCK_ID: AtomicUsize = AtomicUsize::new(1);

/// `F_UNLCK`, the value `F_GETLEASE` returns when no lease is held.
pub const LEASE_UNLCK: u16 = 2;

impl FileCommon {
    /// Creates common state for a file description.
    pub fn new(path: Path, status_flags: StatusFlags) -> Self {
        Self {
            path,
            status_flags: AtomicStatusFlags::new(status_flags),
            owner: FileOwner::new(),
            ofd_lock_id: NEXT_OFD_LOCK_ID.fetch_add(1, Ordering::Relaxed),
            lease_type: AtomicU16::new(LEASE_UNLCK),
        }
    }

    /// Returns the lease held on this file description (`F_GETLEASE`).
    pub fn lease_type(&self) -> u16 {
        self.lease_type.load(Ordering::Relaxed)
    }

    /// Sets the lease held on this file description (`F_SETLEASE`).
    pub fn set_lease_type(&self, lease: u16) {
        self.lease_type.store(lease, Ordering::Relaxed);
    }

    /// Returns the path associated with the file description.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the current file status flags.
    pub fn status_flags(&self) -> StatusFlags {
        self.status_flags.load(Ordering::Relaxed)
    }

    /// Returns whether the file description is in non-blocking mode.
    pub fn is_nonblocking(&self) -> bool {
        self.status_flags().contains(StatusFlags::O_NONBLOCK)
    }

    /// Atomically updates the file status flags.
    pub(super) fn update_status_flags(&self, file: &dyn FileLike, update: StatusFlagsUpdate) {
        if !update.affects(StatusFlags::O_ASYNC) {
            self.apply_status_flags(update);
            return;
        }

        let mut owner_guard = self.owner.inner.lock();
        if let Some(owner) = owner_guard.as_mut() {
            if update.flags().contains(StatusFlags::O_ASYNC) {
                owner.register_observer(file);
            } else {
                owner.unregister_observer();
            }
        }
        self.apply_status_flags(update);
    }

    fn apply_status_flags(&self, update: StatusFlagsUpdate) {
        self.status_flags
            .update(Ordering::Relaxed, Ordering::Relaxed, |status_flags| {
                update.apply(status_flags)
            });
    }

    /// Returns the asynchronous I/O signal owner.
    pub fn owner(&self) -> &FileOwner {
        &self.owner
    }

    /// Returns the owner shared by all descriptors of this open file description.
    pub fn ofd_lock_owner(&self) -> RangeLockOwner {
        RangeLockOwner::from_open_file_description(self.ofd_lock_id)
    }
}

impl Drop for FileCommon {
    fn drop(&mut self) {
        if let Some(lock_list) = self
            .path
            .inode()
            .fs_lock_context()
            .map(|context| context.range_lock_list())
        {
            lock_list.unlock_all(self.ofd_lock_owner());
        }
    }
}

/// The process that receives asynchronous I/O signals for a file description.
pub struct FileOwner {
    inner: Mutex<Option<Owner>>,
    notification_signal: AtomicU8,
}

impl FileOwner {
    /// Creates an owner state with no process assigned.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            notification_signal: AtomicU8::new(0),
        }
    }

    /// Returns the process ID of the current owner.
    pub fn pid(&self) -> Option<Pid> {
        self.inner.lock().as_ref().map(|owner| owner.pid)
    }

    pub(super) fn set(&self, file: &dyn FileLike, owner: Option<&Arc<Process>>, ctx: &Context) {
        let mut owner_guard = self.inner.lock();
        *owner_guard = None;

        let Some(process) = owner else {
            return;
        };

        let mut owner = Owner::new(process, ctx);
        if file.status_flags().contains(StatusFlags::O_ASYNC) {
            owner.register_observer(file);
        }
        *owner_guard = Some(owner);
    }

    /// Installs a directory watch and its default process owner as one operation.
    pub(crate) fn install_directory_owner(
        &self,
        file: &dyn FileLike,
        ctx: &Context,
        update: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut owner_guard = self.inner.lock();
        update()?;
        if owner_guard.is_none() {
            let mut owner = Owner::new(&ctx.process, ctx);
            if file.status_flags().contains(StatusFlags::O_ASYNC) {
                owner.register_observer(file);
            }
            *owner_guard = Some(owner);
        }
        Ok(())
    }

    pub(crate) fn notification_signal(&self) -> u8 {
        self.notification_signal.load(Ordering::Relaxed)
    }

    pub(crate) fn set_notification_signal(&self, signal: u8) {
        self.notification_signal.store(signal, Ordering::Relaxed);
    }

    pub(crate) fn notify_message(&self, fd: i32) {
        let (process, ruid, euid) = {
            let guard = self.inner.lock();
            let Some(owner) = guard.as_ref() else {
                return;
            };
            (owner.process.clone(), owner.ruid, owner.euid)
        };
        let signum = self.notification_signal();
        work_queue::submit_work_func(
            move || {
                let Some(process) = process.upgrade().filter(|p| !p.status().is_zombie()) else {
                    return;
                };
                let main = process.main_thread();
                let Some(thread) = main.as_posix_thread() else {
                    return;
                };
                let cred = thread.credentials();
                if !euid.is_root()
                    && ![cred.ruid(), cred.suid()].contains(&ruid)
                    && ![cred.ruid(), cred.suid()].contains(&euid)
                {
                    return;
                }
                if signum != 0 {
                    const POLL_MSG: i32 = 3;
                    const MESSAGE_BAND: i64 = 0x441;
                    let signal = SigNum::from_u8(signum);
                    let code = if [SIGILL, SIGFPE, SIGSEGV, SIGBUS, SIGTRAP, SIGCHLD, SIGSYS]
                        .contains(&signal)
                    {
                        SI_SIGIO
                    } else {
                        POLL_MSG
                    };
                    let mut info = siginfo_t::new(signal, code);
                    info.set_poll_fields(MESSAGE_BAND, fd);
                    let signal = RawSignal::new(info);
                    if check_sigpending_limit(thread, &signal).is_ok() {
                        process.enqueue_signal(Box::new(signal));
                        return;
                    }
                }
                process.enqueue_signal(Box::new(KernelSignal::new(SIGIO)));
            },
            work_queue::WorkPriority::High,
        );
    }
}

impl Default for FileOwner {
    fn default() -> Self {
        Self::new()
    }
}

struct Owner {
    pid: Pid,
    process: Weak<Process>,
    ruid: Uid,
    euid: Uid,
    poller: Option<PollAdaptor<OwnerObserver>>,
}

impl Owner {
    fn new(process: &Arc<Process>, ctx: &Context) -> Self {
        let cred = ctx.posix_thread.credentials();
        Self {
            pid: process.pid(),
            process: Arc::downgrade(process),
            ruid: cred.ruid(),
            euid: cred.euid(),
            poller: None,
        }
    }

    fn register_observer(&mut self, file: &dyn FileLike) {
        if self.poller.is_some() {
            return;
        }

        let mut poller = PollAdaptor::with_observer(OwnerObserver::new(self.process.clone()));
        file.poll(IoEvents::IN | IoEvents::OUT, Some(poller.as_handle_mut()));
        self.poller = Some(poller);
    }

    fn unregister_observer(&mut self) {
        self.poller = None;
    }
}

struct OwnerObserver {
    owner: Weak<Process>,
}

impl OwnerObserver {
    fn new(owner: Weak<Process>) -> Self {
        Self { owner }
    }
}

impl Observer<IoEvents> for OwnerObserver {
    fn on_events(&self, _events: &IoEvents) {
        crate::process::enqueue_signal_async(self.owner.clone(), SIGIO);
    }
}

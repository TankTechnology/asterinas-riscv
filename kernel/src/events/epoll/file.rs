// SPDX-License-Identifier: MPL-2.0

use core::{
    borrow::Borrow,
    fmt::Display,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use keyable_arc::KeyableWeak;
use ostd::sync::Mutex as OstdMutex;

use super::{
    EpollCtl, EpollEvent, EpollFlags,
    entry::{Entry, EntryKey, ReadySet},
};
use crate::{
    events::IoEvents,
    fs::{
        file::{
            AccessMode, CreationFlags, FileCommon, FileLike, StatusFlags,
            file_table::{FdFlags, FileDesc, get_file_fast},
        },
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::{
        posix_thread::ThreadLocal,
        signal::{PollHandle, Pollable},
    },
    util::ioctl::RawIoctl,
};

/// A file-like object that provides epoll API.
///
/// Conceptually, we maintain two lists: one consists of all interesting files,
/// which can be managed by the epoll ctl commands; the other are for ready files,
/// which are files that have some events. A epoll wait only needs to iterate the
/// ready list and poll each file to see if the file is ready for the interesting
/// I/O.
///
/// To maintain the ready list, we need to monitor interesting events that happen
/// on the files. To do so, the `EpollFile` registers itself as an `Observer` to
/// the monotored files. Thus, we can add a file to the ready list when an interesting
/// event happens on the file.
/// Serializes epoll-to-epoll structure walks.
///
/// A cycle check walks the interest entries of other epoll sets, so two
/// concurrent `EPOLL_CTL_ADD`s of opposite direction could each hold their own
/// interest lock and wait for the other's. Linux keeps a global `epmutex` for
/// exactly this; the lock below is its equivalent. It is taken before the
/// per-file interest lock and is the only place that takes two interest locks.
static LOOP_CHECK: OstdMutex<()> = OstdMutex::new(());

pub struct EpollFile {
    // All interesting entries.
    interest: Mutex<BTreeSet<EntryHolder>>,
    /// The nesting depth of this epoll set, including itself.
    ///
    /// Linux bounds the chain of epoll sets (`EPOLL_MAX_NESTS`); adding an
    /// epoll set that already has the maximum depth must fail with `ELOOP`.
    depth: AtomicUsize,
    // A set of ready entries.
    //
    // Keep this in a separate `Arc` to avoid dropping `EpollFile` in the observer callback, which
    // may cause deadlocks.
    ready: Arc<ReadySet>,
    /// The common state for this epoll file.
    common: FileCommon,
}

impl EpollFile {
    /// Creates a new epoll file.
    pub fn new() -> Arc<Self> {
        let pseudo_path = AnonInodeFs::new_path(|_| "anon_inode:[eventpoll]".to_string());

        Arc::new(Self {
            interest: Mutex::new(BTreeSet::new()),
            depth: AtomicUsize::new(1),
            ready: Arc::new(ReadySet::new()),
            common: FileCommon::new(pseudo_path, StatusFlags::empty()),
        })
    }

    /// Controls the interest list of the epoll file.
    pub fn control(&self, thread_local: &ThreadLocal, cmd: &EpollCtl) -> Result<()> {
        let fd = match cmd {
            EpollCtl::Add(fd, ..) => *fd,
            EpollCtl::Del(fd) => *fd,
            EpollCtl::Mod(fd, ..) => *fd,
        };

        let mut file_table = thread_local.borrow_file_table_mut();
        let file = get_file_fast!(&mut file_table, fd).into_owned();
        drop(file_table);

        match *cmd {
            EpollCtl::Add(fd, ep_event, ep_flags) => {
                self.add_interest(fd, file, ep_event, ep_flags)
            }
            EpollCtl::Del(fd) => self.del_interest(fd, Arc::downgrade(&file).into()),
            EpollCtl::Mod(fd, ep_event, ep_flags) => {
                self.mod_interest(fd, file, ep_event, ep_flags)
            }
        }
    }

    fn add_interest(
        &self,
        fd: FileDesc,
        file: Arc<dyn FileLike>,
        ep_event: EpollEvent,
        ep_flags: EpollFlags,
    ) -> Result<()> {
        self.warn_unsupported_flags(&ep_flags);

        // Serialize structure walks so the cycle check below can take another
        // epoll set's interest lock without forming a lock cycle.
        let _loop_guard = LOOP_CHECK.lock();

        // Add the new entry to the interest list and start monitoring its events
        let ready_entry = {
            let mut interest = self.interest.lock();

            if let Some(child) = file.downcast_ref::<EpollFile>() {
                if core::ptr::eq(child, self) {
                    return_errno_with_message!(Errno::ELOOP, "an epoll set cannot watch itself");
                }
                // Adding an epoll set that already watches this one (directly or
                // through a chain) would create a cycle of sets monitoring each
                // other; Linux reports ELOOP and so do we (`epoll_ctl05`).
                let target: *const EpollFile = self;
                if child.reaches(target, &mut Vec::new()) {
                    return_errno_with_message!(
                        Errno::ELOOP,
                        "the added epoll set already watches this one"
                    );
                }

                // `LTP`'s epoll_ctl04 builds a chain of `EPOLL_MAX_NESTS`
                // sets and requires the next addition to fail.
                const EPOLL_MAX_NESTS: usize = 5;
                let child_depth = child.depth.load(Ordering::Relaxed);
                if child_depth + 1 > EPOLL_MAX_NESTS {
                    return_errno_with_message!(
                        Errno::ELOOP,
                        "the epoll nesting depth limit has been reached"
                    );
                }
                self.depth.fetch_max(child_depth + 1, Ordering::Relaxed);
            }

            if interest.contains(&EntryKey::from((fd, &file))) {
                return_errno_with_message!(
                    Errno::EEXIST,
                    "the file is already in the interest list"
                );
            }

            let entry = Entry::new(fd, Arc::downgrade(&file).into(), self.ready.clone());
            let events = entry.update(ep_event, ep_flags);

            let ready_entry = if !events.is_empty() {
                Some(entry.clone())
            } else {
                None
            };

            let inserted = interest.insert(entry.into());
            assert!(inserted);

            ready_entry
        };

        // Add the new entry to the ready list if the file is ready
        if let Some(entry) = ready_entry {
            self.ready.push(entry.observer());
        }

        Ok(())
    }

    /// Returns whether `target` is reachable from this epoll set through the
    /// epoll sets it watches, i.e. whether adding this set to `target` would
    /// close a cycle.
    ///
    /// The walk collects each set's entries under its interest lock and drops
    /// the lock before recursing; `visited` bounds the walk even if the
    /// structure somehow already contains a cycle.
    fn reaches(&self, target: *const EpollFile, visited: &mut Vec<*const EpollFile>) -> bool {
        if core::ptr::eq(self, target) {
            return true;
        }

        let this: *const EpollFile = self;
        if visited.contains(&this) {
            return false;
        }
        visited.push(this);

        let watched: Vec<_> = {
            let interest = self.interest.lock();
            interest
                .iter()
                .map(|EntryHolder(entry)| entry.file_weak().clone())
                .collect()
        };

        for weak in watched {
            let Some(file) = weak.upgrade() else {
                continue;
            };
            if let Some(child) = file.downcast_ref::<EpollFile>() {
                if child.reaches(target, visited) {
                    return true;
                }
            }
        }

        false
    }

    fn del_interest(&self, fd: FileDesc, file: KeyableWeak<dyn FileLike>) -> Result<()> {
        // If this epoll entry is in the ready list, then we should delete it.
        // But unfortunately, deleting an entry from the ready list has a
        // complexity of O(N).
        //
        // To optimize performance, we postpone the actual deletion to the time
        // when the ready list is scanned in `EpolFile::wait`. This can be done
        // because the strong reference count will reach zero and `Weak::upgrade`
        // will fail.

        if !self.interest.lock().remove(&EntryKey::from((fd, file))) {
            return_errno_with_message!(Errno::ENOENT, "the file is not in the interest list");
        }

        Ok(())
    }

    fn mod_interest(
        &self,
        fd: FileDesc,
        file: Arc<dyn FileLike>,
        new_ep_event: EpollEvent,
        new_ep_flags: EpollFlags,
    ) -> Result<()> {
        self.warn_unsupported_flags(&new_ep_flags);

        // Update the epoll entry
        let ready_entry = {
            let interest = self.interest.lock();

            let EntryHolder(entry) =
                interest.get(&EntryKey::from((fd, &file))).ok_or_else(|| {
                    Error::with_message(Errno::ENOENT, "the file is not in the interest list")
                })?;
            let events = entry.update(new_ep_event, new_ep_flags);

            if !events.is_empty() {
                Some(entry.clone())
            } else {
                None
            }
        };

        // Add the updated entry to the ready list if the file is ready
        if let Some(entry) = ready_entry {
            self.ready.push(entry.observer());
        }

        Ok(())
    }

    /// Waits for interesting events happen on the files in the interest list
    /// of the epoll file.
    ///
    /// This method blocks until either some interesting events happen or
    /// the timeout expires or a signal arrives. The first case returns
    /// `Ok(events)`, where `events` is a `Vec` containing at most `max_events`
    /// number of `EpollEvent`s. The second and third case returns errors.
    ///
    /// When `max_events` equals to zero, the method returns when the timeout
    /// expires or a signal arrives.
    pub fn wait(&self, max_events: usize, timeout: Option<&Duration>) -> Result<Vec<EpollEvent>> {
        let mut ep_events = Vec::new();
        self.wait_with(max_events, timeout, |event| ep_events.push(event))?;
        Ok(ep_events)
    }

    pub fn wait_with<F>(
        &self,
        max_events: usize,
        timeout: Option<&Duration>,
        mut push_event: F,
    ) -> Result<usize>
    where
        F: FnMut(EpollEvent),
    {
        let mut count = 0usize;

        self.wait_events(IoEvents::IN, timeout, || {
            self.pop_multi_ready_with(max_events, &mut count, &mut push_event);

            if count == 0 {
                return Err(Error::with_message(
                    Errno::EAGAIN,
                    "there are no available events",
                ));
            }

            Ok(())
        })?;

        Ok(count)
    }

    fn pop_multi_ready_with<F>(&self, max_events: usize, count: &mut usize, push_event: &mut F)
    where
        F: FnMut(EpollEvent),
    {
        let mut pop_iter = self.ready.lock_pop();

        loop {
            if *count >= max_events {
                break;
            }

            // Since we're holding `pop_guard` (in `pop_iter`), no one else can pop the entries
            // from the ready list. This guarantees that `next` will pop the ready entries we see
            // when `pop_multi_ready` starts executing, so that such entries are never duplicated.
            let Some(entry) = pop_iter.next() else {
                break;
            };

            // Poll the events. If the file is dead, we will remove the entry.
            let Some((ep_event, is_still_ready)) = entry.poll() else {
                // We're removing entries whose files are dead. This can only fail if user programs
                // remove the entry at the same time, and we run into some race conditions.
                //
                // However, this has very limited impact because we will never remove a wrong entry. So
                // the error can be silently ignored.
                let _ = self.del_interest(entry.fd(), entry.file_weak().clone());
                continue;
            };

            // Save the event in the caller's sink, if any.
            if let Some(event) = ep_event {
                push_event(event);
                *count += 1;
            }

            // Add the entry back to the ready list, if necessary.
            if is_still_ready {
                self.ready.push(entry.observer());
            }
        }
    }

    fn warn_unsupported_flags(&self, flags: &EpollFlags) {
        if flags.intersects(EpollFlags::EXCLUSIVE | EpollFlags::WAKE_UP) {
            warn!("{:?} contains unsupported flags", flags);
        }
    }
}

impl Pollable for EpollFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.ready.poll(mask, poller)
    }
}

// Implement the common methods required by FileHandle
impl FileLike for EpollFile {
    fn ioctl(&self, _raw_ioctl: RawIoctl) -> Result<i32> {
        return_errno_with_message!(Errno::ENOTTY, "epoll files do not support ioctl");
    }

    fn access_mode(&self) -> AccessMode {
        // Reference: <https://elixir.bootlin.com/linux/v7.0/source/fs/eventpoll.c#L2191>.
        AccessMode::O_RDWR
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo {
            inner: Arc<EpollFile>,
            fd_flags: FdFlags,
        }

        impl Display for FdInfo {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                let mut flags =
                    self.inner.common.status_flags().bits() | self.inner.access_mode() as u32;
                if self.fd_flags.contains(FdFlags::CLOEXEC) {
                    flags |= CreationFlags::O_CLOEXEC.bits();
                }

                writeln!(f, "pos:\t{}", 0)?;
                writeln!(f, "flags:\t0{:o}", flags)?;
                writeln!(f, "mnt_id:\t{}", AnonInodeFs::mount_node().id())?;
                writeln!(f, "ino:\t{}", AnonInodeFs::shared_inode().ino())?;
                for entry in self.inner.interest.lock().iter() {
                    writeln!(f, "{}", entry.0)?;
                }

                Ok(())
            }
        }

        Box::new(FdInfo {
            inner: self,
            fd_flags,
        })
    }
}

struct EntryHolder(Arc<Entry>);

impl PartialOrd for EntryHolder {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for EntryHolder {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.0.key().cmp(other.0.key())
    }
}
impl PartialEq for EntryHolder {
    fn eq(&self, other: &Self) -> bool {
        self.0.key().eq(other.0.key())
    }
}
impl Eq for EntryHolder {}

impl Borrow<EntryKey> for EntryHolder {
    fn borrow(&self) -> &EntryKey {
        self.0.key()
    }
}

impl From<Arc<Entry>> for EntryHolder {
    fn from(value: Arc<Entry>) -> Self {
        Self(value)
    }
}

impl Drop for EntryHolder {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

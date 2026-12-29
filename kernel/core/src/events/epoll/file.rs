// SPDX-License-Identifier: MPL-2.0

use core::{borrow::Borrow, fmt::Display, time::Duration};

use keyable_arc::KeyableWeak;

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
        signal::{PollHandle, Pollable, Poller},
    },
    util::ioctl::RawIoctl,
};

/// Serializes nested epoll topology checks and additions.
static EP_NESTED_MUTEX: Mutex<()> = Mutex::new(());

/// Linux `EP_MAX_NESTS` (maximum epoll-to-epoll edges in a nested chain).
const EP_MAX_NESTS: usize = 4;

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
pub(crate) struct EpollFile {
    // All interesting entries.
    interest: Mutex<BTreeSet<EntryHolder>>,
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
    pub(crate) fn new() -> Arc<Self> {
        let pseudo_path = AnonInodeFs::new_path(|_| "anon_inode:[eventpoll]".to_string());

        Arc::new(Self {
            interest: Mutex::new(BTreeSet::new()),
            ready: Arc::new(ReadySet::new()),
            // Reference: <https://elixir.bootlin.com/linux/v7.0/source/fs/eventpoll.c#L2191>.
            common: FileCommon::new(pseudo_path, AccessMode::O_RDWR, StatusFlags::empty()),
        })
    }

    /// Controls the interest list of the epoll file.
    pub(crate) fn control(&self, thread_local: &ThreadLocal, cmd: &EpollCtl) -> Result<()> {
        let fd = match cmd {
            EpollCtl::Add(fd, ..) => *fd,
            EpollCtl::Del(fd) => *fd,
            EpollCtl::Mod(fd, ..) => *fd,
        };

        let mut file_table = thread_local.borrow_file_table_mut();
        let file = get_file_fast!(&mut file_table, fd).into_owned();
        drop(file_table);

        file.check_not_path_only()?;
        if !file.supports_epoll() {
            return Err(errno!(EPERM, "the target does not support epoll"));
        }

        // A deadlock can occur if an epoll file becomes ready, wakes up other epoll files, and then
        // loops back to itself. So we must reject all such loops in advance.
        //
        // FIXME: A complete loop detection mechanism needs to be implemented here.
        if core::ptr::addr_eq(self, file.as_ref()) {
            return Err(errno!(
                EINVAL,
                "the epoll file and the target cannot be the same"
            ));
        }

        match *cmd {
            EpollCtl::Add(fd, ep_event, ep_flags) => {
                let _nest_guard = EP_NESTED_MUTEX.lock();
                if let Some(target_ep) = file.downcast_ref::<EpollFile>() {
                    check_nested_epoll_add(self, target_ep)?;
                }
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

        if ep_flags.contains(EpollFlags::EXCLUSIVE) {
            if ep_flags.intersects(EpollFlags::ONE_SHOT | EpollFlags::WAKE_UP) {
                return Err(errno!(
                    EINVAL,
                    "EPOLLEXCLUSIVE cannot be combined with EPOLLONESHOT or EPOLLWAKEUP"
                ));
            }
            if file.downcast_ref::<EpollFile>().is_some() {
                return Err(errno!(
                    EINVAL,
                    "EPOLLEXCLUSIVE is not allowed on an epoll file descriptor"
                ));
            }
        }

        // Add the new entry to the interest list and start monitoring its events
        let ready_entry = {
            let mut interest = self.interest.lock();

            if interest.contains(&EntryKey::from((fd, &file))) {
                return Err(errno!(EEXIST, "the file is already in the interest list"));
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
            return Err(errno!(ENOENT, "the file is not in the interest list"));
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

        if new_ep_flags.contains(EpollFlags::EXCLUSIVE) {
            return Err(errno!(
                EINVAL,
                "EPOLLEXCLUSIVE cannot be used with EPOLL_CTL_MOD"
            ));
        }

        // Update the epoll entry
        let ready_entry = {
            let interest = self.interest.lock();

            let EntryHolder(entry) = interest
                .get(&EntryKey::from((fd, &file)))
                .ok_or_else(|| errno!(ENOENT, "the file is not in the interest list"))?;
            if entry.is_exclusive() {
                return Err(errno!(
                    EINVAL,
                    "cannot modify an epoll entry added with EPOLLEXCLUSIVE"
                ));
            }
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
    pub(crate) fn wait(
        &self,
        max_events: usize,
        timeout: Option<&Duration>,
    ) -> Result<Vec<EpollEvent>> {
        let mut ep_events = Vec::new();

        Poller::wait_events(self, IoEvents::IN, timeout, Poller::new_monotonic, || {
            self.pop_multi_ready(max_events, &mut ep_events);

            if ep_events.is_empty() {
                return Err(errno!(EAGAIN, "there are no available events"));
            }

            Ok(())
        })?;

        Ok(ep_events)
    }

    fn pop_multi_ready(&self, max_events: usize, ep_events: &mut Vec<EpollEvent>) {
        let mut pop_iter = self.ready.lock_pop();

        loop {
            if ep_events.len() >= max_events {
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

            // Save the event in the output vector, if any.
            if let Some(event) = ep_event {
                ep_events.push(event);
            }

            // Add the entry back to the ready list, if necessary.
            if is_still_ready {
                self.ready.requeue(&entry);
            }
        }
    }

    fn warn_unsupported_flags(&self, flags: &EpollFlags) {
        if flags.intersects(EpollFlags::WAKE_UP) {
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
        Err(errno!(ENOTTY, "epoll files do not support ioctl"))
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
                let mut flags = self.inner.common.status_flags().bits()
                    | self.inner.common.access_mode() as u32;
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

/// Checks whether adding `target` under `origin` would create an epoll loop or
/// exceed Linux's `EP_MAX_NESTS` nesting limit.
///
/// Reference: Linux `ep_loop_check` and `ep_loop_check_proc`.
/// <https://elixir.bootlin.com/linux/v6.18/source/fs/eventpoll.c#L2360>
fn check_nested_epoll_add(origin: &EpollFile, target: &EpollFile) -> Result<()> {
    let mut path = Vec::new();
    check_nested_epoll_proc(origin, target, 0, &mut path)
}

fn check_nested_epoll_proc(
    origin: &EpollFile,
    ep: &EpollFile,
    edges: usize,
    path: &mut Vec<usize>,
) -> Result<()> {
    // A chain of up to five stacked epoll nodes (four epoll-to-epoll edges) is
    // allowed; adding another node above it exceeds `EP_MAX_NESTS`.
    if edges >= EP_MAX_NESTS {
        return Err(errno!(ELOOP, "epoll nesting depth limit exceeded"));
    }

    let ep_addr = ep as *const EpollFile as usize;
    if path.contains(&ep_addr) {
        return Err(errno!(ELOOP, "circular epoll nesting"));
    }
    path.push(ep_addr);

    // Release each `interest` lock before recursing to avoid nested lock cycles.
    let child_files: Vec<Arc<dyn FileLike>> = {
        let interest = ep.interest.lock();
        interest
            .iter()
            .filter_map(|holder| holder.0.file())
            .collect()
    };

    for child_file in child_files {
        if let Some(child_ep) = child_file.downcast_ref::<EpollFile>() {
            if core::ptr::eq(child_ep, origin) {
                path.pop();
                return Err(errno!(ELOOP, "epoll loop would be created"));
            }
            if let Err(err) = check_nested_epoll_proc(origin, child_ep, edges + 1, path) {
                path.pop();
                return Err(err);
            }
        }
    }

    path.pop();
    Ok(())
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

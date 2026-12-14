// SPDX-License-Identifier: MPL-2.0

use core::{
    fmt::Display,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use align_ext::AlignExt;
use bitflags::bitflags;
use hashbrown::HashMap;

mod limits;

use limits::InotifyCharge;
pub(crate) use limits::InotifyLimit;

use crate::{
    dispatch_ioctl,
    events::IoEvents,
    fs::{
        file::{
            AccessMode, CreationFlags, FileCommon, FileLike, SettableStatusFlags, StatusFlags,
            file_table::FdFlags,
        },
        pseudofs::AnonInodeFs,
        vfs::{
            file_system::FileSystem,
            inode::{FallocMode, Inode},
            inode_ext::InodeExt,
            notify::{FsEventSubscriber, FsEvents},
            path::Path,
        },
    },
    prelude::*,
    process::{
        Uid, UserNamespace,
        signal::{PollHandle, Pollable, Pollee},
    },
    util::ioctl::RawIoctl,
};

#[derive(Clone)]
struct SubscriberEntry {
    inode: Weak<dyn Inode>,
    fs: Weak<dyn FileSystem>,
    subscriber: Weak<InotifySubscriber>,
}

impl SubscriberEntry {
    fn detach(&self) -> bool {
        let Some(inode) = self.inode.upgrade() else {
            return false;
        };
        let (Some(subscriber), Some(publisher)) =
            (self.subscriber.upgrade(), inode.fs_event_publisher())
        else {
            return false;
        };
        let fs = self.fs.upgrade();
        let removed = publisher.detach_subscriber(&(subscriber as _), fs.is_none());
        if removed && let Some(fs) = fs {
            fs.fs_event_subscriber_stats().remove_subscriber();
            return true;
        }
        false
    }
}

/// Indexes the watches owned by a filesystem without retaining that filesystem.
#[derive(Debug)]
pub(crate) struct InotifyWatchRegistry {
    watches: SpinLock<HashMap<usize, Weak<InotifySubscriber>>>,
}

impl InotifyWatchRegistry {
    pub(crate) fn new() -> Self {
        Self {
            watches: SpinLock::new(HashMap::new()),
        }
    }

    pub(crate) fn detach_all(&self) {
        // The registry lock must be released before acquiring a publisher lock.
        let watches = core::mem::take(&mut *self.watches.lock());
        for watch in watches.into_values() {
            if let Some(subscriber) = watch.upgrade()
                && let Some(inode) = subscriber.inode.upgrade()
                && let Some(publisher) = inode.fs_event_publisher()
            {
                publisher.detach_subscriber(&(subscriber as _), true);
            }
        }
    }
}

/// A file-like object that provides inotify functionality.
///
/// `InotifyFile` accepts events from multiple inotify subscribers (watches) on different inodes.
/// Users should read events from this file to receive notifications about filesystem changes.
pub(crate) struct InotifyFile {
    // The next watch descriptor to allocate.
    next_wd: AtomicU32,
    // A map from watch descriptors to subscriber entries.
    watch_map: SpinLock<HashMap<u32, SubscriberEntry>>,
    queue: Arc<InotifyQueue>,
    common: FileCommon,
    charge: InotifyCharge,
}

// A publisher may enqueue while holding its subscriber lock. Holding the
// queue must not keep the file alive because its destructor detaches watches.
struct InotifyQueue {
    // A mutex to synchronize `read()` operations.
    read_mutex: Mutex<()>,
    // A bounded queue of inotify events.
    state: SpinLock<InotifyQueueState>,
    // The maximum capacity of the event queue.
    queue_capacity: usize,
    // A pollable object for this inotify file.
    pollee: Pollee,
}

#[derive(Default)]
struct InotifyQueueState {
    events: VecDeque<InotifyEvent>,
    // Remains set during a userspace copy, which may fail and restore the event.
    overflow_queued: bool,
}

impl Drop for InotifyFile {
    /// Cleans up all subscribers when the inotify file is dropped.
    ///
    /// This will remove all subscribers from their inodes.
    fn drop(&mut self) {
        let watch_map = self.watch_map.get_mut();

        for (_, entry) in watch_map.drain() {
            entry.detach();
        }
    }
}

impl InotifyFile {
    /// Creates a new inotify file.
    pub(crate) fn new(
        is_nonblocking: bool,
        user_ns: Arc<UserNamespace>,
        uid: Uid,
    ) -> Result<Arc<Self>> {
        let charge = InotifyCharge::instance(user_ns, uid)?;
        let pseudo_path = AnonInodeFs::new_path(|_| "anon_inode:inotify".to_string());
        let status_flags = if is_nonblocking {
            StatusFlags::O_NONBLOCK
        } else {
            StatusFlags::empty()
        };

        Ok(Arc::new(Self {
            // Allocate watch descriptors from 1.
            // Reference: <https://elixir.bootlin.com/linux/v6.17/source/fs/notify/inotify/inotify_user.c#L402>
            next_wd: AtomicU32::new(1),
            watch_map: SpinLock::new(HashMap::new()),
            queue: Arc::new(InotifyQueue {
                read_mutex: Mutex::new(()),
                state: SpinLock::new(InotifyQueueState::default()),
                queue_capacity: InotifyLimit::QueuedEvents.get() as usize,
                pollee: Pollee::new(),
            }),
            charge,
            common: FileCommon::new(pseudo_path, AccessMode::O_RDONLY, status_flags),
        }))
    }

    /// Allocates a new watch descriptor.
    fn alloc_wd(&self) -> Result<u32> {
        const MAX_VALID_WD: u32 = i32::MAX as u32;

        let new_wd = self.next_wd.fetch_add(1, Ordering::Relaxed);
        if new_wd > MAX_VALID_WD {
            // Roll back the allocation if we exceed the limit.
            self.next_wd.fetch_sub(1, Ordering::Relaxed);
            return Err(errno!(ENOSPC, "the inotify watch limit is reached"));
        }
        Ok(new_wd)
    }

    /// Adds or updates a watch on a path.
    ///
    /// If a watch on the path is not found, creates a new watch.
    /// If a watch on the path is found, updates it.
    pub(crate) fn add_watch(
        &self,
        path: &Path,
        interesting: InotifyEvents,
        options: InotifyControls,
    ) -> Result<u32> {
        let mut watch_map = self.watch_map.lock();

        // Try to find and update the existing subscriber first.
        let inode = path.inode();
        watch_map.retain(|_, entry| entry.subscriber.strong_count() > 0);
        for (wd, entry) in watch_map.iter() {
            if !core::ptr::addr_eq(entry.inode.as_ptr(), Arc::as_ptr(inode)) {
                continue;
            }
            let Some(subscriber) = entry.subscriber.upgrade() else {
                continue;
            };
            if subscriber.is_dead.load(Ordering::Relaxed) {
                continue;
            }

            subscriber.update(interesting, options)?;
            path.inode()
                .fs_event_publisher()
                .unwrap()
                .update_subscriber_events();

            return Ok(*wd);
        }

        // Create a new subscriber and register it.

        let fs = path.fs();
        let stats = fs.fs_event_subscriber_stats();
        let registry = stats.inotify_watches();
        let inotify_subscriber =
            InotifySubscriber::new(self, interesting, options, inode, registry)?;
        let subscriber = inotify_subscriber.clone() as Arc<dyn FsEventSubscriber>;

        stats.add_subscriber();
        if !inode
            .fs_event_publisher_or_init()
            .add_subscriber(subscriber)
        {
            stats.remove_subscriber();
            return Err(errno!(ENOENT, "the inode no longer accepts watches"));
        }
        registry.watches.lock().insert(
            Arc::as_ptr(&inotify_subscriber) as usize,
            Arc::downgrade(&inotify_subscriber),
        );

        let wd = inotify_subscriber.wd();
        let entry = SubscriberEntry {
            inode: Arc::downgrade(inode),
            fs: Arc::downgrade(&fs),
            subscriber: Arc::downgrade(&inotify_subscriber),
        };
        watch_map.insert(wd, entry);

        Ok(wd)
    }

    /// Removes a watch by watch descriptor.
    pub(crate) fn remove_watch(&self, wd: u32) -> Result<()> {
        let entry = self.watch_map.lock().remove(&wd);
        let Some(entry) = entry else {
            return Err(errno!(EINVAL, "the inotify watch does not exist"));
        };

        if !entry.detach() {
            return Err(errno!(EINVAL, "the inotify watch does not exist"));
        }

        Ok(())
    }
}

impl InotifyQueue {
    /// Sends an inotify event to the inotify file.
    ///
    /// The event will be queued and can be read by users.
    /// If the event can be merged with the last event in the queue, it will be merged.
    /// The event is only queued if it matches one of the subscriber's interesting events.
    fn receive_event(&self, wd: u32, event: FsEvents, cookie: u32, name: Option<String>) {
        let new_event = InotifyEvent::new(wd, event, cookie, name);

        {
            let mut state = self.state.lock();
            if state.events.len() >= self.queue_capacity {
                if state.overflow_queued {
                    return;
                }
                // The overflow marker occupies an extra slot, even for capacity zero.
                state
                    .events
                    .push_back(InotifyEvent::new(u32::MAX, FsEvents::Q_OVERFLOW, 0, None));
                state.overflow_queued = true;
            } else {
                if state
                    .events
                    .back()
                    .is_some_and(|last| can_merge_events(last, &new_event))
                {
                    return;
                }
                state.events.push_back(new_event);
            }
        }
        self.pollee.notify(IoEvents::IN);
    }

    /// Leave an oversized record in place, without opening a slot for a concurrent writer.
    fn pop_event(&self, available: usize) -> Result<Option<InotifyEvent>> {
        let mut state = self.state.lock();
        if state
            .events
            .front()
            .is_some_and(|e| e.total_size() > available)
        {
            return Err(errno!(EINVAL, "the buffer is too small"));
        }
        let event = state.events.pop_front();
        if state.events.is_empty() {
            self.pollee.invalidate();
        }
        Ok(event)
    }

    /// Gets the total size of all events in the notification queue.
    fn get_all_event_size(&self) -> usize {
        self.state
            .lock()
            .events
            .iter()
            .map(|event| event.total_size())
            .sum()
    }

    /// Tries to read events from the notification queue.
    fn try_read(&self, writer: &mut VmWriter) -> Result<usize> {
        // This ensures that we report continuous events even when the user program attempts to
        // call `read()` concurrently.
        let _guard = self.read_mutex.lock();

        let mut size = 0;
        let mut consumed_events = 0;

        loop {
            let event = match self.pop_event(writer.avail()) {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(err) if consumed_events == 0 => return Err(err),
                Err(_) => break,
            };
            match event.copy_to_user(writer) {
                Ok(event_size) => {
                    if event.header.event == FsEvents::Q_OVERFLOW.bits() {
                        self.state.lock().overflow_queued = false;
                    }
                    size += event_size;
                    consumed_events += 1;
                }
                Err(err) => {
                    // This won't reorder events due to `_guard`.
                    self.state.lock().events.push_front(event);
                    self.pollee.notify(IoEvents::IN);
                    if consumed_events == 0 {
                        return Err(err);
                    }
                    return Ok(size);
                }
            }
        }

        if consumed_events == 0 {
            return Err(errno!(EAGAIN, "no inotify events are available"));
        }

        Ok(size)
    }

    fn check_io_events(&self) -> IoEvents {
        if self.state.lock().events.is_empty() {
            IoEvents::empty()
        } else {
            IoEvents::IN
        }
    }
}

impl Pollable for InotifyFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.queue
            .pollee
            .poll_with(mask, poller, || self.queue.check_io_events())
    }
}

impl FileLike for InotifyFile {
    fn read(&self, writer: &mut VmWriter) -> Result<usize> {
        if self.common.is_nonblocking() {
            self.queue.try_read(writer)
        } else {
            self.wait_events(IoEvents::IN, None, || self.queue.try_read(writer))
        }
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        use crate::util::ioctl::common_defs::GetNumBytesToRead;

        dispatch_ioctl!(match raw_ioctl {
            cmd @ GetNumBytesToRead => {
                let size = self.queue.get_all_event_size() as i32;

                cmd.write(&size)?;
                Ok(0)
            }
            _ => Err(errno!(ENOTTY, "the ioctl command is unknown")),
        })
    }

    fn fallocate(&self, _mode: FallocMode, _offset: usize, _len: usize) -> Result<()> {
        Err(errno!(EBADF, "inotify file is not opened writable"))
    }

    fn settable_status_flags(&self) -> SettableStatusFlags {
        SettableStatusFlags::minimal().with_o_async()
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo {
            inner: Arc<InotifyFile>,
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

                for (wd, entry) in self.inner.watch_map.lock().iter() {
                    let Some(fs) = entry.fs.upgrade() else {
                        continue;
                    };
                    let Some(subscriber) = entry.subscriber.upgrade() else {
                        continue;
                    };
                    let Some(inode) = entry.inode.upgrade() else {
                        continue;
                    };
                    let mask = subscriber.interesting_events().bits();
                    let sdev = fs.sb().fsid;
                    writeln!(
                        f,
                        "inotify wd:{} ino:{:x} sdev:{:x} mask:{:x} ignored_mask:0",
                        wd,
                        inode.ino(),
                        sdev,
                        mask
                    )?;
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

/// Checks if the event type is mergeable.
fn is_mergeable_event_type(event: u32) -> bool {
    event & (FsEvents::MODIFY | FsEvents::ATTRIB | FsEvents::ACCESS | FsEvents::MOVE_SELF).bits()
        != 0
}

/// Checks if two inotify events can be merged.
fn can_merge_events(existing: &InotifyEvent, new_event: &InotifyEvent) -> bool {
    existing.header.wd == new_event.header.wd
        && existing.header.cookie == new_event.header.cookie
        && existing.name == new_event.name
        && existing.header.event == new_event.header.event
        && is_mergeable_event_type(new_event.header.event)
}

/// Represents a watch on a file or directory in the inotify system.
///
/// In the inotify implementation, a watch is equivalent to a subscriber. The subscriber
/// specifies which events it wants to monitor using `InotifyEvents`, and control options
/// using `InotifyControls`. Both the event mask and control options are stored in a single
/// `AtomicU64` for atomic updates: the high 32 bits store options, and the low 32 bits
/// store the event mask.
pub(crate) struct InotifySubscriber {
    // Interesting events and control options.
    //
    // This field is packed into a `u64`: the high 32 bits store options,
    // and the low 32 bits store interesting events.
    interesting_and_controls: AtomicU64,
    // Set when this watch has delivered its final event.
    is_dead: AtomicBool,
    // Watch descriptor.
    wd: u32,
    queue: Arc<InotifyQueue>,
    _charge: InotifyCharge,
    inode: Weak<dyn Inode>,
    registry: Weak<InotifyWatchRegistry>,
    fs: Weak<dyn FileSystem>,
}

impl InotifySubscriber {
    /// Creates a new `InotifySubscriber` with initial interesting events and options.
    fn new(
        inotify_file: &InotifyFile,
        interesting: InotifyEvents,
        options: InotifyControls,
        inode: &Arc<dyn Inode>,
        registry: &Arc<InotifyWatchRegistry>,
    ) -> Result<Arc<Self>> {
        let charge = inotify_file.charge.watch()?;
        let wd = inotify_file.alloc_wd()?;
        let this = Arc::new(Self {
            interesting_and_controls: AtomicU64::new(0),
            is_dead: AtomicBool::new(false),
            wd,
            queue: inotify_file.queue.clone(),
            _charge: charge,
            inode: Arc::downgrade(inode),
            registry: Arc::downgrade(registry),
            fs: Arc::downgrade(&inode.fs()),
        });
        // Initialize the `interesting_and_controls` field.
        this.update_interesting_and_controls(interesting.bits(), options.bits());
        Ok(this)
    }

    pub(crate) fn wd(&self) -> u32 {
        self.wd
    }

    /// Loads the interesting events and options atomically.
    fn interesting_and_controls(&self) -> (InotifyEvents, InotifyControls) {
        let flags = self.interesting_and_controls.load(Ordering::Relaxed);
        (
            InotifyEvents::from_bits_truncate((flags & 0xFFFFFFFF) as u32),
            InotifyControls::from_bits_truncate((flags >> 32) as u32),
        )
    }

    /// Updates the interesting events and options atomically.
    fn update(&self, interesting: InotifyEvents, options: InotifyControls) -> Result<()> {
        if options.contains(InotifyControls::MASK_CREATE) {
            return Err(errno!(EEXIST, "the inotify watch already exists"));
        }

        let mut merged_interesting = interesting;
        let mut merged_options = options;

        if options.contains(InotifyControls::MASK_ADD) {
            // There are no races because `update()` is only called under the `watch_map` lock.
            let (old_interesting, old_options) = self.interesting_and_controls();
            merged_interesting |= old_interesting;
            merged_options |= old_options;
        }
        merged_options.remove(InotifyControls::MASK_ADD);

        self.update_interesting_and_controls(merged_interesting.bits(), merged_options.bits());

        Ok(())
    }

    /// Updates the interesting events and options atomically with raw bits.
    fn update_interesting_and_controls(&self, new_interesting: u32, new_options: u32) {
        let new_flags = ((new_options as u64) << 32) | (new_interesting as u64);
        self.interesting_and_controls
            .store(new_flags, Ordering::Relaxed);
    }
}

impl Drop for InotifySubscriber {
    fn drop(&mut self) {
        // Filesystems may drop their root inode before the watch registry.
        // In that order the publisher disappears first, so retire a still-live
        // watch here. An explicit removal has already delivered IN_IGNORED.
        if self.fs.strong_count() == 0 && !*self.is_dead.get_mut() {
            self.queue
                .receive_event(self.wd, FsEvents::UNMOUNT, 0, None);
            self.queue
                .receive_event(self.wd, FsEvents::IN_IGNORED, 0, None);
        }
        if let Some(registry) = self.registry.upgrade() {
            registry
                .watches
                .lock()
                .remove(&(self as *const Self as usize));
        }
    }
}

impl FsEventSubscriber for InotifySubscriber {
    /// Sends FS events to the inotify file.
    fn deliver_event(
        &self,
        event: FsEvents,
        cookie: u32,
        name: Option<String>,
        unlinked_child: bool,
    ) -> bool {
        if event.contains(FsEvents::UNMOUNT) {
            if !self.is_dead.load(Ordering::Relaxed) {
                self.queue.receive_event(self.wd(), event, cookie, name);
            }
            return false;
        }
        let (interesting, options) = self.interesting_and_controls();

        if unlinked_child && options.contains(InotifyControls::EXCL_UNLINK) {
            return false;
        }
        if !event.contains(FsEvents::IN_IGNORED) && !is_interesting(interesting, event) {
            return false;
        }

        let is_oneshot = options.contains(InotifyControls::ONESHOT);
        let is_dead = if is_oneshot || event.contains(FsEvents::IN_IGNORED) {
            self.is_dead.swap(true, Ordering::Relaxed)
        } else {
            self.is_dead.load(Ordering::Relaxed)
        };
        if is_dead {
            return false;
        }

        let wd = self.wd();

        self.queue.receive_event(wd, event, cookie, name);

        if !event.contains(FsEvents::IN_IGNORED) && is_oneshot {
            self.queue.receive_event(wd, FsEvents::IN_IGNORED, 0, None);
        }

        is_oneshot
    }

    /// Returns the events that this subscriber is interested in.
    fn interesting_events(&self) -> FsEvents {
        let inotify_events = self.interesting_and_controls().0;
        FsEvents::from_bits_truncate(inotify_events.bits())
    }

    /// Returns whether the subscriber is one-shot and dead.
    fn is_oneshot_and_dead(&self) -> bool {
        self.is_dead.load(Ordering::Relaxed)
    }
}

/// Checks if the event matches the subscriber's interesting events.
fn is_interesting(interesting: InotifyEvents, event: FsEvents) -> bool {
    (interesting & InotifyEvents::ALL_EVENTS).bits() & event.bits() != 0
}

/// Represents an inotify event that can be read by users.
struct InotifyEvent {
    header: InotifyEventHeader,
    name: Option<String>,
}

/// The header of an inotify event.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.17.8/source/include/uapi/linux/inotify.h#L21>
#[repr(C)]
#[derive(Clone, Copy, Pod)]
struct InotifyEventHeader {
    wd: u32,
    event: u32,
    cookie: u32,
    name_len: u32,
}

impl InotifyEvent {
    fn new(wd: u32, event: FsEvents, cookie: u32, name: Option<String>) -> Self {
        // Calculate the actual name length including the null terminator.
        let actual_name_len = name.as_ref().map_or(0, |name| name.len() + 1);
        // Calculate the padded name length aligned to `size_of::<InotifyEventHeader>`.
        let pad_name_len = Self::round_event_name_len(actual_name_len);

        let header = InotifyEventHeader {
            wd,
            event: event.bits(),
            cookie,
            name_len: pad_name_len as u32,
        };
        Self { header, name }
    }

    /// Rounds up the name length to align with `size_of::<InotifyEventHeader>()`.
    ///
    /// Reference: <https://elixir.bootlin.com/linux/v6.17.8/source/fs/notify/inotify/inotify_user.c#L160>
    fn round_event_name_len(name_len: usize) -> usize {
        const HEADER_SIZE: usize = size_of::<InotifyEventHeader>(); // 16 bytes
        const { assert!(HEADER_SIZE.is_power_of_two()) };
        name_len.align_up(HEADER_SIZE)
    }

    fn total_size(&self) -> usize {
        const HEADER_SIZE: usize = size_of::<InotifyEventHeader>(); // 16 bytes
        HEADER_SIZE + (self.header.name_len as usize)
    }

    fn copy_to_user(&self, writer: &mut VmWriter) -> Result<usize> {
        let total_size = self.total_size();
        if total_size > writer.avail() {
            return Err(errno!(EINVAL, "the buffer is too small"));
        }

        // Write the header.
        writer.write_val(&self.header)?;

        let Some(name) = self.name.as_ref() else {
            debug_assert_eq!(self.header.name_len, 0);
            return Ok(total_size);
        };
        // Write the actual name bytes.
        writer.write_fallible(&mut VmReader::from(name.as_bytes()).to_fallible())?;
        // Fill remaining bytes with zeros for alignment.
        // Note that this also includes the null terminator.
        writer.fill_zeros((self.header.name_len as usize) - name.len())?;

        Ok(total_size)
    }
}

bitflags! {
    /// Represents the set of events that a subscriber wants to monitor.
    ///
    /// These events are used to filter notifications sent to the subscriber.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct InotifyEvents: u32 {
        const ACCESS        = 1 << 0;  // File was accessed
        const MODIFY        = 1 << 1;  // File was modified
        const ATTRIB        = 1 << 2;  // Metadata changed
        const CLOSE_WRITE   = 1 << 3;  // Writable file was closed
        const CLOSE_NOWRITE = 1 << 4;  // Unwritable file closed
        const OPEN          = 1 << 5;  // File was opened
        const MOVED_FROM    = 1 << 6;  // File was moved from X
        const MOVED_TO      = 1 << 7;  // File was moved to Y
        const CREATE        = 1 << 8;  // Subfile was created
        const DELETE        = 1 << 9;  // Subfile was deleted
        const DELETE_SELF   = 1 << 10; // Self was deleted
        const MOVE_SELF     = 1 << 11; // Self was moved
        const UNMOUNT       = 1 << 13; // Backing fs was unmounted
        const Q_OVERFLOW    = 1 << 14; // Event queue overflowed
        const IGNORED       = 1 << 15; // File was ignored
        const ISDIR         = 1 << 30; // Event occurred against a directory
        const CLOSE         = Self::CLOSE_WRITE.bits() | Self::CLOSE_NOWRITE.bits(); // Close events
        const MOVE          = Self::MOVED_FROM.bits() | Self::MOVED_TO.bits();       // Move events
        const ALL_EVENTS    = Self::ACCESS.bits() | Self::MODIFY.bits() | Self::ATTRIB.bits() |
                             Self::CLOSE_WRITE.bits() | Self::CLOSE_NOWRITE.bits() | Self::OPEN.bits() |
                             Self::MOVED_FROM.bits() | Self::MOVED_TO.bits() | Self::DELETE.bits() |
                             Self::CREATE.bits() | Self::DELETE_SELF.bits() | Self::MOVE_SELF.bits();
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct InotifyControls: u32 {
        const ONLYDIR     = 1 << 24; // Only watch directories
        const DONT_FOLLOW = 1 << 25; // Don't follow symlinks
        const EXCL_UNLINK = 1 << 26; // Exclude events on unlinked objects
        const MASK_CREATE = 1 << 28; // Only create watches
        const MASK_ADD    = 1 << 29; // Add to existing watch mask
        const ONESHOT     = 1 << 31; // Send event once
    }
}

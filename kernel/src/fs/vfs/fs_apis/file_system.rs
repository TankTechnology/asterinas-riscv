// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};

use atomic_integer_wrapper::define_atomic_version_of_integer_like_type;
use device_id::DeviceId;
use ostd::sync::{LocalIrqDisabled, WaitQueue};

use super::inode::Inode;
use crate::{fs::vfs::notify::inotify::InotifyWatchRegistry, prelude::*};

// A detached mount can schedule its final writeback from Drop. Track the
// superblock while the work item holds the last strong reference.
static DETACHED_WRITES: SpinLock<BTreeMap<usize, usize>, LocalIrqDisabled> =
    SpinLock::new(BTreeMap::new());
static DETACHED_WRITE_WAITERS: WaitQueue = WaitQueue::new();

pub(in crate::fs) fn schedule_detached_sync(fs: Arc<dyn FileSystem>) {
    let identity = Arc::downgrade(&fs);
    let key = identity.as_ptr() as *const () as usize;
    *DETACHED_WRITES.lock().entry(key).or_default() += 1;
    let pending_fs: SpinLock<_> = SpinLock::new(Some(fs));
    crate::thread::work_queue::submit_work_func(
        move || {
            let key = identity.as_ptr() as *const () as usize;
            let Some(fs) = pending_fs.lock().take() else {
                return;
            };
            if let Err(err) = fs.sync() {
                error!("lazy unmount writeback failed for {}: {:?}", fs.name(), err);
            }
            drop(fs);
            let mut pending = DETACHED_WRITES.lock();
            let count = pending.get_mut(&key).unwrap();
            *count -= 1;
            if *count == 0 {
                pending.remove(&key);
                drop(pending);
                DETACHED_WRITE_WAITERS.wake_all();
            }
        },
        crate::thread::work_queue::WorkPriority::Normal,
    );
}

/// The weak reference keeps the superblock identity stable across this wait.
pub(super) fn wait_for_detached_sync(fs: &Weak<dyn FileSystem>) -> bool {
    let key = fs.as_ptr() as *const () as usize;
    let pending = || DETACHED_WRITES.lock().contains_key(&key);
    if !pending() {
        return false;
    }
    DETACHED_WRITE_WAITERS.wait_until(|| (!pending()).then_some(()));
    true
}

/// Tracks live filesystem instances without keeping an unmounted filesystem alive.
struct LiveFileSystems {
    entries: Mutex<BTreeMap<usize, Weak<dyn FileSystem>>>,
}

impl LiveFileSystems {
    const fn new() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    fn register(&self, fs: &Arc<dyn FileSystem>) {
        let key = Arc::as_ptr(fs) as *const () as usize;
        let mut entries = self.entries.lock();
        entries.retain(|_, weak| weak.strong_count() != 0);
        entries.insert(key, Arc::downgrade(fs));
    }

    fn snapshot(&self) -> Vec<Arc<dyn FileSystem>> {
        let mut filesystems = Vec::new();
        self.entries.lock().retain(|_, weak| {
            if let Some(fs) = weak.upgrade() {
                filesystems.push(fs);
                true
            } else {
                false
            }
        });
        filesystems
    }

    fn sync_all(&self) -> Result<()> {
        // Never hold the registry lock while doing filesystem I/O.
        sync_file_systems(self.snapshot())
    }

    fn reclaim_caches(&self, max_pages: usize) -> usize {
        if max_pages == 0 {
            return 0;
        }
        let mut remaining = max_pages;
        let mut total_reclaimed = 0usize;
        for filesystem in self.snapshot() {
            if remaining == 0 {
                break;
            }
            let reclaimed = filesystem.reclaim_caches(remaining);
            total_reclaimed = total_reclaimed.saturating_add(reclaimed);
            remaining = remaining.saturating_sub(reclaimed);
        }
        total_reclaimed
    }
}

static LIVE_FILE_SYSTEMS: LiveFileSystems = LiveFileSystems::new();

/// Records a filesystem whenever a mount is constructed.
pub(in crate::fs) fn register_live_file_system(fs: &Arc<dyn FileSystem>) {
    LIVE_FILE_SYSTEMS.register(fs);
}

/// Flushes every live filesystem, including those outside the caller's mount namespace.
pub(crate) fn sync_all_live_file_systems() -> Result<()> {
    LIVE_FILE_SYSTEMS.sync_all()
}

/// Reclaims up to `max_pages` clean, unmapped page-cache pages across all live filesystems.
pub(crate) fn reclaim_all_live_file_systems(max_pages: usize) -> usize {
    LIVE_FILE_SYSTEMS.reclaim_caches(max_pages)
}

static PAGECACHE_RECLAIM_WQ: WaitQueue = WaitQueue::new();
static PAGECACHE_RECLAIM_PENDING: AtomicBool = AtomicBool::new(false);
static PAGECACHE_PRESSURE_TICK: AtomicUsize = AtomicUsize::new(0);

fn pagecache_memory_watermarks() -> (usize, usize, usize) {
    let total = crate::vm::mem_total();
    let critical = (total / 12).clamp(16 * 1024 * 1024, 768 * 1024 * 1024);
    let low = (total / 6).clamp(32 * 1024 * 1024, 1536 * 1024 * 1024);
    let high = (total / 4).clamp(64 * 1024 * 1024, 2560 * 1024 * 1024);
    (critical, low, high)
}

/// Checks physical-memory pressure outside filesystem locks; wakes background
/// reclaim below the low watermark and reclaims synchronously below critical.
pub(crate) fn maybe_reclaim_page_caches_on_pressure() {
    let tick = PAGECACHE_PRESSURE_TICK.fetch_add(1, Ordering::Relaxed);
    if !tick.is_multiple_of(64) {
        return;
    }

    let cached_bytes = crate::vm::page_cache::backend_pagecache_bytes();
    if cached_bytes == 0 {
        return;
    }

    let free_bytes = osdk_frame_allocator::load_total_free_size();
    let (critical, low, high) = pagecache_memory_watermarks();
    if free_bytes >= low {
        return;
    }

    if !PAGECACHE_RECLAIM_PENDING.swap(true, Ordering::AcqRel) {
        PAGECACHE_RECLAIM_WQ.wake_one();
    }

    if free_bytes < critical {
        let target_bytes = high.saturating_sub(free_bytes);
        let target_pages = (target_bytes / PAGE_SIZE).max(1024);
        let _ = reclaim_all_live_file_systems(target_pages);
    }
}

/// Background kernel-thread loop that reclaims clean unmapped page-cache pages
/// whenever free RAM falls below the low watermark.
pub(crate) fn run_pagecache_reclaimer_loop() {
    loop {
        PAGECACHE_RECLAIM_WQ.wait_until(|| {
            PAGECACHE_RECLAIM_PENDING
                .swap(false, Ordering::AcqRel)
                .then_some(())
        });

        let (_, _, high) = pagecache_memory_watermarks();
        for _ in 0..8 {
            let free_bytes = osdk_frame_allocator::load_total_free_size();
            if free_bytes >= high || crate::vm::page_cache::backend_pagecache_bytes() == 0 {
                break;
            }
            let target_pages = (high.saturating_sub(free_bytes) / PAGE_SIZE).clamp(512, 65_536);
            if reclaim_all_live_file_systems(target_pages) == 0 {
                break;
            }
        }
    }
}

/// Flushes all supplied filesystems, reporting the first error after trying the rest.
pub(in crate::fs) fn sync_file_systems(filesystems: Vec<Arc<dyn FileSystem>>) -> Result<()> {
    let mut first_error = None;
    for filesystem in filesystems {
        if let Err(error) = filesystem.sync() {
            ostd::error!(
                "failed to sync filesystem {} (source {:?}): {:?}",
                filesystem.name(),
                filesystem.source(),
                error
            );
            first_error.get_or_insert(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Common interface implemented by each concrete file system instance.
pub trait FileSystem: Any + Sync + Send {
    /// Gets the name of this FS type such as `"ext4"` or `"sysfs"`.
    fn name(&self) -> &'static str;

    /// Gets the source of this file system, e.g., the device name or user-provided source string.
    fn source(&self) -> Option<&str> {
        None
    }

    /// Syncs the file system.
    fn sync(&self) -> Result<()>;

    /// Best-effort reclamation of up to `max_pages` clean, unmapped page-cache frames.
    fn reclaim_caches(&self, _max_pages: usize) -> usize {
        0
    }

    /// Returns the root inode of this file system.
    ///
    /// For each mount, the VFS invokes this method only once and eagerly when
    /// it creates the mount root. It never defers the lookup to a later path
    /// walk. For mounts created by `mount()`, the call happens in the thread
    /// context that performs the syscall.
    fn root_inode(&self) -> Arc<dyn Inode>;

    /// Looks up an inode from a file handle previously produced by
    /// [`Inode::encode_file_handle`], for `open_by_handle_at`.
    ///
    /// The default implementation rejects all handles with `EOPNOTSUPP`.
    /// Filesystems whose inode numbers uniquely identify a file may implement
    /// this by decoding the inode number and reconstructing the inode (see
    /// cgroupfs for an example).
    ///
    /// [`Inode::encode_file_handle`]: super::inode::Inode::encode_file_handle
    fn fh_to_inode(&self, _fh: &[u8]) -> Result<Arc<dyn Inode>> {
        return_errno_with_message!(Errno::EOPNOTSUPP, "file handles are not supported");
    }

    /// Returns the super block of this file system.
    fn sb(&self) -> SuperBlock;

    /// Returns the container device ID of this file system without forcing a remote
    /// `statfs` round-trip on user-space / network filesystems.
    fn container_dev_id(&self) -> DeviceId {
        self.sb().container_dev_id
    }

    /// Returns the flags of this file system.
    fn flags(&self) -> FsFlags {
        // TODO: Currently we do not support any flags for filesystems.
        // Remove the default empty implementation in the future.
        FsFlags::empty()
    }

    /// Sets the flags of this file system.
    fn set_fs_flags(&self, _flags: FsFlags, _data: Option<&str>, _ctx: &Context) -> Result<()> {
        // TODO: Remove the default empty implementation in the future.
        warn!("setting file system flags is not implemented");
        Ok(())
    }

    /// Returns the FS event subscriber stats of this file system.
    fn fs_event_subscriber_stats(&self) -> &FsEventSubscriberStats;
}

impl dyn FileSystem {
    pub fn downcast_ref<T: FileSystem>(&self) -> Option<&T> {
        (self as &dyn Any).downcast_ref::<T>()
    }
}

impl Debug for dyn FileSystem {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.debug_struct("FileSystem")
            .field("super_block", &self.sb())
            .field("flags", &self.flags())
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct SuperBlock {
    pub magic: u64,
    pub bsize: usize,
    pub blocks: usize,
    pub bfree: usize,
    pub bavail: usize,
    pub files: usize,
    pub ffree: usize,
    pub fsid: u64,
    pub namelen: usize,
    pub frsize: usize,
    pub flags: u64,
    pub container_dev_id: DeviceId,
}

impl SuperBlock {
    pub fn new(magic: u64, block_size: usize, name_max_len: usize, dev_id: DeviceId) -> Self {
        Self {
            magic,
            bsize: block_size,
            blocks: 0,
            bfree: 0,
            bavail: 0,
            files: 0,
            ffree: 0,
            fsid: 0,
            namelen: name_max_len,
            frsize: block_size,
            flags: 0,
            container_dev_id: dev_id,
        }
    }
}

bitflags! {
    /// Flags for per file system.
    pub struct FsFlags: u32 {
        /// The filesystem is mounted read-only.
        const RDONLY        =   1 << 0;
        /// Writes are synced at once.
        const SYNCHRONOUS   =   1 << 4;
        /// Allow mandatory locks on an FS.
        const MANDLOCK      =   1 << 6;
        /// Directory modifications are synchronous.
        const DIRSYNC       =   1 << 7;
        /// Suppress certain messages in kernel log.
        const SILENT        =   1 << 15;
        /// Update the on-disk [acm]times lazily.
        const LAZYTIME      =   1 << 25;
    }
}

impl core::fmt::Display for FsFlags {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        if self.contains(FsFlags::RDONLY) {
            write!(f, "ro")?;
        } else {
            write!(f, "rw")?;
        }
        if self.contains(FsFlags::SYNCHRONOUS) {
            write!(f, ",sync")?;
        }
        if self.contains(FsFlags::MANDLOCK) {
            write!(f, ",mandlock")?;
        }
        if self.contains(FsFlags::DIRSYNC) {
            write!(f, ",dirsync")?;
        }
        if self.contains(FsFlags::SILENT) {
            write!(f, ",silent")?;
        }
        if self.contains(FsFlags::LAZYTIME) {
            write!(f, ",lazytime")?;
        }
        Ok(())
    }
}

impl From<u32> for FsFlags {
    fn from(value: u32) -> Self {
        Self::from_bits_truncate(value)
    }
}

impl From<FsFlags> for u32 {
    fn from(value: FsFlags) -> Self {
        value.bits()
    }
}

#[cfg(ktest)]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use ostd::prelude::ktest;

    use super::*;
    use crate::fs::{fs_impls::ramfs::RamFs, vfs::path::Mount};

    struct SyncCountingFs {
        backing: Arc<RamFs>,
        sync_calls: AtomicUsize,
        event_stats: FsEventSubscriberStats,
    }

    impl FileSystem for SyncCountingFs {
        fn name(&self) -> &'static str {
            "sync-counting-fs"
        }

        fn sync(&self) -> Result<()> {
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn root_inode(&self) -> Arc<dyn Inode> {
            self.backing.root_inode()
        }

        fn sb(&self) -> SuperBlock {
            self.backing.sb()
        }

        fn fs_event_subscriber_stats(&self) -> &FsEventSubscriberStats {
            &self.event_stats
        }
    }

    #[ktest]
    fn global_sync_includes_live_filesystem_outside_mount_namespace() {
        crate::time::clocks::init_for_ktest();

        let fs = Arc::new(SyncCountingFs {
            backing: RamFs::new(),
            sync_calls: AtomicUsize::new(0),
            event_stats: FsEventSubscriberStats::new(),
        });
        let first_mount = Mount::new_root(fs.clone(), Weak::new()).unwrap();
        let second_mount = Mount::new_root(fs.clone(), Weak::new()).unwrap();
        let weak_fs = Arc::downgrade(&fs);

        sync_all_live_file_systems().unwrap();
        assert_eq!(fs.sync_calls.load(Ordering::Relaxed), 1);

        drop(first_mount);
        drop(second_mount);
        drop(fs);
        assert!(weak_fs.upgrade().is_none());
    }
}

define_atomic_version_of_integer_like_type!(FsFlags, {
    /// An atomic version of `FsFlags`.
    #[derive(Debug)]
    pub struct AtomicFsFlags(AtomicU32);
});

#[derive(Debug)]
pub struct FsEventSubscriberStats {
    // The number of subscribers to this file system.
    num_subscribers: AtomicI64,
    inotify: spin::Once<Arc<InotifyWatchRegistry>>,
}

impl FsEventSubscriberStats {
    pub fn new() -> Self {
        Self {
            num_subscribers: AtomicI64::new(0),
            inotify: spin::Once::new(),
        }
    }

    pub(crate) fn inotify_watches(&self) -> &Arc<InotifyWatchRegistry> {
        self.inotify
            .call_once(|| Arc::new(InotifyWatchRegistry::new()))
    }

    pub fn add_subscriber(&self) {
        self.num_subscribers.fetch_add(1, Ordering::Release);
    }

    pub fn remove_subscriber(&self) {
        let subscribers = self.num_subscribers.fetch_sub(1, Ordering::Release);
        debug_assert!(
            subscribers >= 0,
            "the number of subscribers is negative: {} (removed one)",
            subscribers
        );
    }

    pub fn remove_subscribers(&self, num_subscribers: usize) {
        let subscribers = self
            .num_subscribers
            .fetch_sub(num_subscribers as i64, Ordering::Release);
        debug_assert!(
            subscribers >= 0,
            "the number of subscribers is negative: {} (removed {})",
            subscribers,
            num_subscribers
        );
    }

    pub fn has_any_subscribers(&self) -> bool {
        self.num_subscribers.load(Ordering::Acquire) > 0
    }
}

impl Drop for FsEventSubscriberStats {
    fn drop(&mut self) {
        if let Some(watches) = self.inotify.get() {
            watches.detach_all();
        }
    }
}

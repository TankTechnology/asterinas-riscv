// SPDX-License-Identifier: MPL-2.0

use core::{
    fmt::Display,
    sync::atomic::{AtomicU8, AtomicU64, Ordering},
};

use aster_util::{ranged_integer::RangedU32, slot_vec::SlotVec};
use ostd::sync::RwArc;

use super::file_handle::FileLike;
use crate::{
    fs::vfs::{inode_ext::InodeExt, notify::dnotify, range_lock::RangeLockOwner},
    prelude::*,
    process::{posix_thread::FileTableRefMut, rlimit::INIT_RLIMIT_NOFILE_CUR},
};

/// Represents a validated, non-negative file descriptor.
///
/// The value is guaranteed to be in the range `[0, i32::MAX]`.
/// Use [`RawFileDesc`] at syscall boundaries,
/// then convert to `FileDesc` via `TryFrom` for kernel-internal use.
///
/// Some system calls (e.g., `fcntl`) reinterpret
/// values of types other than [`RawFileDesc`] (e.g., `u64` or `usize`)
/// as file descriptors. Linux typically truncates the high bits
/// without checking whether the full argument fits in range.
/// To avoid accidental misuse, we do not implement `TryFrom` for
/// those types. The syscall layer should first convert them to
/// a [`RawFileDesc`] in an explicit, syscall-specific way,
/// and then convert that value to a `FileDesc`.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FileDesc(RangedU32<0, { i32::MAX as _ }>);

/// A raw file descriptor as received from or returned to user space.
///
/// This is the `int` type from Linux syscall signatures.
/// It may hold negative sentinel values like `AT_FDCWD` (-100).
/// Convert to [`FileDesc`] via `TryFrom` before use.
pub type RawFileDesc = i32;

impl FileDesc {
    /// File descriptor 0.
    pub const ZERO: Self = Self(RangedU32::new(0));
}

impl Display for FileDesc {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0.get())
    }
}

impl From<FileDesc> for RawFileDesc {
    fn from(value: FileDesc) -> Self {
        value.0.get() as _
    }
}

impl From<FileDesc> for isize {
    fn from(value: FileDesc) -> Self {
        value.0.get() as _
    }
}

impl From<FileDesc> for u32 {
    fn from(value: FileDesc) -> Self {
        value.0.get()
    }
}

impl From<FileDesc> for u64 {
    fn from(value: FileDesc) -> Self {
        value.0.get() as _
    }
}

impl From<FileDesc> for usize {
    fn from(value: FileDesc) -> Self {
        value.0.get() as _
    }
}

// Intentionally, `TryFrom<RawFileDesc>` is
// the only `TryFrom` implementation for `FileDesc`.
//
// We do not implement conversions from wider integer types
// for Linux compatibility reasons; see the `FileDesc` type docs.
// We also do not implement `TryFrom<u32>` directly,
// to encourage callers to name `RawFileDesc` explicitly
// instead of using a plain `u32`.
impl TryFrom<RawFileDesc> for FileDesc {
    type Error = Error;

    fn try_from(value: RawFileDesc) -> Result<Self> {
        if value < 0 {
            return_errno_with_message!(Errno::EBADF, "negative FDs are not valid");
        }
        Ok(Self(RangedU32::new(value.cast_unsigned())))
    }
}

/// A file table.
///
/// A file table is created within an [`RwArc`] and remains within it (see [`Self::new`] and
/// [`Self::fork_from`]). The file table's address is used as a [`RangeLockOwner`], so users should
/// not try to move the file table to a different address.
pub struct FileTable {
    table: SlotVec<FileTableEntry>,
    registered_directory_watches: bool,
    /// The soft `RLIMIT_NOFILE` in effect for this table.
    ///
    /// Linux refuses to allocate a descriptor number at or above this limit
    /// (`EMFILE`); the value is a property of the table so that allocation does
    /// not need the process, which the filesystem layer does not have.
    fd_limit: AtomicU64,
}

impl FileTable {
    /// Creates a new file table.
    pub fn new() -> RwArc<Self> {
        RwArc::new(Self {
            table: SlotVec::new(),
            registered_directory_watches: false,
            fd_limit: AtomicU64::new(INIT_RLIMIT_NOFILE_CUR),
        })
    }

    /// Creates a new file table containing clones of all entries in `parent`.
    pub fn fork_from(parent: &Self) -> RwArc<Self> {
        RwArc::new(Self {
            table: parent.table.clone(),
            registered_directory_watches: false,
            fd_limit: AtomicU64::new(parent.fd_limit.load(Ordering::Relaxed)),
        })
    }

    /// Applies a new soft `RLIMIT_NOFILE` to this table.
    pub fn set_fd_limit(&self, limit: u64) {
        self.fd_limit
            .store(limit.min(i32::MAX as u64), Ordering::Relaxed);
    }

    /// Returns the lowest free descriptor number at or above `start`, if it is
    /// below the current `RLIMIT_NOFILE`.
    fn find_free_fd(&self, start: usize) -> Option<usize> {
        let limit = self.fd_limit.load(Ordering::Relaxed) as usize;
        if start >= limit {
            return None;
        }
        // `SlotVec::get` returns `None` both for holes and for slots past the
        // end, so scanning up to the limit also covers growing the table.
        (start..limit).find(|&idx| self.table.get(idx).is_none())
    }

    /// Returns the range-lock owner of `file_table`.
    pub fn range_lock_owner(file_table: &RwArc<Self>) -> RangeLockOwner {
        RangeLockOwner::from_address(file_table.as_ptr().addr())
    }

    fn as_range_lock_owner(&self) -> RangeLockOwner {
        RangeLockOwner::from_address(self as *const Self as usize)
    }

    pub fn len(&self) -> usize {
        self.table.slots_len()
    }

    /// Duplicates `fd` onto the lowest-numbered available descriptor equal to
    /// or greater than `ceil_fd`.
    pub fn dup_ceil(
        &mut self,
        fd: FileDesc,
        ceil_fd: FileDesc,
        flags: FdFlags,
    ) -> Result<FileDesc> {
        let entry = self.duplicate_entry(fd, flags)?;

        let min_free_fd = self.find_free_fd(ceil_fd.into()).ok_or_else(|| {
            Error::with_message(Errno::EMFILE, "the descriptor limit has been reached")
        })?;
        self.table.put_at(min_free_fd, entry);
        Ok((min_free_fd as RawFileDesc).try_into().unwrap())
    }

    /// Duplicates `fd` onto the exact descriptor number `new_fd`.
    pub fn dup_exact(
        &mut self,
        fd: FileDesc,
        new_fd: FileDesc,
        flags: FdFlags,
    ) -> Result<Option<ClosedFile>> {
        // Linux rejects a target at or above `RLIMIT_NOFILE` with `EBADF`
        // (`dup2`, like `dup3`, does not grow the descriptor table).
        if usize::from(new_fd) >= self.fd_limit.load(Ordering::Relaxed) as usize {
            return_errno_with_message!(Errno::EBADF, "the target FD exceeds the limit");
        }
        let entry = self.duplicate_entry(fd, flags)?;
        let closed_file = self.close_file(new_fd);
        self.table.put_at(new_fd.into(), entry);
        Ok(closed_file)
    }

    fn duplicate_entry(&self, fd: FileDesc, flags: FdFlags) -> Result<FileTableEntry> {
        let file = self
            .table
            .get(fd.into())
            .map(|entry| entry.file.clone())
            .ok_or_else(|| Error::with_message(Errno::EBADF, "the FD does not exist"))?;
        Ok(FileTableEntry::new(file, flags))
    }

    pub fn insert(&mut self, item: Arc<dyn FileLike>, flags: FdFlags) -> Result<FileDesc> {
        let limit = self.fd_limit.load(Ordering::Relaxed) as usize;
        // `SlotVec::put` is the fast path: it reuses the lowest hole or pushes
        // at the end. If it landed at or past the limit there was no free
        // descriptor number below the limit, so undo it and report EMFILE.
        let idx = self.table.put(FileTableEntry::new(item, flags));
        if idx >= limit {
            self.table.remove(idx);
            return_errno_with_message!(Errno::EMFILE, "the descriptor limit has been reached");
        }
        Ok((idx as RawFileDesc).try_into().unwrap())
    }

    pub(crate) fn set_directory_watch(
        &mut self,
        fd: FileDesc,
        file: &Arc<dyn FileLike>,
        mask: u32,
    ) -> Result<()> {
        if !Arc::ptr_eq(self.get_file(fd)?, file) {
            return_errno_with_message!(Errno::EBADF, "the file descriptor was replaced");
        }
        if dnotify::is_cancellation(mask) {
            self.remove_directory_watch(file);
        } else {
            self.registered_directory_watches = true;
            file.path()
                .inode()
                .fs_event_publisher_or_init()
                .add_directory_watch(self as *const Self as usize, file, fd, mask);
        }
        Ok(())
    }

    fn remove_directory_watch(&self, file: &Arc<dyn FileLike>) {
        if self.registered_directory_watches
            && let Some(publisher) = file.path().inode().fs_event_publisher()
        {
            publisher.remove_directory_watch(self as *const Self as usize, file);
        }
    }

    pub fn close_file(&mut self, fd: FileDesc) -> Option<ClosedFile> {
        let removed_entry = self.table.remove(fd.into())?;
        self.remove_directory_watch(&removed_entry.file);
        // POSIX record locks are process-associated and Linux drops them when any fd for the inode is
        // closed by that process, even if duplicated descriptors still exist.
        //
        // Reference: <https://man7.org/linux/man-pages/man2/fcntl_locking.2.html>
        Some(ClosedFile::new(
            removed_entry.file,
            self.as_range_lock_owner(),
        ))
    }

    pub fn close_files_on_exec(&mut self) -> Vec<ClosedFile> {
        self.close_files(|entry| entry.flags().contains(FdFlags::CLOEXEC))
    }

    fn close_files<F>(&mut self, should_close: F) -> Vec<ClosedFile>
    where
        F: Fn(&FileTableEntry) -> bool,
    {
        let mut closed_files = Vec::new();
        let closed_fds: Vec<FileDesc> = self
            .table
            .idxes_and_items()
            .filter_map(|(idx, entry)| {
                if should_close(entry) {
                    // Resource limits guarantee the table never exceeds `i32::MAX` entries.
                    Some((idx as RawFileDesc).try_into().unwrap())
                } else {
                    None
                }
            })
            .collect();

        for fd in closed_fds {
            closed_files.push(self.close_file(fd).unwrap());
        }

        closed_files
    }

    pub fn get_file(&self, fd: FileDesc) -> Result<&Arc<dyn FileLike>> {
        self.table
            .get(fd.into())
            .map(|entry| entry.file())
            .ok_or_else(|| Error::with_message(Errno::EBADF, "the FD does not exist"))
    }

    pub fn get_entry(&self, fd: FileDesc) -> Result<&FileTableEntry> {
        self.table
            .get(fd.into())
            .ok_or_else(|| Error::with_message(Errno::EBADF, "the FD does not exist"))
    }

    pub fn get_entry_mut(&mut self, fd: FileDesc) -> Result<&mut FileTableEntry> {
        self.table
            .get_mut(fd.into())
            .ok_or_else(|| Error::with_message(Errno::EBADF, "the FD does not exist"))
    }

    pub fn fds_and_files(&self) -> impl Iterator<Item = (FileDesc, &'_ Arc<dyn FileLike>)> {
        // Resource limits guarantee the table never exceeds `i32::MAX` entries.
        self.table
            .idxes_and_items()
            .map(|(idx, entry)| ((idx as RawFileDesc).try_into().unwrap(), entry.file()))
    }
}

impl Drop for FileTable {
    fn drop(&mut self) {
        for (_, file) in self.fds_and_files() {
            self.remove_directory_watch(file);
            file.release_range_locks(self.as_range_lock_owner());
        }
    }
}

/// A file removed from a [`FileTable`] whose close cleanup is pending.
///
/// Dropping this value may block, so it must be dropped after releasing the file-table lock.
#[must_use = "close cleanup runs when this value is dropped"]
pub struct ClosedFile {
    file: Arc<dyn FileLike>,
    range_lock_owner: RangeLockOwner,
}

impl ClosedFile {
    fn new(file: Arc<dyn FileLike>, range_lock_owner: RangeLockOwner) -> Self {
        Self {
            file,
            range_lock_owner,
        }
    }

    /// Returns the removed file.
    pub fn file(&self) -> &Arc<dyn FileLike> {
        &self.file
    }
}

impl Drop for ClosedFile {
    fn drop(&mut self) {
        self.file.release_range_locks(self.range_lock_owner);
    }
}

/// A helper trait that provides methods to operate the file table.
pub trait WithFileTable {
    /// Calls `f` with the file table.
    ///
    /// This method is lockless if the file table is not shared. Otherwise, `f` is called while
    /// holding the read lock on the file table.
    fn read_with<R>(&mut self, f: impl FnOnce(&FileTable) -> R) -> R;
}

impl WithFileTable for FileTableRefMut<'_> {
    fn read_with<R>(&mut self, f: impl FnOnce(&FileTable) -> R) -> R {
        let file_table = self.unwrap();

        if let Some(inner) = file_table.get() {
            f(inner)
        } else {
            f(&file_table.read())
        }
    }
}

/// Gets a file from a file descriptor as fast as possible.
///
/// `file_table` should be a mutable borrow of the file table contained in the `file_table` field
/// (which is a [`RefCell`]) in [`ThreadLocal`]. A mutable borrow is required because its
/// exclusivity can be useful for achieving lockless file lookups.
///
/// If the file table is not shared with another thread, this macro will be free of locks
/// ([`RwArc::read`]) and free of reference counting ([`Arc::clone`]).
///
/// If the file table is shared, the read lock is taken, the file is cloned, and then the read lock
/// is released. Cloning and releasing the lock is necessary because we cannot hold such locks when
/// operating on files, since many operations on files can block.
///
/// Note: This has to be a macro due to a limitation in the Rust borrow check implementation. Once
/// <https://github.com/rust-lang/rust/issues/58910> is fixed, we can try to convert this macro to
/// a function.
///
/// [`RefCell`]: core::cell::RefCell
/// [`ThreadLocal`]: crate::process::posix_thread::ThreadLocal
/// [`RwArc::read`]: ostd::sync::RwArc::read
macro_rules! get_file_fast {
    ($file_table:expr, $file_desc:expr) => {{
        use alloc::borrow::Cow;

        use ostd::sync::RwArc;
        use $crate::{
            fs::file::file_table::{FileDesc, FileTable},
            process::posix_thread::FileTableRefMut,
        };

        let file_table: &mut FileTableRefMut<'_> = $file_table;
        let file_table: &mut RwArc<FileTable> = file_table.unwrap();
        let file_desc: FileDesc = $file_desc;

        if let Some(inner) = file_table.get() {
            // Fast path: The file table is not shared, we can get the file in a lockless way.
            Cow::Borrowed(inner.get_file(file_desc)?)
        } else {
            // Slow path: The file table is shared, we need to hold the lock and clone the file.
            Cow::Owned(file_table.read().get_file(file_desc)?.clone())
        }
    }};
}

pub(crate) use get_file_fast;

pub struct FileTableEntry {
    file: Arc<dyn FileLike>,
    flags: AtomicU8,
}

impl FileTableEntry {
    pub fn new(file: Arc<dyn FileLike>, flags: FdFlags) -> Self {
        Self {
            file,
            flags: AtomicU8::new(flags.bits()),
        }
    }

    pub fn file(&self) -> &Arc<dyn FileLike> {
        &self.file
    }

    pub fn flags(&self) -> FdFlags {
        FdFlags::from_bits(self.flags.load(Ordering::Relaxed)).unwrap()
    }

    pub fn set_flags(&self, flags: FdFlags) {
        self.flags.store(flags.bits(), Ordering::Relaxed);
    }
}

impl Clone for FileTableEntry {
    fn clone(&self) -> Self {
        Self {
            file: self.file.clone(),
            flags: AtomicU8::new(self.flags.load(Ordering::Relaxed)),
        }
    }
}

bitflags! {
    pub struct FdFlags: u8 {
        /// Close on exec
        const CLOEXEC = 1;
    }
}

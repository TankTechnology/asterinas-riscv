// SPDX-License-Identifier: MPL-2.0

//! State shared by all references to a file description.

use core::sync::atomic::{AtomicBool, Ordering};

use super::{
    AccessMode, AtomicStatusFlags, FileLike, StatusFlags, async_owner::FileOwner,
    file_handle::StatusFlagsUpdate,
};
use crate::{
    fs::vfs::{
        inode_ext::InodeExt,
        notify,
        path::Path,
        range_lock::{RangeLockItem, RangeLockOwner, RangeLockType},
    },
    prelude::*,
};

/// System-wide count of file descriptions admitted to a file table.
/// A description stays charged until its last reference (including SCM_RIGHTS
/// and loop backing files) goes away. No table or file lock is taken here.
static FILES: SpinLock<(u64, u64)> = SpinLock::new((0, 1 << 20));

pub(crate) fn file_usage() -> (u64, u64) {
    *FILES.lock()
}
pub(crate) fn set_file_max(max: u64) {
    FILES.lock().1 = max;
}

/// Common fields for a file description.
///
/// This type is intended to collect state that belongs to the file description rather than to a
/// specific file descriptor.
pub(crate) struct FileCommon {
    path: Path,
    access_mode: AccessMode,
    status_flags: AtomicStatusFlags,
    owner: FileOwner,
    charged: AtomicBool,
}

impl FileCommon {
    /// Creates common state for a file description.
    pub(crate) fn new(path: Path, access_mode: AccessMode, status_flags: StatusFlags) -> Self {
        if path.inode().type_().is_regular_file() {
            path.inode().fs_lock_context_or_init().open_description();
        }
        Self {
            path,
            access_mode,
            status_flags: AtomicStatusFlags::new(status_flags),
            owner: FileOwner::new(),
            charged: AtomicBool::new(false),
        }
    }

    /// First installation charges one slot. Shared and duplicated handles
    /// use the fast path, including when the limit has since been lowered.
    pub(super) fn try_charge(&self) -> Result<()> {
        if self.charged.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut files = FILES.lock();
        if !self.charged.load(Ordering::Relaxed) {
            if files.0 >= files.1 {
                return Err(Error::new(Errno::ENFILE));
            }
            files.0 += 1;
            self.charged.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Returns the path associated with the file description.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the access mode of the file description.
    pub(crate) fn access_mode(&self) -> AccessMode {
        self.access_mode
    }

    /// Returns the current file status flags.
    pub(crate) fn status_flags(&self) -> StatusFlags {
        self.status_flags.load(Ordering::Relaxed)
    }

    /// Returns whether the file description is in non-blocking mode.
    pub(crate) fn is_nonblocking(&self) -> bool {
        self.status_flags().contains(StatusFlags::O_NONBLOCK)
    }

    /// Sets O_NONBLOCK and returns its previous value.
    pub(crate) fn replace_nonblocking(&self, enable: bool) -> bool {
        self.status_flags
            .update(Ordering::Relaxed, Ordering::Relaxed, |mut flags| {
                flags.set(StatusFlags::O_NONBLOCK, enable);
                flags
            })
            .contains(StatusFlags::O_NONBLOCK)
    }

    /// Atomically updates the file status flags.
    pub(super) fn update_status_flags(&self, file: &dyn FileLike, update: StatusFlagsUpdate) {
        if !update.affects(StatusFlags::O_ASYNC) {
            self.apply_status_flags(update);
            return;
        }

        self.owner.update_flags(file, update);
    }

    pub(super) fn apply_status_flags(&self, update: StatusFlagsUpdate) {
        self.status_flags
            .update(Ordering::Relaxed, Ordering::Relaxed, |status_flags| {
                update.apply(status_flags)
            });
    }

    pub(crate) fn test_range_lock(&self, mut lock: RangeLockItem) -> Result<RangeLockItem> {
        if self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }

        let Some(range_lock_list) = self
            .path()
            .inode()
            .fs_lock_context()
            .map(|c| c.range_lock_list())
        else {
            // The lock list is not present. So nothing is locked.
            lock.set_type(RangeLockType::Unlock);
            return Ok(lock);
        };

        let req_lock = range_lock_list.test_lock(lock);
        Ok(req_lock)
    }

    pub(crate) fn set_range_lock(&self, lock: &RangeLockItem, is_nonblocking: bool) -> Result<()> {
        match lock.type_() {
            RangeLockType::ReadLock => {
                if self.status_flags().contains(StatusFlags::O_PATH)
                    || !self.access_mode().is_readable()
                {
                    return Err(errno!(EBADF, "the file is not opened readable"));
                }
            }
            RangeLockType::WriteLock => {
                if self.status_flags().contains(StatusFlags::O_PATH)
                    || !self.access_mode().is_writable()
                {
                    return Err(errno!(EBADF, "the file is not opened writable"));
                }
            }
            RangeLockType::Unlock => {
                if self.status_flags().contains(StatusFlags::O_PATH) {
                    return Err(errno!(EBADF, "the file is opened as a path"));
                }
            }
        }

        if RangeLockType::Unlock == lock.type_() {
            self.unlock_range_lock(lock);
            return Ok(());
        }

        let range_lock_list = self
            .path()
            .inode()
            .fs_lock_context_or_init()
            .range_lock_list();
        range_lock_list.set_lock(lock, is_nonblocking)
    }

    pub(crate) fn release_range_locks(&self, owner: RangeLockOwner) {
        if let Some(range_lock_list) = self
            .path()
            .inode()
            .fs_lock_context()
            .map(|context| context.range_lock_list())
        {
            range_lock_list.unlock_all(owner);
        }
    }

    fn unlock_range_lock(&self, lock: &RangeLockItem) {
        if let Some(range_lock_list) = self
            .path()
            .inode()
            .fs_lock_context()
            .map(|c| c.range_lock_list())
        {
            range_lock_list.unlock(lock);
        }
    }

    /// Returns the asynchronous I/O signal owner.
    pub(crate) fn owner(&self) -> &FileOwner {
        &self.owner
    }
}

impl Drop for FileCommon {
    fn drop(&mut self) {
        // OFD range locks belong to the open file description and are released
        // only when its last reference is dropped (not on closing one fd).
        self.release_range_locks(RangeLockOwner::ofd_from_address(
            self as *const Self as usize,
        ));
        if *self.charged.get_mut() {
            FILES.lock().0 -= 1;
        }
        notify::on_close(self);
        let inode = self.path.inode();
        if inode.type_().is_regular_file() && inode.fs_lock_context_or_init().close_description() {
            notify::retire_file_watches(inode);
        }
    }
}

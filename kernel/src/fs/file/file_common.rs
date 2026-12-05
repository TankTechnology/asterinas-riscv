// SPDX-License-Identifier: MPL-2.0

//! State shared by all references to a file description.

use core::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

use super::{
    AtomicStatusFlags, FileLike, StatusFlags, async_owner::FileOwner,
    file_handle::StatusFlagsUpdate,
};
use crate::{
    fs::vfs::{inode_ext::InodeExt, path::Path, range_lock::RangeLockOwner},
    prelude::*,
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

    /// Changes O_NONBLOCK without losing concurrent changes to other flags and
    /// returns its previous state, as required by mq_setattr.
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

    /// Returns the asynchronous I/O signal owner.
    pub(crate) fn owner(&self) -> &FileOwner {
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

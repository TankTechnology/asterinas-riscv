// SPDX-License-Identifier: MPL-2.0

use alloc::boxed::ThinBox;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::fs::{
    file::{flock::FlockList, lease::LeaseContext},
    vfs::{inode::Inode, notify::FsEventPublisher, range_lock::RangeLockList},
};

/// Context for FS locks.
pub(crate) struct FsLockContext {
    range_lock_list: RangeLockList,
    flock_list: FlockList,
    leases: LeaseContext,
    // Count file descriptions, including O_PATH, rather than descriptor numbers.
    // The low bit records the last unlink. Just one of close and unlink sees
    // the transition to an unlinked inode with no remaining descriptions.
    open_state: AtomicUsize,
}

impl FsLockContext {
    pub(self) fn new() -> Self {
        Self {
            range_lock_list: RangeLockList::new(),
            flock_list: FlockList::new(),
            leases: LeaseContext::new(),
            open_state: AtomicUsize::new(0),
        }
    }

    pub(crate) fn open_description(&self) {
        self.open_state.fetch_add(2, Ordering::Relaxed);
    }

    /// Returns whether this close must retire the inode's remaining watches.
    pub(crate) fn close_description(&self) -> bool {
        self.open_state.fetch_sub(2, Ordering::AcqRel) == 3
    }

    /// Returns whether the last unlink can immediately retire the watches.
    pub(crate) fn last_unlink(&self) -> bool {
        self.open_state.fetch_or(1, Ordering::AcqRel) == 0
    }

    /// Lease decisions and regular-file opens share one admission lock per inode.
    pub(crate) fn leases(&self) -> &LeaseContext {
        &self.leases
    }

    /// Returns a reference to the range lock list.
    pub(crate) fn range_lock_list(&self) -> &RangeLockList {
        &self.range_lock_list
    }

    /// Returns a reference to the flock list.
    pub(crate) fn flock_list(&self) -> &FlockList {
        &self.flock_list
    }
}

/// A trait that instantiates kernel types for the inode [`Extension`].
///
/// [`Extension`]: super::inode::Extension
pub(crate) trait InodeExt {
    /// Gets or initializes the FS event publisher.
    ///
    /// If the publisher does not exist for this inode, it will be created.
    fn fs_event_publisher_or_init(&self) -> &FsEventPublisher;

    /// Returns a reference to the FS event publisher.
    ///
    /// If the publisher does not exist for this inode, a [`None`] will be returned.
    fn fs_event_publisher(&self) -> Option<&FsEventPublisher>;

    /// Gets or initializes the FS lock context.
    ///
    /// If the context does not exist for this inode, it will be created.
    fn fs_lock_context_or_init(&self) -> &FsLockContext;

    /// Returns a reference to the FS lock context.
    ///
    /// If the context does not exist for this inode, a [`None`] will be returned.
    fn fs_lock_context(&self) -> Option<&FsLockContext>;
}

impl InodeExt for dyn Inode {
    fn fs_event_publisher_or_init(&self) -> &FsEventPublisher {
        self.extension()
            .group1()
            .call_once(|| ThinBox::new_unsize(FsEventPublisher::new()))
            .downcast_ref()
            .unwrap()
    }

    fn fs_event_publisher(&self) -> Option<&FsEventPublisher> {
        Some(self.extension().group1().get()?.downcast_ref().unwrap())
    }

    fn fs_lock_context_or_init(&self) -> &FsLockContext {
        self.extension()
            .group2()
            .call_once(|| ThinBox::new_unsize(FsLockContext::new()))
            .downcast_ref()
            .unwrap()
    }

    fn fs_lock_context(&self) -> Option<&FsLockContext> {
        Some(self.extension().group2().get()?.downcast_ref().unwrap())
    }
}

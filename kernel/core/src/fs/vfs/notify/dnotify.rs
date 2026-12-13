// SPDX-License-Identifier: MPL-2.0

//! F_NOTIFY registrations belong to both a file table and an open file description.

use core::sync::atomic::Ordering;

use super::{AtomicFsEvents, FsEvents};
use crate::{
    fs::{
        file::{FileLike, file_table::FileDesc},
        vfs::file_system::FileSystem,
    },
    prelude::*,
};

const DN_ACCESS: u32 = 1;
const DN_MODIFY: u32 = 2;
const DN_CREATE: u32 = 4;
const DN_DELETE: u32 = 8;
const DN_RENAME: u32 = 16;
const DN_ATTRIB: u32 = 32;
const DN_MULTISHOT: u32 = 0x8000_0000;

pub(crate) fn is_cancellation(mask: u32) -> bool {
    mask & !DN_MULTISHOT == 0
}

fn events(mask: u32) -> FsEvents {
    let mut result = FsEvents::empty();
    for (bit, events) in [
        (DN_ACCESS, FsEvents::ACCESS),
        (DN_MODIFY, FsEvents::MODIFY),
        (DN_CREATE, FsEvents::CREATE | FsEvents::MOVED_TO),
        (DN_DELETE, FsEvents::DELETE | FsEvents::MOVED_FROM),
        (DN_RENAME, FsEvents::RENAME),
        (DN_ATTRIB, FsEvents::ATTRIB),
    ] {
        if mask & bit != 0 {
            result |= events;
        }
    }
    result
}

struct Watch {
    table: usize,
    file: Weak<dyn FileLike>,
    fd: FileDesc,
    events: FsEvents,
    multishot: bool,
}

impl Watch {
    fn matches(&self, table: usize, file: &Arc<dyn FileLike>) -> bool {
        self.table == table && core::ptr::addr_eq(self.file.as_ptr(), Arc::as_ptr(file))
    }
}

pub(super) struct DirectoryWatches {
    watches: SpinLock<Vec<Watch>>,
    fs: Weak<dyn FileSystem>,
    interesting: AtomicFsEvents,
}

impl DirectoryWatches {
    pub(super) fn new(fs: &Arc<dyn FileSystem>) -> Self {
        Self {
            watches: SpinLock::new(Vec::new()),
            fs: Arc::downgrade(fs),
            interesting: AtomicFsEvents::new(FsEvents::empty()),
        }
    }

    pub(super) fn add(&self, table: usize, file: &Arc<dyn FileLike>, fd: FileDesc, mask: u32) {
        let mut watches = self.watches.lock();
        let requested = events(mask);
        if let Some(watch) = watches.iter_mut().find(|w| w.matches(table, file)) {
            watch.fd = fd;
            watch.events |= requested;
            watch.multishot |= mask & DN_MULTISHOT != 0;
        } else {
            watches.push(Watch {
                table,
                file: Arc::downgrade(file),
                fd,
                events: requested,
                multishot: mask & DN_MULTISHOT != 0,
            });
            file.path()
                .fs()
                .fs_event_subscriber_stats()
                .add_subscriber();
        }
        let current = self.interesting.load(Ordering::Relaxed);
        self.interesting
            .store(current | requested, Ordering::Relaxed);
    }

    fn refresh(&self, watches: &[Watch]) {
        let mask = watches
            .iter()
            .fold(FsEvents::empty(), |mask, w| mask | w.events);
        self.interesting.store(mask, Ordering::Relaxed);
    }

    pub(super) fn remove(&self, table: usize, file: &Arc<dyn FileLike>) {
        let mut watches = self.watches.lock();
        if let Some(index) = watches.iter().position(|w| w.matches(table, file)) {
            watches.swap_remove(index);
            self.refresh(&watches);
            file.path()
                .fs()
                .fs_event_subscriber_stats()
                .remove_subscriber();
        }
    }

    pub(super) fn notify(&self, event: FsEvents) {
        if !self.interesting.load(Ordering::Relaxed).intersects(event) {
            return;
        }
        let mut signals = Vec::new();
        let mut watches = self.watches.lock();
        let before = watches.len();
        watches.retain(|watch| {
            if !watch.events.intersects(event) {
                return true;
            }
            if let Some(file) = watch.file.upgrade() {
                signals.push((file, watch.fd));
            }
            watch.multishot
        });
        let removed = before - watches.len();
        if removed != 0 {
            self.refresh(&watches);
        }
        drop(watches);
        if removed != 0
            && let Some(fs) = self.fs.upgrade()
        {
            fs.fs_event_subscriber_stats().remove_subscribers(removed);
        }
        // Signal queues and owner credentials may need sleeping locks.
        for (file, fd) in signals {
            file.common().owner().notify_message(fd.into());
        }
    }
}

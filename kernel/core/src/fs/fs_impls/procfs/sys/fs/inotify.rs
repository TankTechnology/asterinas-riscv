// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::{InodeType, mkmod},
        procfs::{
            ProcDir, StaticEntry,
            template::{
                ProcDirOps, ProcFile, ProcFileOps, ReaddirEntry, listed_entries_from_table,
                lookup_child_from_table, read_u64_from, visit_listed_entries,
            },
        },
        vfs::{inode::Inode, notify::inotify::InotifyLimit},
    },
    prelude::*,
};

/// Represents `/proc/sys/fs/inotify`.
pub(super) struct InotifyDirOps;

impl InotifyDirOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(Self, parent, mkmod!(a+rx))
    }

    const ENTRIES: &'static [StaticEntry] = &[
        ("max_queued_events", InodeType::File, |parent| {
            InotifyLimitFileOps::new_inode(InotifyLimit::QueuedEvents, parent)
        }),
        ("max_user_instances", InodeType::File, |parent| {
            InotifyLimitFileOps::new_inode(InotifyLimit::UserInstances, parent)
        }),
        ("max_user_watches", InodeType::File, |parent| {
            InotifyLimitFileOps::new_inode(InotifyLimit::UserWatches, parent)
        }),
    ];
}

impl ProcDirOps for InotifyDirOps {
    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        lookup_child_from_table(name, Self::ENTRIES, |new_inode| {
            new_inode(this_dir.this_weak().clone())
        })
        .ok_or_else(|| errno!(ENOENT, "the inotify limit does not exist"))
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        visit_listed_entries(offset, listed_entries_from_table(Self::ENTRIES), visit_fn)
    }
}

struct InotifyLimitFileOps(InotifyLimit);

impl InotifyLimitFileOps {
    fn new_inode(limit: InotifyLimit, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(limit), parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOps for InotifyLimitFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", self.0.get())?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader) -> Result<usize> {
        if offset != 0 {
            return Err(errno!(EINVAL, "inotify limit writes must start at zero"));
        }
        let (value, len) = read_u64_from(reader)?;
        self.0.set(value)?;
        Ok(len)
    }
}

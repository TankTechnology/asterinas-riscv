// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;
use ostd::task::Task;

use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, InodeType, PerOpenFileOps, StatusFlags, mkmod},
        procfs::{
            ProcDir, StaticEntry,
            template::{
                ProcDirOps, ProcFile, ProcFileOpsByHandle, ReaddirEntry, listed_entries_from_table,
                lookup_child_from_table, read_i32_from, visit_listed_entries,
            },
        },
        vfs::inode::{FileOps, Inode},
    },
    ipc::posix_queue::{QueueLimit, QueueLimits},
    prelude::*,
    process::{
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable},
    },
};

/// Represents `/proc/sys/fs/mqueue`.
pub(super) struct QueueLimitsDir;

impl QueueLimitsDir {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(Self, parent, mkmod!(a+rx))
    }

    const ENTRIES: &'static [StaticEntry] = &[
        ("queues_max", InodeType::File, |parent| {
            LimitFile::new_inode(QueueLimit::Queues, parent)
        }),
        ("msg_max", InodeType::File, |parent| {
            LimitFile::new_inode(QueueLimit::MaxMessages, parent)
        }),
        ("msgsize_max", InodeType::File, |parent| {
            LimitFile::new_inode(QueueLimit::MaxSize, parent)
        }),
        ("msg_default", InodeType::File, |parent| {
            LimitFile::new_inode(QueueLimit::DefaultMessages, parent)
        }),
        ("msgsize_default", InodeType::File, |parent| {
            LimitFile::new_inode(QueueLimit::DefaultSize, parent)
        }),
    ];
}

impl ProcDirOps for QueueLimitsDir {
    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        lookup_child_from_table(name, Self::ENTRIES, |new_inode| {
            new_inode(this_dir.this_weak().clone())
        })
        .ok_or_else(|| Error::with_message(Errno::ENOENT, "the message queue limit does not exist"))
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        visit_listed_entries(offset, listed_entries_from_table(Self::ENTRIES), visit_fn)
    }
}

struct LimitFile(QueueLimit);

impl LimitFile {
    fn new_inode(key: QueueLimit, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(key), parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOpsByHandle for LimitFile {
    fn open(&self, access: AccessMode, _flags: StatusFlags) -> Result<Box<dyn PerOpenFileOps>> {
        let task = Task::current().unwrap();
        let ns = task.as_thread_local().unwrap().borrow_ns_proxy();
        let ipc = ns.unwrap().ipc_ns();
        let uid = task.as_posix_thread().unwrap().credentials().euid();
        if access.is_writable() && uid != ipc.sysctl_owner() {
            return Err(Errno::EACCES.into());
        }
        Ok(Box::new(LimitHandle {
            limits: ipc.posix_queues().limits.clone(),
            key: self.0,
        }))
    }
}

// An opened sysctl keeps addressing the same IPC namespace across setns.
struct LimitHandle {
    limits: Arc<SpinLock<QueueLimits>>,
    key: QueueLimit,
}

impl Pollable for LimitHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for LimitHandle {
    fn read_at(&self, offset: usize, writer: &mut VmWriter, _flags: StatusFlags) -> Result<usize> {
        let value = self.limits.lock().get(self.key);
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", value)?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader, _flags: StatusFlags) -> Result<usize> {
        if offset != 0 {
            return Err(Errno::EINVAL.into());
        }
        let (value, len) = read_i32_from(reader)?;
        self.limits.lock().set(self.key, value)?;
        Ok(len)
    }
}

impl PerOpenFileOps for LimitHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }
    fn is_offset_aware(&self) -> bool {
        true
    }
}

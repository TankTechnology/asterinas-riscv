// SPDX-License-Identifier: MPL-2.0

//! Namespace-relative System V IPC inventory.

use crate::{
    fs::{
        file::{InodeType, mkmod},
        procfs::{
            StaticEntry,
            template::{
                ProcDir, ProcDirOps, ProcFile, ProcFileOps, ReaddirEntry,
                listed_entries_from_table, lookup_child_from_table, visit_listed_entries,
            },
        },
        vfs::inode::Inode,
    },
    prelude::*,
};

pub(super) struct SysvipcDirOps;

impl SysvipcDirOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(Self, parent, mkmod!(a+rx))
    }

    const ENTRIES: &'static [StaticEntry] = &[
        ("shm", InodeType::File, |parent| {
            ProcFile::new(ShmFileOps, parent, mkmod!(a+r))
        }),
        ("msg", InodeType::File, |parent| {
            ProcFile::new(MessageFileOps, parent, mkmod!(a+r))
        }),
        ("sem", InodeType::File, |parent| {
            ProcFile::new(SemFileOps, parent, mkmod!(a+r))
        }),
    ];
}

impl ProcDirOps for SysvipcDirOps {
    fn lookup_child(&self, dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        lookup_child_from_table(name, Self::ENTRIES, |f| f(dir.this_weak().clone()))
            .ok_or_else(|| errno!(ENOENT, "IPC proc entry does not exist"))
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        visit_listed_entries(offset, listed_entries_from_table(Self::ENTRIES), visit)
    }
}

struct ShmFileOps;

impl ProcFileOps for ShmFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let task = ostd::task::Task::current().unwrap();
        let thread_local = task.as_thread_local().unwrap();
        let registry = thread_local
            .borrow_ns_proxy()
            .ipc_ns()
            .shared_memory()
            .clone();
        read_snapshot(&registry.proc_snapshot(), offset, writer)
    }
}

struct MessageFileOps;

impl ProcFileOps for MessageFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let task = ostd::task::Task::current().unwrap();
        let local = task.as_thread_local().unwrap();
        let queues = local.borrow_ns_proxy().ipc_ns().message_queues().clone();
        read_snapshot(&queues.proc_snapshot()?, offset, writer)
    }
}

struct SemFileOps;

impl ProcFileOps for SemFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let task = ostd::task::Task::current().unwrap();
        let local = task.as_thread_local().unwrap();
        let snapshot = local.borrow_ns_proxy().ipc_ns().proc_sem_snapshot();
        read_snapshot(&snapshot, offset, writer)
    }
}

fn read_snapshot(snapshot: &str, offset: usize, writer: &mut VmWriter) -> Result<usize> {
    let remaining = snapshot.as_bytes().get(offset..).unwrap_or_default();
    let len = remaining.len().min(writer.avail());
    writer.write_fallible(&mut VmReader::from(&remaining[..len]))?;
    Ok(len)
}

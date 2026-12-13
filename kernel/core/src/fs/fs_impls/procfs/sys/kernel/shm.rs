// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;
use ostd::task::{CurrentTask, Task};

use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, PerOpenFileOps, StatusFlags, mkmod},
        procfs::template::{
            ProcFile, ProcFileOps, ProcFileOpsByHandle, read_i32_from, read_u64_from,
        },
        vfs::inode::{FileOps, Inode},
    },
    ipc::shared_memory::shm_set::{ShmLimit, ShmRegistry},
    prelude::*,
    process::{
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable},
    },
};

pub(super) struct ShmLimitFileOps(ShmLimit);

impl ShmLimitFileOps {
    pub(super) fn max_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(ShmLimit::Max), parent, mkmod!(a+r, u+w))
    }
    pub(super) fn all_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(ShmLimit::All), parent, mkmod!(a+r, u+w))
    }
    pub(super) fn mni_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(ShmLimit::Mni), parent, mkmod!(a+r, u+w))
    }
}

fn current_registry(task: &CurrentTask) -> Arc<ShmRegistry> {
    let local = task.as_thread_local().unwrap();
    local.borrow_ns_proxy().ipc_ns().shared_memory().clone()
}

impl ProcFileOps for ShmLimitFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let value = current_registry(&Task::current().unwrap()).read_limit(self.0);
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", value)?;
        Ok(printer.bytes_written())
    }
    fn write_at(&self, offset: usize, reader: &mut VmReader) -> Result<usize> {
        if offset != 0 {
            return Err(errno!(EINVAL, "IPC limit writes must start at zero"));
        }
        let (value, len) = read_u64_from(reader)?;
        let task = Task::current().unwrap();
        let registry = current_registry(&task);
        registry.write_limit(self.0, value as usize, task.as_posix_thread().unwrap())?;
        Ok(len)
    }
}

pub(super) struct NextIdFile;

impl NextIdFile {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOpsByHandle for NextIdFile {
    fn open(&self, access: AccessMode, _flags: StatusFlags) -> Result<Box<dyn PerOpenFileOps>> {
        let task = Task::current().unwrap();
        let registry = current_registry(&task);
        if access.is_writable() && !registry.can_restore(task.as_posix_thread().unwrap()) {
            return Err(Errno::EACCES.into());
        }
        // The descriptor keeps its IPC namespace across a subsequent unshare.
        Ok(Box::new(NextIdHandle(registry)))
    }
}

struct NextIdHandle(Arc<ShmRegistry>);

impl Pollable for NextIdHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for NextIdHandle {
    fn read_at(&self, offset: usize, writer: &mut VmWriter, _flags: StatusFlags) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", self.0.next_id())?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader, _flags: StatusFlags) -> Result<usize> {
        let task = Task::current().unwrap();
        if !self.0.can_restore(task.as_posix_thread().unwrap()) {
            return Err(Errno::EPERM.into());
        }
        if offset != 0 {
            // Linux reports the full write but ignores trailing sysctl writes.
            let len = reader.remain();
            reader.skip(len);
            return Ok(len);
        }
        let (id, len) = read_i32_from(reader)?;
        self.0.set_next_id(id)?;
        Ok(len)
    }
}

impl PerOpenFileOps for NextIdHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;
use ostd::task::{CurrentTask, Task};

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps, read_u64_from},
        vfs::inode::Inode,
    },
    ipc::message_queue::{MessageLimit, MessageQueues},
    prelude::*,
    process::posix_thread::AsPosixThread,
};

pub(super) struct MessageLimitFileOps(MessageLimit);

impl MessageLimitFileOps {
    pub(super) fn max_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        Self::new_inode(MessageLimit::MaxMessageSize, parent)
    }

    pub(super) fn capacity_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        Self::new_inode(MessageLimit::DefaultCapacity, parent)
    }

    pub(super) fn count_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        Self::new_inode(MessageLimit::QueueCount, parent)
    }

    pub(super) fn next_id_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        Self::new_inode(MessageLimit::NextId, parent)
    }

    fn new_inode(limit: MessageLimit, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(limit), parent, mkmod!(a+r, u+w))
    }
}

fn current_queues(task: &CurrentTask) -> Arc<MessageQueues> {
    task.as_thread_local()
        .unwrap()
        .borrow_ns_proxy()
        .unwrap()
        .ipc_ns()
        .message_queues()
        .clone()
}

impl ProcFileOps for MessageLimitFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let task = Task::current().unwrap();
        let value = current_queues(&task).read_limit(self.0);
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", value)?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader) -> Result<usize> {
        if offset != 0 {
            return_errno_with_message!(Errno::EINVAL, "IPC limit writes must start at zero");
        }
        let (value, len) = read_u64_from(reader)?;
        let task = Task::current().unwrap();
        current_queues(&task).write_limit(self.0, value, task.as_posix_thread().unwrap())?;
        Ok(len)
    }
}

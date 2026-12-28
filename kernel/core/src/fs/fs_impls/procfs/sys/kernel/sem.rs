// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;
use ostd::task::Task;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
    process::posix_thread::AsPosixThread,
};

/// Represents the inode at `/proc/sys/kernel/sem`.
pub(super) struct SemLimitsFileOps;

impl SemLimitsFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOps for SemLimitsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let task = Task::current().unwrap();
        let ipc_ns = task
            .as_thread_local()
            .unwrap()
            .borrow_ns_proxy()
            .ipc_ns()
            .clone();
        let (semmsl, semmns, semopm, semmni) = ipc_ns.read_sem_limits();
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{semmsl} {semmns} {semopm} {semmni}")?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader) -> Result<usize> {
        if offset != 0 {
            return Err(errno!(EINVAL, "sem limits writes must start at zero"));
        }
        let count = reader.remain();
        if count == 0 || count > 128 {
            return Err(errno!(EINVAL, "invalid sem limits write length"));
        }
        let mut buf = [0u8; 128];
        reader
            .read_fallible(&mut VmWriter::from(&mut buf[..count]))
            .map_err(|(e, _)| e)?;
        let text = core::str::from_utf8(&buf[..count])
            .map_err(|_| errno!(EINVAL, "sem limits write is not utf8"))?;
        let mut fields = text.split_whitespace();
        let values = [
            fields.next().and_then(|s| s.parse::<u64>().ok()),
            fields.next().and_then(|s| s.parse::<u64>().ok()),
            fields.next().and_then(|s| s.parse::<u64>().ok()),
            fields.next().and_then(|s| s.parse::<u64>().ok()),
        ];
        if fields.next().is_some() {
            return Err(errno!(EINVAL, "expected four sem limit values"));
        }
        let (Some(semmsl), Some(semmns), Some(semopm), Some(semmni)) =
            (values[0], values[1], values[2], values[3])
        else {
            return Err(errno!(EINVAL, "expected four sem limit values"));
        };

        let task = Task::current().unwrap();
        let ipc_ns = task
            .as_thread_local()
            .unwrap()
            .borrow_ns_proxy()
            .ipc_ns()
            .clone();
        ipc_ns.write_sem_limits(
            task.as_posix_thread().unwrap(),
            (semmsl, semmns, semopm, semmni),
        )?;
        Ok(count)
    }
}

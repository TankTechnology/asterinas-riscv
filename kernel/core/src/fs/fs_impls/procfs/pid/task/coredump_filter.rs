// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::Ordering;

use aster_util::printer::VmPrinter;

use super::TidDirOps;
use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
    thread::Thread,
};

/// Represents the inode at `/proc/[pid]/task/[tid]/coredump_filter` (and `/proc/[pid]/coredump_filter`).
pub(super) struct CoredumpFilterFileOps(TidDirOps);

impl CoredumpFilterFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone()), parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOps for CoredumpFilterFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);

        let Some(process) = self.0.process() else {
            return Err(errno!(ESRCH, "the process does not exist"));
        };
        let mask = process.coredump_filter().load(Ordering::Relaxed);
        writeln!(printer, "{:08x}", mask)?;

        Ok(printer.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let mut buf = [0u8; 32];
        let max_len = reader.remain().min(buf.len());
        let mut sub = VmWriter::from(&mut buf[..max_len]).to_fallible();
        let read_bytes = reader.read_fallible(&mut sub)?;
        let s = core::str::from_utf8(&buf[..read_bytes])
            .map_err(|_| errno!(EINVAL, "invalid UTF-8 in coredump_filter"))?
            .trim();
        let val = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            u32::from_str_radix(hex, 16)
        } else {
            u32::from_str_radix(s, 16)
        }
        .map_err(|_| errno!(EINVAL, "invalid hex value for coredump_filter"))?;

        let Some(process) = self.0.process() else {
            return Err(errno!(ESRCH, "the process does not exist"));
        };
        process.coredump_filter().store(val, Ordering::Relaxed);

        Ok(read_bytes)
    }
}

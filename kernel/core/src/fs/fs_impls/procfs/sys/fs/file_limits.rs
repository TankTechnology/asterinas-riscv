// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::Ordering;

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::{file_usage, mkmod, set_file_max},
        procfs::template::{ProcFile, ProcFileOps, read_u64_from},
        vfs::inode::Inode,
    },
    prelude::*,
    process::{
        UserNamespace, credentials::capabilities::CapSet, posix_thread::AsPosixThread,
        rlimit::SYSCTL_NR_OPEN,
    },
    security::lsm::hooks as lsm_hooks,
};

enum FileLimit {
    NrOpen,
    Max,
    Usage,
}

pub(super) fn nr_open(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
    ProcFile::new(FileLimit::NrOpen, parent, mkmod!(a+r,u+w))
}
pub(super) fn file_max(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
    ProcFile::new(FileLimit::Max, parent, mkmod!(a+r,u+w))
}
pub(super) fn file_nr(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
    ProcFile::new(FileLimit::Usage, parent, mkmod!(a+r))
}

impl ProcFileOps for FileLimit {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        match self {
            Self::NrOpen => writeln!(printer, "{}", SYSCTL_NR_OPEN.load(Ordering::Relaxed))?,
            Self::Max => writeln!(printer, "{}", file_usage().1)?,
            Self::Usage => {
                let (used, max) = file_usage();
                writeln!(printer, "{used}\t0\t{max}")?;
            }
        }
        Ok(printer.bytes_written())
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader) -> Result<usize> {
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            current_thread!().as_posix_thread().unwrap(),
            CapSet::SYS_ADMIN,
        ))?;
        if offset != 0 {
            return Err(Error::new(Errno::EINVAL));
        }
        let (n, len) = read_u64_from(reader)?;
        match self {
            Self::Usage => return Err(Error::new(Errno::EACCES)),
            Self::Max if n > 0 && n <= i64::MAX as u64 => set_file_max(n),
            Self::NrOpen if (64..=2147483584).contains(&n) => {
                SYSCTL_NR_OPEN.store(n, Ordering::Relaxed)
            }
            _ => return Err(Error::new(Errno::EINVAL)),
        }
        Ok(len)
    }
}

// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps, read_u64_from},
        vfs::{inode::Inode, path::LinkProtection},
    },
    prelude::*,
    process::{UserNamespace, credentials::capabilities::CapSet, posix_thread::AsPosixThread},
    security::lsm::hooks as lsm_hooks,
};

pub(super) struct ProtectedLinksFileOps(LinkProtection);

impl ProtectedLinksFileOps {
    pub(super) fn hardlinks_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(LinkProtection::Hard), parent, mkmod!(a+r, u+w))
    }

    pub(super) fn symlinks_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(LinkProtection::Symbolic), parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOps for ProtectedLinksFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", u8::from(self.0.enabled()))?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader) -> Result<usize> {
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            current_thread!().as_posix_thread().unwrap(),
            CapSet::SYS_ADMIN,
        ))?;
        if offset != 0 {
            return Err(errno!(EINVAL, "link protection writes must start at zero"));
        }
        let (value, len) = read_u64_from(reader)?;
        if value > 1 {
            return Err(errno!(EINVAL, "link protection must be 0 or 1"));
        }
        self.0.set(value == 1);
        Ok(len)
    }
}

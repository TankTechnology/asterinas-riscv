// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
};

/// Read-only `/proc/sys` integer constant file (`overflowuid`, `overflowgid`,
/// `unprivileged_userns_clone`, `mount-max`, etc.).
pub struct ConstIntSysctlFileOps(u32);

impl ConstIntSysctlFileOps {
    pub fn overflow_uid_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(65534), parent, mkmod!(a+r))
    }

    pub fn overflow_gid_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(65534), parent, mkmod!(a+r))
    }

    pub fn unprivileged_userns_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(1), parent, mkmod!(a+r))
    }

    pub fn mount_max_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(100_000), parent, mkmod!(a+r))
    }

    pub fn max_namespaces_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(65536), parent, mkmod!(a+r))
    }
}

impl ProcFileOps for ConstIntSysctlFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", self.0)?;
        Ok(printer.bytes_written())
    }
}

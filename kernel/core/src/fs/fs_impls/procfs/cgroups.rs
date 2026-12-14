// SPDX-License-Identifier: MPL-2.0

//! This module offers `/proc/cgroups`, the table `systemd`, `docker` and
//! `lxc-checkconfig` read to learn which cgroup controllers the kernel has.
//!
//! Reference: <https://man7.org/linux/man-pages/man7/cgroups.7.html>
//!
//! All controllers use hierarchy zero and share the same group count.

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        cgroupfs,
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
};

/// The inode at `/proc/cgroups`.
pub(super) struct CgroupsFileOps;

impl CgroupsFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r))
    }
}

impl ProcFileOps for CgroupsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);

        // Linux separates the columns with tabs, and its first line is the
        // commented header.
        writeln!(printer, "#subsys_name\thierarchy\tnum_cgroups\tenabled")?;
        let count = cgroupfs::cgroup_count();
        for controller in cgroupfs::controller_names() {
            writeln!(printer, "{controller}\t0\t{count}\t1")?;
        }

        Ok(printer.bytes_written())
    }
}

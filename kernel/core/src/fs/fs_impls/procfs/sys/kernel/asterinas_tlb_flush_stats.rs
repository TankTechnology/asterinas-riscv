// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
    vm::vmar::flush_stats::{self, Site},
};

/// Read-only VM site counts, enabled with `asterinas.tlb_stats=1`.
pub(super) struct FlushStatsFileOps;

impl FlushStatsFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(u+r))
    }
}

impl ProcFileOps for FlushStatsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "enabled={}", u8::from(flush_stats::enabled()))?;
        writeln!(
            printer,
            "flush_site: cow_shared={} fresh={} unmap={} protect={} freeze={} remap={} fork={} cow_copy={}",
            Site::CowShared.count(),
            Site::Fresh.count(),
            Site::Unmap.count(),
            Site::Protect.count(),
            Site::Freeze.count(),
            Site::Remap.count(),
            Site::Fork.count(),
            Site::CowCopy.count(),
        )?;
        Ok(printer.bytes_written())
    }
}

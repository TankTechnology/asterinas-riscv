// SPDX-License-Identifier: MPL-2.0

//! Read-on-demand heterogeneous DMA coherency & domain telemetry (`/proc/asterinas_dma`).

use aster_util::printer::VmPrinter;

use crate::{
    device,
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
};

pub(super) struct AsterinasDmaFileOps;

impl AsterinasDmaFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r))
    }
}

impl ProcFileOps for AsterinasDmaFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        let line = device::dma_snapshot_line();
        write!(printer, "{line}")?;
        Ok(printer.bytes_written())
    }
}

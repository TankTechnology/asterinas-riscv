// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use super::template::{ProcFile, ProcFileOps};
use crate::{
    fs::{file::mkmod, vfs::inode::Inode},
    prelude::*,
};

pub(super) struct VmStatFileOps;

impl VmStatFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r))
    }
}

impl ProcFileOps for VmStatFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        let free_pages = osdk_frame_allocator::load_total_free_size() / PAGE_SIZE;
        writeln!(printer, "nr_free_pages {free_pages}")?;
        writeln!(printer, "pgfault {}", crate::thread::resolved_page_faults())?;
        Ok(printer.bytes_written())
    }
}

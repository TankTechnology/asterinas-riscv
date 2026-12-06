// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use super::template::{ProcFile, ProcFileOps};
use crate::{
    fs::{file::mkmod, vfs::inode::Inode},
    prelude::*,
};

pub(super) struct BuddyInfoFileOps;

impl BuddyInfoFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r))
    }
}

impl ProcFileOps for BuddyInfoFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        write!(printer, "Node    0, zone   Normal")?;
        for count in osdk_frame_allocator::load_free_chunks_by_order() {
            write!(printer, " {:6}", count)?;
        }
        writeln!(printer)?;
        Ok(printer.bytes_written())
    }
}

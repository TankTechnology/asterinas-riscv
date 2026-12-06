// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use super::template::{ProcFile, ProcFileOps};
use crate::{
    fs::{file::mkmod, vfs::inode::Inode},
    prelude::*,
};

pub(super) struct DiskStatsFileOps;

impl DiskStatsFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r))
    }
}

impl ProcFileOps for DiskStatsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        for device in aster_block::collect_all() {
            let id = device.id();
            let Some(stats) = aster_block::io_stats(id) else {
                continue;
            };
            // Report completed BIOs and logical sectors. Merge and timing fields are unavailable.
            writeln!(
                printer,
                "{} {} {} {} 0 {} 0 {} 0 {} 0 {} 0 0 0",
                id.major().get(),
                id.minor().get(),
                device.name(),
                stats.reads,
                stats.read_sectors,
                stats.writes,
                stats.write_sectors,
                stats.in_flight,
            )?;
        }
        Ok(printer.bytes_written())
    }
}

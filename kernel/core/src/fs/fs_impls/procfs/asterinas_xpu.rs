// SPDX-License-Identifier: MPL-2.0

//! Read-on-demand heterogeneous accelerator (XPU) topology, live queue load,
//! and power/thermal telemetry (`/proc/asterinas_xpu`).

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

pub(super) struct AsterinasXpuFileOps;

impl AsterinasXpuFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r))
    }
}

impl ProcFileOps for AsterinasXpuFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        let text = device::xpu_snapshot_text();
        write!(printer, "{text}")?;
        Ok(printer.bytes_written())
    }
}

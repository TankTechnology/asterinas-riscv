// SPDX-License-Identifier: MPL-2.0

//! Per-CPU task migration wait counters. These are system-wide diagnostics.

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
};

pub(super) struct HandoffFileOps;

impl HandoffFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(u+r))
    }
}

impl ProcFileOps for HandoffFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "tsc_hz {}", ostd::arch::tsc_freq())?;
        writeln!(printer, "cpu waiting waits total_ticks max_ticks")?;
        for cpu in ostd::cpu::all_cpus() {
            let stats = ostd::task::handoff_stats(cpu);
            writeln!(
                printer,
                "{} {} {} {} {}",
                u32::from(cpu),
                u8::from(stats.waiting),
                stats.waits,
                stats.total_ticks,
                stats.max_ticks
            )?;
        }
        Ok(printer.bytes_written())
    }
}

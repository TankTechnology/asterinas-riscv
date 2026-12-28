// SPDX-License-Identifier: MPL-2.0

//! Linux device, major-number, and interrupt statistics (`/proc/devices`, `/proc/diskstats`, `/proc/interrupts`).

use aster_softirq::iter_irq_counts_on_cpu;
use aster_util::printer::VmPrinter;
use ostd::util::id_set::Id;

use crate::{
    device::registry::char,
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
};

/// Read-only enumeration of registered device-number owners (`/proc/devices`).
pub(super) struct DevicesFileOps;

impl DevicesFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r))
    }
}

impl ProcFileOps for DevicesFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let characters = char::major_devices();
        let blocks = aster_block::major_devices();
        let mut printer = VmPrinter::new_skip(writer, offset);

        writeln!(printer, "Character devices:")?;
        for (major, name) in characters {
            writeln!(printer, "{major:3} {name}")?;
        }
        writeln!(printer)?;

        writeln!(printer, "Block devices:")?;
        for (major, name) in blocks {
            writeln!(printer, "{major:3} {name}")?;
        }

        Ok(printer.bytes_written())
    }
}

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
            let Some(stats) = device.io_stats() else {
                continue;
            };
            let id = device.id();
            writeln!(
                printer,
                "{} {} {} {stats}",
                id.major().get(),
                id.minor().get(),
                device.name()
            )?;
        }
        Ok(printer.bytes_written())
    }
}

pub(super) struct InterruptsFileOps;

impl InterruptsFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r))
    }
}

impl ProcFileOps for InterruptsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        let mut columns = Vec::new();
        write!(printer, "     ")?;
        for cpu in ostd::cpu::all_cpus() {
            write!(printer, "       CPU{:<3}", cpu.as_usize())?;
            columns.push(iter_irq_counts_on_cpu(cpu));
        }
        writeln!(printer)?;

        // Use the same line numbers as /proc/stat. OSTD does not expose
        // portable IRQ controller or driver names for these lines.
        let mut row = Vec::with_capacity(columns.len());
        for irq in 0.. {
            row.clear();
            row.extend(columns.iter_mut().filter_map(Iterator::next));
            if row.is_empty() {
                break;
            }
            if row.iter().all(|count| *count == 0) {
                continue;
            }
            write!(printer, "{irq:4}:")?;
            for count in &row {
                write!(printer, " {count:12}")?;
            }
            writeln!(printer)?;
        }
        Ok(printer.bytes_written())
    }
}

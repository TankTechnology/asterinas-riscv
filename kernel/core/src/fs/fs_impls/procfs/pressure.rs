// SPDX-License-Identifier: MPL-2.0

//! This module offers `/proc/pressure/{cpu,memory,io}`, the pressure stall
//! information (PSI) that `systemd-oomd`, `systemd`'s own oom heuristics, and
//! monitoring agents open on every start.
//!
//! Reference: <https://docs.kernel.org/accounting/psi.html>
//!
//! CPU runqueue waits, memory.high throttling, and synchronous BIO waits are measured. The values
//! are recent wall-time fractions, with one-second history resolution.

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::{InodeType, mkmod},
        procfs::template::{
            ProcDir, ProcDirOps, ProcFile, ProcFileOps, ReaddirEntry, listed_entries_from_table,
            lookup_child_from_table, visit_listed_entries,
        },
        vfs::inode::Inode,
    },
    prelude::*,
};

/// The inode at `/proc/pressure`.
pub(super) struct PressureDirOps;

impl PressureDirOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(Self, parent, mkmod!(a+rx))
    }

    const STATIC_ENTRIES: &'static [(
        &'static str,
        InodeType,
        fn(Weak<dyn Inode>) -> Arc<dyn Inode>,
    )] = &[
        ("cpu", InodeType::File, |parent| {
            ProcFile::new(
                PressureFileOps {
                    resource: PressureResource::Cpu,
                },
                parent,
                mkmod!(a+r),
            )
        }),
        ("memory", InodeType::File, |parent| {
            ProcFile::new(
                PressureFileOps {
                    resource: PressureResource::Memory,
                },
                parent,
                mkmod!(a+r),
            )
        }),
        ("io", InodeType::File, |parent| {
            ProcFile::new(
                PressureFileOps {
                    resource: PressureResource::Io,
                },
                parent,
                mkmod!(a+r),
            )
        }),
    ];
}

impl ProcDirOps for PressureDirOps {
    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        if let Some(child) = lookup_child_from_table(name, Self::STATIC_ENTRIES, |f| {
            (f)(this_dir.this_weak().clone())
        }) {
            return Ok(child);
        }
        return Err(errno!(ENOENT, "the file does not exist"));
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        visit_listed_entries(
            offset,
            listed_entries_from_table(Self::STATIC_ENTRIES),
            visit_fn,
        )
    }
}

#[derive(Clone, Copy)]
enum PressureResource {
    Cpu,
    Memory,
    Io,
}

struct PressureFileOps {
    resource: PressureResource,
}

impl ProcFileOps for PressureFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);

        let ([avg10, avg60, avg300], total) = match self.resource {
            PressureResource::Cpu => crate::pressure::CPU.read(),
            PressureResource::Memory => crate::pressure::MEMORY.read(),
            PressureResource::Io => crate::pressure::IO.read(),
        };
        writeln!(
            printer,
            "some avg10={}.{:02} avg60={}.{:02} avg300={}.{:02} total={total}",
            avg10 / 100,
            avg10 % 100,
            avg60 / 100,
            avg60 % 100,
            avg300 / 100,
            avg300 % 100
        )?;
        if !matches!(self.resource, PressureResource::Cpu) {
            writeln!(printer, "full avg10=0.00 avg60=0.00 avg300=0.00 total=0")?;
        }

        Ok(printer.bytes_written())
    }
}

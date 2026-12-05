// SPDX-License-Identifier: MPL-2.0

//! Privileged syscall tracing controls and per-open snapshots under `/proc/trace`.
//!
//! The snapshot retains host process and thread IDs and syscall numbers or
//! results. It captures no syscall arguments. Only callers with SYS_ADMIN in
//! the initial user namespace can operate the interface.

use core::fmt::Write;

use aster_util::printer::VmPrinter;

use super::template::{
    ListedEntry, ProcDir, ProcDirOps, ProcFile, ProcFileOps, ProcFileOpsByHandle, ReaddirEntry,
    listed_entries_from_table, lookup_child_from_table, visit_listed_entries,
};
use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, InodeType, PerOpenFileOps, StatusFlags, mkmod},
        vfs::inode::{FileOps, Inode},
    },
    prelude::*,
    process::{
        UserNamespace,
        credentials::capabilities::CapSet,
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable},
    },
    security::lsm::hooks as lsm_hooks,
    trace::{self, Switch, SyscallEvent},
};

#[derive(Clone, Copy)]
pub(super) enum TraceDir {
    Root,
    Events,
    Syscalls,
    Event(SyscallEvent),
}

#[derive(Clone, Copy)]
enum Entry {
    Dir(TraceDir),
    Snapshot,
    Enable(Switch),
    AvailableEvents,
    Format(SyscallEvent),
}

impl TraceDir {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(Self::Root, parent, mkmod!(u+rx))
    }

    fn table(self) -> &'static [(&'static str, InodeType, Entry)] {
        const ROOT: &[(&str, InodeType, Entry)] = &[
            ("trace", InodeType::File, Entry::Snapshot),
            (
                "tracing_on",
                InodeType::File,
                Entry::Enable(Switch::Tracing),
            ),
            ("available_events", InodeType::File, Entry::AvailableEvents),
            ("events", InodeType::Dir, Entry::Dir(TraceDir::Events)),
        ];
        const EVENTS: &[(&str, InodeType, Entry)] =
            &[("syscall", InodeType::Dir, Entry::Dir(TraceDir::Syscalls))];
        const SYSCALLS: &[(&str, InodeType, Entry)] = &[
            (
                SyscallEvent::ALL[0].0,
                InodeType::Dir,
                Entry::Dir(TraceDir::Event(SyscallEvent::ALL[0].1)),
            ),
            (
                SyscallEvent::ALL[1].0,
                InodeType::Dir,
                Entry::Dir(TraceDir::Event(SyscallEvent::ALL[1].1)),
            ),
        ];
        const ENTER: &[(&str, InodeType, Entry)] = &[
            (
                "enable",
                InodeType::File,
                Entry::Enable(Switch::Event(SyscallEvent::Enter)),
            ),
            (
                "format",
                InodeType::File,
                Entry::Format(SyscallEvent::Enter),
            ),
        ];
        const EXIT: &[(&str, InodeType, Entry)] = &[
            (
                "enable",
                InodeType::File,
                Entry::Enable(Switch::Event(SyscallEvent::Exit)),
            ),
            ("format", InodeType::File, Entry::Format(SyscallEvent::Exit)),
        ];

        match self {
            Self::Root => ROOT,
            Self::Events => EVENTS,
            Self::Syscalls => SYSCALLS,
            Self::Event(SyscallEvent::Enter) => ENTER,
            Self::Event(SyscallEvent::Exit) => EXIT,
        }
    }
}

impl ProcDirOps for TraceDir {
    fn lookup_child(&self, dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        let parent = dir.this_weak().clone();
        lookup_child_from_table(name, self.table(), |entry| match entry {
            Entry::Dir(dir) => ProcDir::new(dir, parent.clone(), mkmod!(u+rx)),
            Entry::Snapshot => ProcFile::new(TraceFile, parent.clone(), mkmod!(u+r)),
            Entry::Enable(switch) => {
                ProcFile::new(ControlFile(switch), parent.clone(), mkmod!(u+rw))
            }
            Entry::AvailableEvents | Entry::Format(_) => {
                ProcFile::new(EventInfo(entry), parent.clone(), mkmod!(u+r))
            }
        })
        .ok_or_else(|| Error::new(Errno::ENOENT))
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visitor: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        visit_listed_entries(offset, listed_entries_from_table(self.table()), visitor)
    }
}

fn check_access() -> Result<()> {
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        UserNamespace::get_init_singleton().as_ref(),
        current_thread!().as_posix_thread().unwrap(),
        CapSet::SYS_ADMIN,
    ))
}

struct TraceFile;

impl ProcFileOpsByHandle for TraceFile {
    fn open(&self, _: AccessMode, _: StatusFlags) -> Result<Box<dyn PerOpenFileOps>> {
        check_access()?;
        Ok(Box::new(TraceSnapshot(trace::snapshot()?)))
    }
}

struct TraceSnapshot(String);

impl FileOps for TraceSnapshot {
    fn read_at(&self, offset: usize, writer: &mut VmWriter, _: StatusFlags) -> Result<usize> {
        check_access()?;
        let bytes = self.0.as_bytes().get(offset..).unwrap_or_default();
        let bytes = &bytes[..bytes.len().min(writer.avail())];
        Ok(writer
            .write_fallible(&mut VmReader::from(bytes))
            .map_err(|(err, _)| err)?)
    }

    fn write_at(&self, _: usize, _: &mut VmReader, _: StatusFlags) -> Result<usize> {
        return_errno_with_message!(Errno::EPERM, "the trace snapshot is read-only");
    }
}

impl Pollable for TraceSnapshot {
    fn poll(&self, mask: IoEvents, _: Option<&mut PollHandle>) -> IoEvents {
        mask & IoEvents::IN
    }
}

impl PerOpenFileOps for TraceSnapshot {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

struct ControlFile(Switch);

impl ProcFileOps for ControlFile {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        check_access()?;
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", u8::from(self.0.enabled()))?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, _: usize, reader: &mut VmReader) -> Result<usize> {
        check_access()?;
        let mut bytes = [0; 16];
        if reader.remain() > bytes.len() {
            return_errno_with_message!(Errno::EINVAL, "expected 0 or 1");
        }
        let count = reader
            .read_fallible(&mut VmWriter::from(&mut bytes[..]))
            .map_err(|(err, _)| err)?;
        let text = core::str::from_utf8(&bytes[..count]).map_err(|_| Errno::EINVAL)?;
        let enabled = match text.trim() {
            "0" => false,
            "1" => true,
            _ => return_errno_with_message!(Errno::EINVAL, "expected 0 or 1"),
        };
        self.0.set_enabled(enabled)?;
        Ok(count)
    }
}

struct EventInfo(Entry);

impl ProcFileOps for EventInfo {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        check_access()?;
        let mut printer = VmPrinter::new_skip(writer, offset);
        match self.0 {
            Entry::AvailableEvents => {
                for (name, _) in SyscallEvent::ALL {
                    writeln!(printer, "syscall:{}", name)?;
                }
            }
            Entry::Format(event) => {
                writeln!(
                    printer,
                    "name: {}\nID: {}\nformat:",
                    event.name(),
                    event.id()
                )?;
                writeln!(printer, "\tfield:nr u64; field:pid u32; field:tid u32")?;
                if matches!(event, SyscallEvent::Exit) {
                    writeln!(printer, "\tfield:ret isize|null")?;
                }
            }
            _ => unreachable!(),
        }
        Ok(printer.bytes_written())
    }
}

// SPDX-License-Identifier: MPL-2.0

//! `/proc/[pid]/task/[tid]/smaps` (and `/proc/[pid]/smaps`): the memory map
//! with per-mapping statistics.
//!
//! Only measured size, resident RAM, locked RAM and mapping flags are exposed.
//! PSS, dirty/clean sharing and swap fields remain unsupported and are omitted.
//! The header line of each entry is the `maps` line, so both files agree on
//! addresses, permissions and paths.
//!
//! Reference: <https://man7.org/linux/man-pages/man5/proc_pid_smaps.5.html>

use core::fmt::{self, Write};

use super::TidDirOps;
use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, PerOpenFileOps, StatusFlags, mkmod},
        procfs::template::{ProcFile, ProcFileOpsByHandle},
        vfs::inode::{FileOps, Inode},
    },
    prelude::*,
    process::{
        VmarSnapshot,
        posix_thread::{AsPosixThread, alien_access::AlienAccessMode},
        signal::{PollHandle, Pollable},
    },
    thread::Thread,
    vm::vmar::{VMAR_CAP_ADDR, VMAR_LOWEST_ADDR},
};

/// Represents the inode at `/proc/[pid]/task/[tid]/smaps` (and `/proc/[pid]/smaps`).
pub(super) struct SmapsFileOps(TidDirOps, View);

#[derive(Clone, Copy)]
enum View {
    Mappings,
    Rollup,
}

impl SmapsFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone(), View::Mappings), parent, mkmod!(a+r))
    }

    pub(super) fn new_rollup_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone(), View::Rollup), parent, mkmod!(a+r))
    }
}

impl ProcFileOpsByHandle for SmapsFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn open(
        &self,
        _access_mode: AccessMode,
        _status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        let Some(process) = self.0.process() else {
            return Err(errno!(ESRCH, "the process does not exist"));
        };
        let vmar_guard = process.lock_vmar();
        process
            .main_thread()
            .as_posix_thread()
            .unwrap()
            .check_alien_access_from(
                current_thread!().as_posix_thread().unwrap(),
                AlienAccessMode::READ_WITH_FS_CREDS,
            )
            .map_err(|_| errno!(EACCES, "alien access is denied"))?;

        let vmar = vmar_guard.snapshot();
        Ok(Box::new(SmapsFileHandle(
            self.0.clone(),
            vmar,
            Mutex::new(None),
            self.1,
        )))
    }
}

/// A file handle opened from `/proc/[pid]/task/[tid]/smaps`.
struct SmapsFileHandle(TidDirOps, VmarSnapshot, Mutex<Option<String>>, View);

impl Pollable for SmapsFileHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        (IoEvents::IN | IoEvents::OUT) & mask
    }
}

impl FileOps for SmapsFileHandle {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        // Render into bounded kernel memory before copying to userspace: the
        // destination can fault and must not do so under a VMAR/page-table lock.
        let mut cached = self.2.lock();
        if cached.is_none() || offset == 0 {
            let process = self
                .0
                .process()
                .ok_or_else(|| errno!(ESRCH, "the process has exited"))?;
            let vmar_guard = process.lock_vmar();
            if !vmar_guard.is_same_as(&self.1) {
                return Ok(0);
            }
            let Some(vmar) = vmar_guard.as_ref() else {
                return Ok(0);
            };
            let mut snapshot = BoundedSnapshot(String::new());
            if matches!(self.3, View::Rollup) {
                // The VMAR read guard fixes the extent of the disjoint mappings.
                // Only aggregate resident bytes. PSS needs per-frame map counts.
                let mappings = vmar.query(VMAR_LOWEST_ADDR..VMAR_CAP_ADDR);
                let mut first = None;
                let mut end = 0;
                let mut resident = 0;
                for mapping in mappings.iter() {
                    first.get_or_insert(mapping.map_to_addr());
                    end = mapping.map_end();
                    resident += mapping.resident_sample(vmar.vm_space())?.0;
                }
                if let Some(start) = first {
                    writeln!(
                        snapshot,
                        "{start:08x}-{end:08x} ---p 00000000 00:00 0          [rollup]"
                    )
                    .map_err(|_| errno!(EFAULT, "cannot print rollup range"))?;
                    writeln!(snapshot, "Rss: {:>19} kB", resident / 1024)
                        .map_err(|_| errno!(EFAULT, "cannot print rollup RSS"))?;
                }
            } else {
                let current = current_thread!();
                let fs = current.as_posix_thread().unwrap().read_fs();
                let resolver = fs
                    .as_ref()
                    .ok_or_else(|| errno!(ESRCH, "the task has exited"))?
                    .resolver()
                    .read();
                let heap = vmar.process_vm().heap().lock();
                let mappings = vmar.query(VMAR_LOWEST_ADDR..VMAR_CAP_ADDR);
                for mapping in mappings.iter() {
                    mapping.print_to_maps(&mut snapshot, vmar, &heap, &resolver)?;
                    mapping.print_smaps_stats(&mut snapshot, vmar.vm_space())?;
                }
            }
            *cached = Some(snapshot.0);
        }

        let snapshot = cached.as_ref().unwrap().as_bytes();
        let Some(remaining) = snapshot.get(offset..) else {
            return Ok(0);
        };
        let len = remaining.len().min(writer.avail());
        let mut reader = VmReader::from(&remaining[..len]);
        Ok(writer.write_fallible(&mut reader).map_err(|(err, _)| err)?)
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        return Err(errno!(EPERM, "`/proc/[pid]/smaps` is not writable"));
    }
}

impl PerOpenFileOps for SmapsFileHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

/// Avoid unbounded per-open allocations for a process with many mappings.
struct BoundedSnapshot(String);

impl Write for BoundedSnapshot {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
        if value.len() > MAX_SNAPSHOT_BYTES - self.0.len() {
            return Err(fmt::Error);
        }
        self.0.push_str(value);
        Ok(())
    }
}

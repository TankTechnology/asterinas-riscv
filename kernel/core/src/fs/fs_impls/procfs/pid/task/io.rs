// SPDX-License-Identifier: MPL-2.0

//! Thread and process I/O statistics. Process records include retired threads
//! and reaped children, while task records reflect only the selected thread.

#![short_vis_path::add(pid)]

use alloc::format;

use super::{super::PidDirOps, TidDirOps};
use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, PerOpenFileOps, StatusFlags, mkmod},
        procfs::template::{ProcFile, ProcFileOpsByHandle},
        vfs::inode::{FileOps, Inode},
    },
    prelude::*,
    process::{
        IoCounts, VmarSnapshot, family_usage_counts,
        posix_thread::{AsPosixThread, alien_access::AlienAccessMode},
        signal::{PollHandle, Pollable},
    },
    thread::Thread,
};

pub(in pid) struct IoFileOps(TidDirOps, Scope);

#[derive(Clone, Copy)]
enum Scope {
    Thread,
    Process,
}

impl IoFileOps {
    pub(super) fn new_thread_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone(), Scope::Thread), parent, mkmod!(u+r))
    }

    pub(in pid) fn new_process_inode(dir: &PidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(
            Self(dir.tid_dir_ops().clone(), Scope::Process),
            parent,
            mkmod!(u+r),
        )
    }
}

fn check_access(thread: &Thread) -> Result<()> {
    thread
        .as_posix_thread()
        .unwrap()
        .check_alien_access_from(
            current_thread!().as_posix_thread().unwrap(),
            AlienAccessMode::READ_WITH_FS_CREDS,
        )
        .map_err(|_| errno!(EACCES, "access to task I/O counters denied"))
}

impl ProcFileOpsByHandle for IoFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn open(
        &self,
        access_mode: AccessMode,
        _status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        if access_mode.is_writable() {
            return Err(errno!(EACCES, "io is not writable"));
        }
        let (thread, process) = self.0.thread_and_process().ok_or(Errno::ESRCH)?;
        let guard = process.lock_vmar();
        check_access(&thread)?;
        Ok(Box::new(IoHandle {
            thread: Arc::downgrade(&thread),
            vm: guard.snapshot(),
            scope: self.1,
            record: Mutex::new(None),
        }))
    }
}

struct IoHandle {
    thread: Weak<Thread>,
    vm: VmarSnapshot,
    scope: Scope,
    record: Mutex<Option<Arc<str>>>,
}

impl FileOps for IoHandle {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let thread = self.thread.upgrade().ok_or(Errno::ESRCH)?;
        let posix = thread.as_posix_thread().unwrap();
        let process = posix.weak_process().upgrade().ok_or(Errno::ESRCH)?;

        // Aggregate without holding the VMAR lock. Before returning any data,
        // revalidate the VM and caller credentials, even for cached chunks.
        let output = {
            let mut record = self.record.lock();
            if offset == 0 || record.is_none() {
                let counts = match self.scope {
                    Scope::Process => family_usage_counts(&process).io,
                    Scope::Thread => posix.usage.io.snapshot(),
                };
                *record = Some(format_io(counts).into());
            }
            record.as_ref().unwrap().clone()
        };
        let guard = process.lock_vmar();
        if !guard.is_same_as(&self.vm) {
            return Ok(0);
        }
        check_access(&thread)?;
        let mut reader = VmReader::from(&output.as_bytes()[offset.min(output.len())..]);
        Ok(writer.write_fallible(&mut reader).map_err(|(err, _)| err)?)
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EACCES, "io is not writable"))
    }
}

impl Pollable for IoHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & IoEvents::IN
    }
}

impl PerOpenFileOps for IoHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }
    fn is_offset_aware(&self) -> bool {
        true
    }
}

fn format_io(stats: IoCounts) -> String {
    format!(
        "rchar: {}\nwchar: {}\nsyscr: {}\nsyscw: {}\nread_bytes: {}\nwrite_bytes: {}\ncancelled_write_bytes: 0\n",
        stats.rchar, stats.wchar, stats.syscr, stats.syscw, stats.read_bytes, stats.write_bytes,
    )
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn io_format_matches_proc() {
        let counts = IoCounts {
            rchar: 1,
            wchar: 2,
            syscr: 3,
            syscw: 4,
            read_bytes: 5,
            write_bytes: 6,
        };
        assert_eq!(
            format_io(counts),
            "rchar: 1\nwchar: 2\nsyscr: 3\nsyscw: 4\nread_bytes: 5\nwrite_bytes: 6\ncancelled_write_bytes: 0\n"
        );
    }

    #[ktest]
    fn io_is_listed_once_per_scope() {
        assert_eq!(
            TidDirOps::STATIC_ENTRIES
                .iter()
                .filter(|entry| entry.0 == "io")
                .count(),
            1
        );
        assert_eq!(
            PidDirOps::STATIC_ENTRIES
                .iter()
                .filter(|entry| entry.0 == "io")
                .count(),
            1
        );
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Per-thread scheduling statistics exposed through `/proc/[pid]/schedstat` and
//! `/proc/[pid]/task/[tid]/schedstat`.
//!
//! Linux documents the three fields as CPU runtime, runnable-queue delay, and
//! the number of timeslices run. The first two fields are nanoseconds.

use alloc::format;

use super::TidDirOps;
use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, PerOpenFileOps, StatusFlags, mkmod},
        procfs::template::{ProcFile, ProcFileOpsByHandle},
        vfs::inode::{FileOps, Inode},
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    thread::Thread,
};

/// Represents the inode at `/proc/[pid]/task/[tid]/schedstat` (and also
/// `/proc/[pid]/schedstat`).
pub(super) struct SchedstatFileOps(TidDirOps);

impl SchedstatFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone()), parent, mkmod!(a+r))
    }
}

impl ProcFileOpsByHandle for SchedstatFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn open(
        &self,
        access_mode: AccessMode,
        _status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        if access_mode.is_writable() {
            return Err(errno!(EACCES, "schedstat is not writable"));
        }
        Ok(Box::new(SchedstatHandle {
            dir: self.0.clone(),
            record: Mutex::new(None),
        }))
    }
}

struct SchedstatHandle {
    dir: TidDirOps,
    record: Mutex<Option<Arc<str>>>,
}

impl SchedstatHandle {
    fn snapshot(&self) -> Result<Arc<str>> {
        let Some((thread, _)) = self.dir.thread_and_process() else {
            return Err(errno!(ESRCH, "the thread or the process does not exist"));
        };

        let frequency = ostd::arch::cycle_freq();
        let Some(snapshot) = thread
            .sched_attr()
            .sched_info()
            .snapshot_at_frequency(frequency)
        else {
            return Err(errno!(EIO, "the scheduler clock frequency is zero"));
        };

        let output = format_schedstat(
            snapshot.runtime_ns,
            snapshot.run_delay_ns,
            snapshot.dispatches,
        );
        Ok(output.into())
    }
}

impl Pollable for SchedstatHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for SchedstatHandle {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        // Keep partial reads and EOF on the same record even if a counter
        // gains a digit. A new read from the beginning refreshes the sample.
        let output = {
            let mut record = self.record.lock();
            if offset == 0 || record.is_none() {
                *record = Some(self.snapshot()?);
            }
            record.as_ref().unwrap().clone()
        };
        let mut reader = VmReader::from(&output.as_bytes()[offset.min(output.len())..]);
        Ok(writer.write_fallible(&mut reader).map_err(|(err, _)| err)?)
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EACCES, "schedstat is not writable"))
    }
}

impl PerOpenFileOps for SchedstatHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

fn format_schedstat(runtime_ns: u64, run_delay_ns: u64, dispatches: u64) -> String {
    format!("{runtime_ns} {run_delay_ns} {dispatches}\n")
}

#[cfg(ktest)]
mod tests {
    use alloc::format;

    use ostd::prelude::ktest;

    use super::format_schedstat;
    use crate::fs::procfs::pid::task::TidDirOps;

    #[ktest]
    fn schedstat() {
        assert_eq!(format_schedstat(17, 23, 5), "17 23 5\n");
        assert_eq!(
            format_schedstat(u64::MAX, u64::MAX, u64::MAX),
            format!("{} {} {}\n", u64::MAX, u64::MAX, u64::MAX)
        );

        let entry_count = TidDirOps::STATIC_ENTRIES
            .iter()
            .filter(|(name, _, _)| *name == "schedstat")
            .count();
        assert_eq!(entry_count, 1);
    }
}

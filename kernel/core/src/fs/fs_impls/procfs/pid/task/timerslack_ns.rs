// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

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
        credentials::capabilities::CapSet,
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable},
    },
    security::lsm::hooks as lsm_hooks,
    thread::Thread,
};

/// Current timer slack of a thread in nanoseconds.
pub(super) struct TimerslackNsFileOps(TidDirOps);

impl TimerslackNsFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone()), parent, mkmod!(a+r,u+w))
    }
}

impl ProcFileOpsByHandle for TimerslackNsFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn open(
        &self,
        _access_mode: AccessMode,
        _status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(TimerslackNsHandle {
            task: self.0.clone(),
        }))
    }
}

struct TimerslackNsHandle {
    task: TidDirOps,
}

impl TimerslackNsHandle {
    fn target(&self) -> Result<Arc<Thread>> {
        let thread = self.task.thread().ok_or_else(|| errno!(ESRCH))?;
        let current = current_thread!();
        if !Arc::ptr_eq(&thread, &current) {
            let posix = thread.as_posix_thread().ok_or_else(|| errno!(ESRCH))?;
            let process = posix
                .weak_process()
                .upgrade()
                .ok_or_else(|| errno!(ESRCH))?;
            let user_ns = process.user_ns().lock().clone();
            lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                user_ns.as_ref(),
                current.as_posix_thread().unwrap(),
                CapSet::SYS_NICE,
            ))?;
        }
        Ok(thread)
    }
}

impl Pollable for TimerslackNsHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl PerOpenFileOps for TimerslackNsHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

impl FileOps for TimerslackNsHandle {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let thread = self.target()?;
        let posix = thread.as_posix_thread().unwrap();
        let slack = posix.timer_slack_ns();
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{slack}")?;
        Ok(printer.bytes_written())
    }

    fn write_at(
        &self,
        offset: usize,
        reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let len = reader.remain();
        if offset != 0 || len == 0 || len >= PAGE_SIZE {
            return Err(errno!(EINVAL));
        }
        let thread = self.target()?;
        let posix = thread.as_posix_thread().unwrap();

        let mut bytes = vec![0; len];
        reader
            .read_fallible(&mut VmWriter::from(bytes.as_mut_slice()))
            .map_err(|(error, _)| error)?;
        let text = core::str::from_utf8(&bytes).map_err(|_| errno!(EINVAL))?;
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.starts_with('+') {
            return Err(errno!(EINVAL));
        }
        let slack: u64 = trimmed.parse().map_err(|_| errno!(EINVAL))?;

        // Matches Linux timerslack_ns_write for non-RT tasks and existing prctl behavior.
        if slack == 0 {
            posix.reset_timer_slack_to_default();
        } else {
            posix.set_timer_slack_ns(slack);
        }
        Ok(len)
    }
}

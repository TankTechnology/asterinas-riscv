// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use super::TidDirOps;
use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, PerOpenFileOps, StatusFlags, mkmod},
        procfs::template::{ProcFile, ProcFileOpsByHandle},
        pseudofs::NsCommonOps,
        vfs::inode::{FileOps, Inode},
    },
    prelude::*,
    process::{
        credentials::capabilities::CapSet,
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable},
    },
    security::lsm::hooks as lsm_hooks,
    syscall::ClockId,
    thread::Thread,
    time::namespace::TimeNamespace,
};

/// Offsets for the time namespace that this thread's children will enter.
pub(super) struct TimeNsOffsetsFileOps(TidDirOps);

impl TimeNsOffsetsFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone()), parent, mkmod!(a+r,u+w))
    }
}

impl ProcFileOpsByHandle for TimeNsOffsetsFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn open(
        &self,
        _access_mode: AccessMode,
        _status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        let opener =
            lsm_hooks::CapabilitySubject::capture(current_thread!().as_posix_thread().unwrap());
        Ok(Box::new(TimeNsOffsetsHandle {
            task: self.0.clone(),
            opener,
        }))
    }
}

struct TimeNsOffsetsHandle {
    task: TidDirOps,
    opener: lsm_hooks::CapabilitySubject,
}

impl TimeNsOffsetsHandle {
    // The target may unshare after open. Resolve the current namespace on
    // each operation and check the opener against that namespace's owner.
    fn target(&self) -> Result<Arc<TimeNamespace>> {
        let thread = self.task.thread().ok_or_else(|| errno!(ESRCH))?;
        let proxy = thread.as_posix_thread().unwrap().ns_proxy().lock();
        Ok(proxy
            .as_ref()
            .ok_or_else(|| errno!(ESRCH))?
            .time_ns_for_children()
            .clone())
    }
}

impl Pollable for TimeNsOffsetsHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl PerOpenFileOps for TimeNsOffsetsHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

impl FileOps for TimeNsOffsetsHandle {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let offsets = self.target()?.offsets();
        let mut printer = VmPrinter::new_skip(writer, offset);
        for (name, clock) in [
            ("monotonic", ClockId::CLOCK_MONOTONIC),
            ("boottime", ClockId::CLOCK_BOOTTIME),
        ] {
            let (sec, nsec) = offsets.parts(clock);
            writeln!(printer, "{name} {sec:>10} {nsec:>9}")?;
        }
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
        let target = self.target()?;
        lsm_hooks::on_capable(
            lsm_hooks::CapableContext::new(
                target.owner_user_ns().unwrap(),
                current_thread!().as_posix_thread().unwrap(),
                CapSet::SYS_TIME,
            )
            .with_opener(&self.opener),
        )?;
        let mut bytes = vec![0; len];
        reader
            .read_fallible(&mut VmWriter::from(bytes.as_mut_slice()))
            .map_err(|(error, _)| error)?;
        let text = core::str::from_utf8(&bytes).map_err(|_| errno!(EINVAL))?;
        let mut entries = Vec::with_capacity(2);
        for line in text.lines() {
            if entries.len() >= 2 {
                return Err(errno!(EINVAL));
            }
            let mut fields = line.split_ascii_whitespace();
            let clock = match fields.next() {
                Some("monotonic" | "1") => ClockId::CLOCK_MONOTONIC,
                Some("boottime" | "7") => ClockId::CLOCK_BOOTTIME,
                _ => return Err(errno!(EINVAL)),
            };
            let sec = fields
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| errno!(EINVAL))?;
            let nsec = fields
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| errno!(EINVAL))?;
            if fields.next().is_some() {
                return Err(errno!(EINVAL));
            }
            entries.push((clock, sec, nsec));
        }
        target.configure(&entries)?;
        Ok(len)
    }
}

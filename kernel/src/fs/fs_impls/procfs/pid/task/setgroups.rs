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
        UserNamespace,
        credentials::capabilities::CapSet,
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable},
    },
    security::lsm::hooks as lsm_hooks,
    thread::Thread,
};

/// Reports and controls the target user namespace's supplementary group policy.
pub(super) struct SetgroupsFileOps(TidDirOps);

impl SetgroupsFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone()), parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOpsByHandle for SetgroupsFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn open(
        &self,
        access_mode: AccessMode,
        _status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        let Some(process) = self.0.process() else {
            return_errno_with_message!(Errno::ESRCH, "the process does not exist");
        };
        // The descriptor stays attached to this namespace even if the target
        // later exits or changes namespaces.
        let user_ns = process.user_ns().lock().clone();
        if access_mode.is_writable() {
            lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                &user_ns,
                current_thread!().as_posix_thread().unwrap(),
                CapSet::SYS_ADMIN,
            ))
            .map_err(|_| {
                Error::with_message(Errno::EACCES, "opening setgroups requires CAP_SYS_ADMIN")
            })?;
        }
        Ok(Box::new(SetgroupsHandle(user_ns)))
    }
}

struct SetgroupsHandle(Arc<UserNamespace>);

impl Pollable for SetgroupsHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for SetgroupsHandle {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        let state = if self.0.is_setgroups_denied() {
            "deny"
        } else {
            "allow"
        };
        writeln!(printer, "{state}")?;
        Ok(printer.bytes_written())
    }

    fn write_at(
        &self,
        offset: usize,
        reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let len = reader.remain();
        let mut buffer = [0u8; 7];
        if offset != 0 || len > buffer.len() {
            return_errno_with_message!(
                Errno::EINVAL,
                "setgroups expects at most seven bytes at offset zero"
            );
        }

        reader.read_fallible(&mut VmWriter::from(&mut buffer[..len]))?;
        // Linux treats the bounded input as a C string and accepts trailing whitespace.
        let value = buffer[..len]
            .split(|&byte| byte == 0)
            .next()
            .unwrap_or_default();
        let keyword_len = value
            .iter()
            .rposition(|&byte| !matches!(byte, b' ' | b'\t'..=b'\r'))
            .map_or(0, |idx| idx + 1);
        match &value[..keyword_len] {
            b"allow" if self.0.is_setgroups_denied() => {
                return_errno_with_message!(Errno::EPERM, "setgroups was permanently disabled");
            }
            b"allow" => (),
            b"deny" => self.0.deny_setgroups()?,
            _ => return_errno_with_message!(Errno::EINVAL, "unknown setgroups policy"),
        }
        Ok(len)
    }
}

impl PerOpenFileOps for SetgroupsHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

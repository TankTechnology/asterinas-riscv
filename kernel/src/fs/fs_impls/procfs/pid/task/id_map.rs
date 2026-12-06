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
        Gid, IdMap, IdMapExtent, Uid, UserNamespace,
        credentials::capabilities::CapSet,
        posix_thread::{AsPosixThread, PosixThread},
        signal::{PollHandle, Pollable},
    },
    security::lsm::hooks as lsm_hooks,
    thread::Thread,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum IdMapKind {
    Uid,
    Gid,
}

impl IdMapKind {
    fn snapshot(self, ns: &UserNamespace) -> IdMap {
        match self {
            Self::Uid => ns.lock_uid_map().clone(),
            Self::Gid => ns.lock_gid_map().clone(),
        }
    }
}

pub(super) struct IdMapFileOps(TidDirOps, IdMapKind);

impl IdMapFileOps {
    pub(super) fn new_uid_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone(), IdMapKind::Uid), parent, mkmod!(a+r, u+w))
    }

    pub(super) fn new_gid_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone(), IdMapKind::Gid), parent, mkmod!(a+r, u+w))
    }
}

fn setid_cap(kind: IdMapKind) -> CapSet {
    match kind {
        IdMapKind::Uid => CapSet::SETUID,
        IdMapKind::Gid => CapSet::SETGID,
    }
}

fn capable(thread: &PosixThread, ns: &UserNamespace, capability: CapSet) -> bool {
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(ns, thread, capability)).is_ok()
}

impl ProcFileOpsByHandle for IdMapFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn open(&self, _access: AccessMode, _flags: StatusFlags) -> Result<Box<dyn PerOpenFileOps>> {
        let process = self.0.process().ok_or_else(|| Error::new(Errno::ESRCH))?;
        let target = process.user_ns().lock().clone();
        let thread = current_thread!();
        let opener = thread.as_posix_thread().unwrap();
        let opener_ns = opener.process().user_ns().lock().clone();
        let parent = target.parent_ns();
        let creds = opener.credentials();
        // As with Linux file credentials, dropping privilege or passing the
        // descriptor cannot give its opener new rights over the pinned target.
        let handle = IdMapHandle {
            kind: self.1,
            euid: creds.euid(),
            egid: creds.egid(),
            target_admin: capable(opener, &target, CapSet::SYS_ADMIN),
            parent_setid: parent.is_some_and(|ns| capable(opener, ns, setid_cap(self.1))),
            parent_setfcap: parent.is_some_and(|ns| capable(opener, ns, CapSet::SETFCAP)),
            opener_ns,
            target,
        };
        Ok(Box::new(handle))
    }
}

struct IdMapHandle {
    kind: IdMapKind,
    opener_ns: Arc<UserNamespace>,
    target: Arc<UserNamespace>,
    euid: Uid,
    egid: Gid,
    target_admin: bool,
    parent_setid: bool,
    parent_setfcap: bool,
}

impl IdMapHandle {
    fn install(
        &self,
        parent: &UserNamespace,
        mut extents: Vec<IdMapExtent>,
        writer_setid: bool,
    ) -> Result<()> {
        if self.kind == IdMapKind::Uid && extents.iter().any(|e| e.lower_first == 0) {
            // Linux verify_root_map checks the authority before credentials change:
            // namespace creation for a self-opened map, file open for a parent-opened map.
            let may_map_root = if Arc::ptr_eq(&self.opener_ns, &self.target) {
                self.target.creator_could_setfcap()
            } else {
                self.parent_setfcap
            };
            if !may_map_root {
                return_errno!(Errno::EPERM);
            }
        }

        let parent_map = self.kind.snapshot(parent);
        for extent in &mut extents {
            extent.lower_first = parent_map
                .map_range_up(extent.lower_first, extent.count)
                .ok_or_else(|| {
                    Error::with_message(Errno::EPERM, "range not mapped in parent namespace")
                })?;
        }
        let privileged = self.parent_setid && writer_setid;
        if !privileged {
            let expected = match self.kind {
                IdMapKind::Uid => u32::from(self.euid),
                IdMapKind::Gid => u32::from(self.egid),
            };
            if self.target.owner_uid()? != self.euid
                || !matches!(extents.as_slice(), [one] if one.count == 1 && one.lower_first == expected)
            {
                return_errno!(Errno::EPERM);
            }
        }
        match self.kind {
            IdMapKind::Uid => self.target.lock_uid_map().write(extents),
            IdMapKind::Gid => self.target.install_gid_map(extents, !privileged),
        }
    }
}

impl Pollable for IdMapHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for IdMapHandle {
    fn read_at(&self, offset: usize, writer: &mut VmWriter, _flags: StatusFlags) -> Result<usize> {
        let lower_ns = if Arc::ptr_eq(&self.opener_ns, &self.target) {
            self.target.parent_ns().unwrap_or(&self.opener_ns)
        } else {
            &self.opener_ns
        };

        let target_map = self.kind.snapshot(&self.target);
        let lower_map = self.kind.snapshot(lower_ns);
        let mut printer = VmPrinter::new_skip(writer, offset);
        for extent in target_map.extents() {
            let lower_id = lower_map.map_down(extent.lower_first).unwrap_or(u32::MAX);
            writeln!(
                printer,
                "{:>10} {:>10} {:>10}",
                extent.first, lower_id, extent.count
            )?;
        }
        Ok(printer.bytes_written())
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader, _flags: StatusFlags) -> Result<usize> {
        let parent = self
            .target
            .parent_ns()
            .ok_or_else(|| Error::new(Errno::EPERM))?;
        if !Arc::ptr_eq(&self.opener_ns, parent) && !Arc::ptr_eq(&self.opener_ns, &self.target) {
            return_errno!(Errno::EPERM);
        }
        let len = reader.remain();
        if offset != 0 || len >= PAGE_SIZE {
            return_errno!(Errno::EINVAL);
        }
        let mut bytes = vec![0; len];
        reader
            .read_fallible(&mut VmWriter::from(bytes.as_mut_slice()))
            .map_err(|(error, _)| error)?;
        if !self.target_admin || self.kind.snapshot(&self.target).is_written() {
            return_errno!(Errno::EPERM);
        }

        let extents = parse_map(&bytes)?;
        let thread = current_thread!();
        let writer_setid = capable(
            thread.as_posix_thread().unwrap(),
            parent,
            setid_cap(self.kind),
        );
        self.install(parent, extents, writer_setid)?;
        Ok(len)
    }
}

impl PerOpenFileOps for IdMapHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

fn parse_map(bytes: &[u8]) -> Result<Vec<IdMapExtent>> {
    let invalid = || Error::with_message(Errno::EINVAL, "invalid ID map extent");
    let bytes = bytes.split(|&byte| byte == 0).next().unwrap_or_default();
    let text = core::str::from_utf8(bytes).map_err(|_| invalid())?;
    let mut extents = Vec::new();
    for line in text.split_terminator('\n') {
        let mut fields = line.split_ascii_whitespace();
        let mut number = || {
            let field = fields.next().ok_or_else(invalid)?;
            if !field.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            field.parse::<u32>().map_err(|_| invalid())
        };
        let (first, lower_first, count) = (number()?, number()?, number()?);
        if fields.next().is_some()
            || extents.len() == 340
            || count == 0
            || first.checked_add(count).is_none()
            || lower_first.checked_add(count).is_none()
        {
            return Err(invalid());
        }
        extents.push(IdMapExtent {
            first,
            lower_first,
            count,
        });
    }
    if extents.is_empty() {
        return Err(invalid());
    }
    Ok(extents)
}

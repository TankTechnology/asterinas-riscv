// SPDX-License-Identifier: MPL-2.0

use aster_rights::{Dup, Read, ReadDupOp, ReadOp, TRights};
use aster_rights_proc::require;
use ostd::task::Task;

use crate::{
    prelude::*,
    process::{Credentials, Gid, Pid, SavedPid, Uid, posix_thread::AsPosixThread},
};

/// A peer snapshot at connection time, independent of subsequent credential changes.
pub(super) struct SocketCred<R = ReadOp> {
    pid: SavedPid,
    cred: Credentials<R>,
}

impl SocketCred<ReadOp> {
    pub(super) fn new_current() -> Self {
        let pid = current!().saved_pid();
        let cred = current_thread!().as_posix_thread().unwrap().credentials();

        Self {
            pid,
            cred: Credentials::new_from(&cred),
        }
    }
}

impl SocketCred<ReadDupOp> {
    pub(super) fn new_current() -> Self {
        let pid = current!().saved_pid();
        let cred = current_thread!()
            .as_posix_thread()
            .unwrap()
            .credentials_dup();

        Self {
            pid,
            cred: Credentials::new_from(&cred),
        }
    }
}

impl<R: TRights> SocketCred<R> {
    /// Converts to a [`CUserCred`] with the PID and the _effective_ UID/GID.
    #[require(R > Read)]
    pub(super) fn to_effective_c_cred(&self) -> CUserCred {
        SocketIdentity {
            pid: self.pid.clone(),
            uid: self.cred.euid(),
            gid: self.cred.egid(),
        }
        .for_receiver()
    }

    #[require(R > Read)]
    pub(super) fn groups(&self) -> Arc<[Gid]> {
        self.cred.groups().iter().cloned().collect()
    }

    #[require(R > R1)]
    pub(super) fn restrict<R1: TRights>(self) -> SocketCred<R1> {
        let Self { pid, cred } = self;
        SocketCred {
            pid,
            cred: cred.restrict(),
        }
    }

    #[require(R > Dup)]
    pub(super) fn dup(&self) -> Self {
        Self {
            pid: self.pid.clone(),
            cred: self.cred.dup(),
        }
    }
}

/// An identity captured at send or connection time. A queued message can
/// outlive the sender, so retain its PID numbers without retaining its process.
#[derive(Clone)]
pub(super) struct SocketIdentity {
    pid: SavedPid,
    uid: Uid,
    gid: Gid,
}

impl SocketIdentity {
    fn new(uid: Uid, gid: Gid) -> Self {
        let process = current!();
        Self {
            pid: process.saved_pid(),
            uid,
            gid,
        }
    }

    pub(super) fn current_real() -> Self {
        let cred = current_thread!().as_posix_thread().unwrap().credentials();
        Self::new(cred.ruid(), cred.rgid())
    }

    pub(super) fn same_sender(&self, other: &Self) -> bool {
        self.pid.global() == other.pid.global() && self.uid == other.uid && self.gid == other.gid
    }

    pub(super) fn for_receiver(&self) -> CUserCred {
        let task = Task::current().unwrap();
        let user_ns = task.as_thread_local().unwrap().borrow_user_ns();
        let process = current!();
        let pid = self.pid.in_namespace(process.pid_ns());
        let (uid, gid) = if user_ns.parent_ns().is_none() {
            (self.uid, self.gid)
        } else {
            (user_ns.map_kuid(self.uid), user_ns.map_kgid(self.gid))
        };
        CUserCred { pid, uid, gid }
    }

    /// Input IDs have to be mapped in the sender's namespace. An overflow
    /// display value from an unmapped UID or GID does not establish ownership.
    pub(super) fn matches_input(&self, input: CUserCred) -> Result<bool> {
        let task = Task::current().unwrap();
        let ns = task.as_thread_local().unwrap().borrow_user_ns();
        let uid = ns.make_kuid(input.uid.into())?;
        let gid = ns.make_kgid(input.gid.into())?;
        Ok(input.pid == current!().local_pid() && self.uid == uid && self.gid == gid)
    }
}

/// `struct ucred` in Linux.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.15/source/include/linux/socket.h#L183>.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Pod)]
pub(crate) struct CUserCred {
    pid: Pid,
    uid: Uid,
    gid: Gid,
}

impl CUserCred {
    pub(in crate::net) const fn new_invalid() -> Self {
        Self {
            pid: 0,
            uid: Uid::INVALID,
            gid: Gid::INVALID,
        }
    }

    pub(in crate::net) fn new_overflow() -> Self {
        Self {
            pid: 0,
            uid: Uid::new_overflow(),
            gid: Gid::new_overflow(),
        }
    }
}

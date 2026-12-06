// SPDX-License-Identifier: MPL-2.0

use core::marker::PhantomData;

use aster_rights::{Dup, Read, ReadDupOp, ReadOp, TRights};
use aster_rights_proc::require;

use crate::{
    prelude::*,
    process::{Credentials, Gid, Pid, Uid, posix_thread::AsPosixThread},
};

/// Captures the effective peer identity and groups at connection or listen time.
pub(super) struct SocketCred<R = ReadOp> {
    effective: CUserCred,
    groups: Arc<[Gid]>,
    rights: PhantomData<R>,
}

impl SocketCred<ReadOp> {
    pub(super) fn new_current() -> Self {
        Self::capture()
    }

    #[cfg(ktest)]
    pub(super) fn new_test_root() -> Self {
        Self::capture_root()
    }
}

impl SocketCred<ReadDupOp> {
    pub(super) fn new_current() -> Self {
        Self::capture()
    }

    #[cfg(ktest)]
    pub(super) fn new_test_root() -> Self {
        Self::capture_root()
    }
}

impl<R: TRights> SocketCred<R> {
    fn capture() -> Self {
        let creds = current_thread!().as_posix_thread().unwrap().credentials();
        Self::capture_with(current!().pid(), &creds)
    }

    #[cfg(ktest)]
    fn capture_root() -> Self {
        Self::capture_with(1, &Credentials::<ReadOp>::new_root())
    }

    fn capture_with(pid: Pid, creds: &Credentials<ReadOp>) -> Self {
        Self {
            effective: CUserCred {
                pid,
                uid: creds.euid(),
                gid: creds.egid(),
            },
            groups: creds.groups().iter().copied().collect(),
            rights: PhantomData,
        }
    }

    #[require(R > Read)]
    pub(super) fn to_effective_c_cred(&self) -> CUserCred {
        self.effective
    }

    #[require(R > Read)]
    pub(super) fn groups(&self) -> Arc<[Gid]> {
        self.groups.clone()
    }

    #[require(R > R1)]
    pub(super) fn restrict<R1: TRights>(self) -> SocketCred<R1> {
        SocketCred {
            effective: self.effective,
            groups: self.groups,
            rights: PhantomData,
        }
    }

    #[require(R > Dup)]
    pub(super) fn dup(&self) -> Self {
        Self {
            effective: self.effective,
            groups: self.groups.clone(),
            rights: PhantomData,
        }
    }
}

/// `struct ucred` in Linux.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.15/source/include/linux/socket.h#L183>.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Pod)]
pub struct CUserCred {
    pid: Pid,
    uid: Uid,
    gid: Gid,
}

impl CUserCred {
    /// Captures the current sender identity without retaining live credentials.
    pub(super) fn new_current_real() -> Self {
        let creds = current_thread!().as_posix_thread().unwrap().credentials();
        Self {
            pid: current!().pid(),
            uid: creds.ruid(),
            gid: creds.rgid(),
        }
    }

    pub(in crate::net) const fn new_invalid() -> Self {
        Self {
            pid: 0,
            uid: Uid::INVALID,
            gid: Gid::INVALID,
        }
    }

    pub(in crate::net) const fn new_overflow() -> Self {
        Self {
            pid: 0,
            uid: Uid::OVERFLOW,
            gid: Gid::OVERFLOW,
        }
    }
}

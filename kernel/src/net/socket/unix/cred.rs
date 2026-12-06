// SPDX-License-Identifier: MPL-2.0

use core::marker::PhantomData;

use aster_rights::{Dup, Read, ReadDupOp, ReadOp, TRights};
use aster_rights_proc::require;

use crate::{
    prelude::*,
    process::{Credentials, Gid, Pid, PidNamespace, Uid, posix_thread::AsPosixThread},
};

/// Captures the effective peer identity and groups at connection or listen time.
pub(super) struct SocketCred<R = ReadOp> {
    effective: SocketIdentity,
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
        Self::capture_with(current!().snapshot_ns_vpids(), &creds)
    }

    #[cfg(ktest)]
    fn capture_root() -> Self {
        Self::capture_with(
            Arc::from([(PidNamespace::get_init_singleton().clone(), 1)]),
            &Credentials::<ReadOp>::new_root(),
        )
    }

    fn capture_with(pids: Arc<[(Arc<PidNamespace>, Pid)]>, creds: &Credentials<ReadOp>) -> Self {
        Self {
            effective: SocketIdentity {
                pids,
                uid: creds.euid(),
                gid: creds.egid(),
            },
            groups: creds.groups().iter().copied().collect(),
            rights: PhantomData,
        }
    }

    #[require(R > Read)]
    pub(super) fn to_effective_c_cred(&self) -> CUserCred {
        self.effective.to_current()
    }

    #[require(R > Read)]
    pub(super) fn groups(&self) -> Arc<[Gid]> {
        let user_ns = current!().user_ns().lock().clone();
        let map = user_ns.lock_gid_map();
        self.groups
            .iter()
            .map(|&gid| {
                map.map_down(gid.into())
                    .map(Gid::new)
                    .unwrap_or(Gid::OVERFLOW)
            })
            .collect()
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
            effective: self.effective.clone(),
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

/// An immutable sender identity in kernel ID space.
#[derive(Clone)]
pub(super) struct SocketIdentity {
    pids: Arc<[(Arc<PidNamespace>, Pid)]>,
    uid: Uid,
    gid: Gid,
}

impl PartialEq for SocketIdentity {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pids, &other.pids) && self.uid == other.uid && self.gid == other.gid
    }
}

impl Debug for SocketIdentity {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SocketIdentity")
            .field("uid", &self.uid)
            .field("gid", &self.gid)
            .finish_non_exhaustive()
    }
}

impl SocketIdentity {
    pub(super) fn current_real() -> Self {
        let creds = current_thread!().as_posix_thread().unwrap().credentials();
        Self {
            pids: current!().snapshot_ns_vpids(),
            uid: creds.ruid(),
            gid: creds.rgid(),
        }
    }

    pub(super) fn to_current(&self) -> CUserCred {
        let process = current!();
        let pid = self
            .pids
            .iter()
            .find(|(ns, _)| Arc::ptr_eq(ns, process.pid_ns()))
            .map_or(0, |(_, pid)| *pid);
        let user_ns = process.user_ns().lock().clone();
        CUserCred {
            pid,
            uid: user_ns.map_kuid(self.uid),
            gid: user_ns.map_kgid(self.gid),
        }
    }

    pub(super) fn matches_current_input(&self, supplied: CUserCred) -> bool {
        let process = current!();
        let user_ns = process.user_ns().lock().clone();
        process.pid_in_ns(process.pid_ns()) == Some(supplied.pid)
            && user_ns.make_kuid(supplied.uid.into()).ok() == Some(self.uid)
            && user_ns.make_kgid(supplied.gid.into()).ok() == Some(self.gid)
    }
}

impl CUserCred {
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

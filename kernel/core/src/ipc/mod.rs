// SPDX-License-Identifier: MPL-2.0

use aster_rights::ReadOp;

use crate::{
    prelude::*,
    process::{Credentials, Gid, Uid},
};

mod ipc_ids;
mod ipc_ns;
pub(crate) mod message_queue;
pub(crate) mod posix_queue;
pub(crate) mod semaphore;
pub(crate) mod shared_memory;

pub(crate) use ipc_ids::IpcId;
pub(crate) use ipc_ns::IpcNamespace;

/// An IPC key.
///
/// This key is specified by and can be looked up in userspace. Do not confuse it with the
/// identifier [`IpcId`], which is specified by the kernel and returned to userspace upon lookup.
pub(crate) type IpcKey = i32;

/// A private IPC key.
///
/// This key cannot be looked up.
const IPC_PRIVATE: IpcKey = 0;

bitflags! {
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct IpcFlags: u32 {
        /// Create key if key does not exist
        const IPC_CREAT  = 1 << 9;
        /// Fail if key exists
        const IPC_EXCL   = 1 << 10;
        /// Return error on wait
        const IPC_NOWAIT = 1 << 11;
        /// Undo the operation on exit
        const SEM_UNDO   = 1 << 12;
    }
}

// TODO: Add support for the commented-out commands below
#[expect(non_camel_case_types)]
#[repr(i32)]
#[derive(Clone, Copy, Debug, TryFromInt)]
pub(crate) enum IpcControlCmd {
    IPC_RMID = 0,
    IPC_SET = 1,
    IPC_STAT = 2,
    IPC_INFO = 3,

    SEM_GETPID = 11,
    SEM_GETVAL = 12,
    SEM_GETALL = 13,
    SEM_GETNCNT = 14,
    SEM_GETZCNT = 15,
    SEM_SETVAL = 16,
    SEM_SETALL = 17,
    SEM_STAT = 18,
    SEM_INFO = 19,
    SEM_STAT_ANY = 20,
}

#[padding_struct]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct IpcPerm {
    pub(crate) key: u32,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) cuid: u32,
    pub(crate) cgid: u32,
    pub(crate) mode: u16,
    pub(crate) _pad1: u16,
    pub(crate) seq: u16,
    pub(crate) _pad2: u16,
    pub(crate) _unused1: u64,
    pub(crate) _unused2: u64,
}

#[derive(Debug)]
pub(crate) struct IpcPermission {
    key: IpcKey,
    /// Owner's UID
    uid: Uid,
    /// Owner's GID
    gid: Gid,
    /// Creator's UID
    cuid: Uid,
    /// Creator's GID
    cguid: Gid,
    /// Permission mode
    mode: u16,
}

impl IpcPermission {
    pub(crate) fn key(&self) -> IpcKey {
        self.key
    }

    /// Returns owner's UID
    pub(crate) fn uid(&self) -> Uid {
        self.uid
    }

    /// Returns owner's GID
    pub(crate) fn gid(&self) -> Gid {
        self.gid
    }

    /// Returns creator's UID
    pub(crate) fn cuid(&self) -> Uid {
        self.cuid
    }

    /// Returns creator's GID
    pub(crate) fn cguid(&self) -> Gid {
        self.cguid
    }

    /// Returns permission mode
    pub(crate) fn mode(&self) -> u16 {
        self.mode
    }

    pub(crate) fn allows(&self, required_mode: u16, credentials: &Credentials<ReadOp>) -> bool {
        let granted_mode = if credentials.euid() == self.cuid || credentials.euid() == self.uid {
            self.mode >> 6
        } else {
            let groups = credentials.groups();
            if credentials.egid() == self.cguid
                || credentials.egid() == self.gid
                || groups.contains(&self.cguid)
                || groups.contains(&self.gid)
            {
                self.mode >> 3
            } else {
                self.mode
            }
        };

        required_mode & !granted_mode & 0o7 == 0
    }

    pub(self) fn new_sem_perm(key: IpcKey, uid: Uid, gid: Gid, mode: u16) -> Self {
        Self {
            key,
            uid,
            gid,
            cuid: uid,
            cguid: gid,
            mode,
        }
    }

    pub(self) fn new_shm_perm(key: IpcKey, uid: Uid, gid: Gid, mode: u16) -> Self {
        Self {
            key,
            uid,
            gid,
            cuid: uid,
            cguid: gid,
            mode,
        }
    }
}

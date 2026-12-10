// SPDX-License-Identifier: MPL-2.0

//! System V shared memory.

use bitflags::bitflags;

pub(crate) mod shm;
pub(crate) mod shm_set;

bitflags! {
    pub(crate) struct PermissionMode: u16 {
        const EXECUTE = 0o001;
        const ALTER = 0o002;
        const WRITE = 0o002;
        const READ  = 0o004;
    }
}

impl PermissionMode {
    pub(in crate::ipc) fn from_requested_mode(mode: u16) -> Self {
        Self::from_bits_truncate((mode | (mode >> 3) | (mode >> 6)) & 0o7)
    }
}

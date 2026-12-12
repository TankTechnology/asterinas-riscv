// SPDX-License-Identifier: MPL-2.0

//! System V semaphore.

use bitflags::bitflags;

pub(crate) mod sem;
pub(crate) mod sem_set;
pub(crate) mod undo;

bitflags! {
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct PermissionMode: u16 {
        // `semget` checks this request bit even though semaphore operations do not use it.
        const EXECUTE = 0o001;
        const ALTER = 0o002;
        const WRITE = 0o002;
        const READ  = 0o004;
    }
}

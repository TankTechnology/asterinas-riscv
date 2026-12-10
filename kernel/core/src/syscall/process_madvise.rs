// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::prelude::*;

pub(super) fn sys_process_madvise(
    _pidfd: u64,
    _vec: u64,
    _vlen: u64,
    _behavior: u64,
    _flags: u32,
    _ctx: &Context,
) -> Result<SyscallReturn> {
    Err(errno!(ENOSYS, "process_madvise is not implemented"))
}

pub(super) fn sys_process_mrelease(
    _pidfd: u64,
    _flags: u32,
    _ctx: &Context,
) -> Result<SyscallReturn> {
    Err(errno!(ENOSYS, "process_mrelease is not implemented"))
}

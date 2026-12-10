// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::prelude::*;

pub(super) fn sys_seccomp(
    _operation: u32,
    _flags: u32,
    _args: Vaddr,
    _ctx: &Context,
) -> Result<SyscallReturn> {
    Err(errno!(ENOSYS, "seccomp is not enabled"))
}

// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::prelude::*;

pub(super) fn sys_landlock_create_ruleset(
    _attr: u64,
    _size: u64,
    _flags: u32,
    _ctx: &Context,
) -> Result<SyscallReturn> {
    Err(errno!(ENOSYS, "landlock is not implemented"))
}

pub(super) fn sys_landlock_add_rule(
    _ruleset_fd: u64,
    _rule_type: u64,
    _rule_attr: u64,
    _flags: u32,
    _ctx: &Context,
) -> Result<SyscallReturn> {
    Err(errno!(ENOSYS, "landlock is not implemented"))
}

pub(super) fn sys_landlock_restrict_self(
    _ruleset_fd: u64,
    _flags: u32,
    _ctx: &Context,
) -> Result<SyscallReturn> {
    Err(errno!(ENOSYS, "landlock is not implemented"))
}

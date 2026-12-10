// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::prelude::*;

pub(super) fn sys_bpf(
    _cmd: i32,
    _attr_addr: Vaddr,
    _size: u32,
    _ctx: &Context,
) -> Result<SyscallReturn> {
    Err(errno!(ENOSYS, "bpf is not enabled"))
}

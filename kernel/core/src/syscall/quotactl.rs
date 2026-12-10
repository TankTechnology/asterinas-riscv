// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::prelude::*;

pub(super) fn sys_quotactl(
    _cmd: u64,
    _special_addr: Vaddr,
    _id: u64,
    _data_addr: Vaddr,
    _ctx: &Context,
) -> Result<SyscallReturn> {
    Err(errno!(ENOSYS, "filesystem quotas are not implemented"))
}

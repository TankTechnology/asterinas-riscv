// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::prelude::*;

pub(super) fn sys_rseq(
    _rseq_ptr: Vaddr,
    _rseq_len: usize,
    _flags: u32,
    _sig: u32,
    _ctx: &Context,
) -> Result<SyscallReturn> {
    Err(errno!(ENOSYS, "restartable sequences are not implemented"))
}

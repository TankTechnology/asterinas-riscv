// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::prelude::*;

const SYS_RISCV_FLUSH_ICACHE_LOCAL: u64 = 1;

pub(super) fn sys_riscv_flush_icache(
    _start: Vaddr,
    _end: Vaddr,
    flags: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags & !SYS_RISCV_FLUSH_ICACHE_LOCAL != 0 {
        return Err(errno!(EINVAL, "invalid riscv_flush_icache flags"));
    }

    ctx.user_space()
        .vmar()
        .vm_space()
        .flush_icache(flags & SYS_RISCV_FLUSH_ICACHE_LOCAL != 0)?;

    Ok(SyscallReturn::Return(0))
}

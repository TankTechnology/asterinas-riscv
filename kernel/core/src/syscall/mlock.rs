// SPDX-License-Identifier: MPL-2.0

use align_ext::AlignExt;

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::{ResourceType, credentials::capabilities::CapSet},
    vm::vmar::VMAR_CAP_ADDR,
};

const MCL_CURRENT: u32 = 1;
const MCL_FUTURE: u32 = 2;
const MCL_ONFAULT: u32 = 4;
const MCL_ALL_FLAGS: u32 = MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT;

pub(super) fn sys_mlock(addr: Vaddr, len: usize, ctx: &Context) -> Result<SyscallReturn> {
    let Some(addr_range) = checked_lock_range(addr, len)? else {
        return Ok(SyscallReturn::Return(0));
    };

    if let Some(limit) = locked_memory_limit(ctx)?
        && addr_range.len() > limit
    {
        return Err(errno!(ENOMEM, "mlock exceeds RLIMIT_MEMLOCK"));
    }

    let user_space = ctx.user_space();
    if !user_space.vmar().query(addr_range).is_fully_mapped() {
        return Err(errno!(ENOMEM, "mlock range contains unmapped pages"));
    }

    Ok(SyscallReturn::Return(0))
}

pub(super) fn sys_munlock(addr: Vaddr, len: usize, ctx: &Context) -> Result<SyscallReturn> {
    let Some(addr_range) = checked_lock_range(addr, len)? else {
        return Ok(SyscallReturn::Return(0));
    };

    let user_space = ctx.user_space();
    if !user_space.vmar().query(addr_range).is_fully_mapped() {
        return Err(errno!(ENOMEM, "munlock range contains unmapped pages"));
    }

    Ok(SyscallReturn::Return(0))
}

pub(super) fn sys_mlockall(flags: u32, ctx: &Context) -> Result<SyscallReturn> {
    if flags & !MCL_ALL_FLAGS != 0
        || flags & (MCL_CURRENT | MCL_FUTURE) == 0
        || flags == MCL_ONFAULT
    {
        return Err(errno!(EINVAL, "invalid mlockall flags"));
    }
    let _ = locked_memory_limit(ctx)?;
    Ok(SyscallReturn::Return(0))
}

pub(super) fn sys_munlockall(_ctx: &Context) -> Result<SyscallReturn> {
    Ok(SyscallReturn::Return(0))
}

fn checked_lock_range(addr: Vaddr, len: usize) -> Result<Option<core::ops::Range<Vaddr>>> {
    if len == 0 {
        return Ok(None);
    }

    let aligned_addr = addr.align_down(PAGE_SIZE);
    let offset = addr - aligned_addr;
    let Some(len_with_offset) = len.checked_add(offset) else {
        return Err(errno!(ENOMEM, "the mapping length overflows"));
    };
    let Some(aligned_len) = len_with_offset
        .checked_add(PAGE_SIZE - 1)
        .map(|l| l.align_down(PAGE_SIZE))
    else {
        return Err(errno!(ENOMEM, "the mapping length overflows"));
    };
    let Some(end) = aligned_addr.checked_add(aligned_len) else {
        return Err(errno!(ENOMEM, "the mapping range overflows"));
    };
    if end > VMAR_CAP_ADDR {
        return Err(errno!(ENOMEM, "the mapping range is not in userspace"));
    }

    Ok(Some(aligned_addr..end))
}

fn locked_memory_limit(ctx: &Context) -> Result<Option<usize>> {
    if ctx
        .posix_thread
        .credentials()
        .effective_capset()
        .contains(CapSet::IPC_LOCK)
    {
        return Ok(None);
    }

    let limit = ctx
        .process
        .resource_limits()
        .get_rlimit(ResourceType::RLIMIT_MEMLOCK)
        .get_cur();
    if limit == 0 {
        return Err(errno!(EPERM, "locking memory requires CAP_IPC_LOCK"));
    }

    Ok(Some(limit.min(usize::MAX as u64) as usize))
}

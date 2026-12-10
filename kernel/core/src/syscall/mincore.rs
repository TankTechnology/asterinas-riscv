// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{prelude::*, vm::vmar::VMAR_CAP_ADDR};

pub(super) fn sys_mincore(
    addr: Vaddr,
    len: usize,
    vec_addr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if !addr.is_multiple_of(PAGE_SIZE) {
        return Err(errno!(EINVAL, "the mapping address is not aligned"));
    }
    if VMAR_CAP_ADDR.checked_sub(addr).is_none_or(|gap| gap < len) {
        return Err(errno!(ENOMEM, "the mapping range is not in userspace"));
    }

    let page_count = len.div_ceil(PAGE_SIZE);
    let user_space = ctx.user_space();
    let mut vec_writer = user_space.writer(vec_addr, page_count)?;
    if page_count == 0 {
        return Ok(SyscallReturn::Return(0));
    }

    let end = addr + page_count * PAGE_SIZE;
    if !user_space.vmar().query(addr..end).is_fully_mapped() {
        return Err(errno!(ENOMEM, "mincore range contains unmapped pages"));
    }

    let ones = vec![1u8; page_count];
    vec_writer.write_fallible(&mut VmReader::from(ones.as_slice()))?;
    Ok(SyscallReturn::Return(0))
}

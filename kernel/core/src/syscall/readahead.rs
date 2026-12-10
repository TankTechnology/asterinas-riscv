// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs::file::{
        InodeHandle, InodeType, StatusFlags,
        file_table::{RawFileDesc, get_file_fast},
    },
    prelude::*,
};

pub(super) fn sys_readahead(
    raw_fd: RawFileDesc,
    offset: i64,
    _count: usize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, raw_fd.try_into()?);
    if offset < 0 {
        return Err(errno!(EINVAL, "offset cannot be negative"));
    }
    if !file.common().access_mode().is_readable()
        || file.status_flags().contains(StatusFlags::O_PATH)
    {
        return Err(errno!(EBADF, "file is not opened for reading"));
    }

    if file
        .downcast_ref::<InodeHandle>()
        .filter(|handle| handle.path().inode().type_() == InodeType::File)
        .is_none()
    {
        return Err(errno!(EINVAL, "file does not support readahead"));
    }

    Ok(SyscallReturn::Return(0))
}

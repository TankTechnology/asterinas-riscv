// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs::file::{
        InodeType, StatusFlags,
        file_table::{RawFileDesc, get_file_fast},
    },
    prelude::*,
};

#[repr(i32)]
#[derive(Debug, TryFromInt)]
enum FadviseBehavior {
    Normal = 0,
    Random = 1,
    Sequential = 2,
    Willneed = 3,
    Dontneed = 4,
    Noreuse = 5,
}

pub fn sys_fadvise64(
    raw_fd: RawFileDesc,
    offset: i64,
    len: i64,
    advice: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, raw_fd.try_into()?);
    if file.status_flags().contains(StatusFlags::O_PATH) {
        return_errno_with_message!(Errno::EBADF, "path descriptors cannot receive file advice");
    }
    if file.path().inode().type_() == InodeType::NamedPipe {
        return_errno_with_message!(Errno::ESPIPE, "file advice requires a range on a file");
    }
    if offset < 0 || len < 0 {
        return_errno_with_message!(Errno::EINVAL, "the file advice range is negative");
    }

    let behavior = FadviseBehavior::try_from(advice)
        .map_err(|_| Error::with_message(Errno::EINVAL, "invalid file advice"))?;

    debug!(
        "raw_fd={}, offset={}, len={}, behavior={:?}",
        raw_fd, offset, len, behavior
    );

    match behavior {
        FadviseBehavior::Normal => {
            debug!("POSIX_FADV_NORMAL is ignored");
        }
        FadviseBehavior::Random => {
            debug!("POSIX_FADV_RANDOM is ignored");
        }
        FadviseBehavior::Sequential => {
            debug!("POSIX_FADV_SEQUENTIAL is ignored");
        }
        FadviseBehavior::Willneed => {
            debug!("POSIX_FADV_WILLNEED is ignored");
        }
        FadviseBehavior::Dontneed => {
            debug!("POSIX_FADV_DONTNEED is ignored");
        }
        FadviseBehavior::Noreuse => {
            debug!("POSIX_FADV_NOREUSE is ignored");
        }
    }

    Ok(SyscallReturn::Return(0))
}

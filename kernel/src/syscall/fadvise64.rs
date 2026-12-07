// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs::file::{
        FadviseReadaheadMode, InodeHandle, InodeType, StatusFlags,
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

    if let Some(inode_handle) = file
        .downcast_ref::<InodeHandle>()
        .filter(|handle| handle.path().inode().type_() == InodeType::File)
    {
        match behavior {
            FadviseBehavior::Normal => {
                inode_handle.set_fadvise_mode(FadviseReadaheadMode::Normal);
            }
            FadviseBehavior::Random => {
                inode_handle.set_fadvise_mode(FadviseReadaheadMode::Random);
            }
            FadviseBehavior::Sequential => {
                inode_handle.set_fadvise_mode(FadviseReadaheadMode::Sequential);
            }
            FadviseBehavior::Willneed => {
                let count = if len == 0 { usize::MAX } else { len as usize };
                let _ = inode_handle.advise_willneed(offset as usize, count);
            }
            FadviseBehavior::Dontneed | FadviseBehavior::Noreuse => {}
        }
    }

    Ok(SyscallReturn::Return(0))
}

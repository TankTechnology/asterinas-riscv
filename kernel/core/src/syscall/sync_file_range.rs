// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs::file::{
        InodeType, StatusFlags, SyncMode,
        file_table::{RawFileDesc, get_file_fast},
    },
    prelude::*,
};

/// `sync_file_range(fd, offset, nbytes, flags)`.
///
/// This is the asm-generic/RISC-V variant of the call (RISC-V does not define
/// `__ARCH_WANT_SYNC_FILE_RANGE2`), so `flags` comes last. The x86-64 entry
/// (277) uses the same argument order.
///
/// Asterinas does not track per-range dirty state, so this conservatively
/// flushes the whole file's data (`fdatasync`). That is always at least as
/// strong as the requested range flush, and never weaker — the caller may get
/// more than it asked for, but never less.
pub(super) fn sys_sync_file_range(
    raw_fd: RawFileDesc,
    offset: u64,
    nbytes: u64,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!(
        "raw_fd = {}, offset = {}, nbytes = {}, flags = {:#x}",
        raw_fd, offset, nbytes, flags
    );

    // SYNC_FILE_RANGE_{WAIT_BEFORE,WRITE,WAIT_AFTER}. They are hints; with a
    // whole-file flush all of them are satisfied, but unknown bits still have
    // to be rejected as Linux does.
    const VALID_FLAGS: u32 = 0x1 | 0x2 | 0x4;
    if flags & !VALID_FLAGS != 0 {
        return Err(errno!(EINVAL, "invalid flags"));
    }

    // `off_t`/`loff_t` are signed in the syscall ABI. The generated bindings
    // hand us unsigned values, so reject anything that would be negative.
    let offset = i64::try_from(offset)
        .ok()
        .filter(|offset| *offset >= 0)
        .ok_or_else(|| errno!(EINVAL, "offset is negative"))?;
    let nbytes = i64::try_from(nbytes)
        .ok()
        .filter(|nbytes| *nbytes >= 0)
        .ok_or_else(|| errno!(EINVAL, "nbytes is negative"))?;
    if offset.checked_add(nbytes).is_none() {
        return Err(errno!(EINVAL, "offset + nbytes overflows"));
    }

    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, raw_fd.try_into()?);

    if file.status_flags().contains(StatusFlags::O_PATH) {
        return Err(errno!(EBADF, "the descriptor is opened with O_PATH"));
    }

    // Range writeback applies to seekable inode-backed storage, including a
    // read-only descriptor. Character devices, pipes and sockets return ESPIPE.
    if !matches!(
        file.path().inode().type_(),
        InodeType::File | InodeType::BlockDevice | InodeType::Dir | InodeType::SymLink
    ) {
        return Err(errno!(ESPIPE, "the file does not support range writeback"));
    }
    if flags == 0 {
        return Ok(SyscallReturn::Return(0));
    }

    // `SyncMode::Data` is `fdatasync`: the data plus the metadata required to
    // retrieve it, which is what a range writeback hint asks for.
    file.sync(SyncMode::Data)?;

    Ok(SyscallReturn::Return(0))
}

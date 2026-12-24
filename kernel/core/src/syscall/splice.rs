// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    events::IoEvents,
    fs::{
        self,
        file::{
            InodeHandle, InodeType, StatusFlags,
            file_table::{RawFileDesc, WithFileTable},
        },
        pipe::PipeHandle,
    },
    prelude::*,
    process::signal::Pollable,
};

/// Transfers one bounded chunk. Short transfers let the caller retry without
/// waiting for a second buffer and without losing a partial success.
pub(super) fn sys_splice(
    fd_in: RawFileDesc,
    off_in_ptr: Vaddr,
    fd_out: RawFileDesc,
    off_out_ptr: Vaddr,
    len: usize,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!(
        "fd_in = {}, off_in = 0x{:x}, fd_out = {}, off_out = 0x{:x}, len = {}, flags = {:#x}",
        fd_in, off_in_ptr, fd_out, off_out_ptr, len, flags
    );

    const VALID_FLAGS: u32 = 0xf; // MOVE, NONBLOCK, MORE and GIFT.
    if flags & !VALID_FLAGS != 0 {
        return Err(errno!(EINVAL));
    }
    if len == 0 {
        return Ok(SyscallReturn::Return(0));
    }
    const SPLICE_F_NONBLOCK: u32 = 0x2;
    let nonblocking = flags & SPLICE_F_NONBLOCK != 0;

    let (in_file, out_file) = ctx
        .thread_local
        .borrow_file_table_mut()
        .read_with(|inner| {
            let in_file = inner.get_file(fd_in.try_into()?)?.clone();
            let out_file = inner.get_file(fd_out.try_into()?)?.clone();
            Ok::<_, Error>((in_file, out_file))
        })?;

    // Check access before consuming any input.
    if !in_file.access_mode().is_readable() {
        return Err(errno!(EBADF, "fd_in is not open for reading"));
    }
    if !out_file.access_mode().is_writable() {
        return Err(errno!(EBADF, "fd_out is not open for writing"));
    }

    let input = in_file
        .downcast_ref::<InodeHandle>()
        .ok_or_else(|| errno!(EINVAL))?;
    let output = out_file
        .downcast_ref::<InodeHandle>()
        .ok_or_else(|| errno!(EINVAL))?;
    let in_pipe = input.downcast_open_file::<PipeHandle>()?;
    let out_pipe = output.downcast_open_file::<PipeHandle>()?;
    if let Some(pipe) = out_pipe
        && let Some(channel) = input.downcast_open_file::<fs::fuse::Channel>()?
    {
        if off_in_ptr != 0 || off_out_ptr != 0 {
            return Err(errno!(ESPIPE));
        }
        let flags = out_file.status_flags();
        if flags.contains(StatusFlags::O_DIRECT) {
            return Err(errno!(EINVAL, "packet pipes cannot carry FUSE frames"));
        }
        // libfuse keeps its staging pipe nonblocking while waiting for
        // requests on a blocking device. Honor each endpoint separately.
        let moved = channel.splice_to(
            pipe,
            len,
            nonblocking || in_file.status_flags().contains(StatusFlags::O_NONBLOCK),
            nonblocking || flags.contains(StatusFlags::O_NONBLOCK),
        )?;
        fs::vfs::notify::on_access(&in_file);
        fs::vfs::notify::on_modify(&out_file);
        return Ok(SyscallReturn::Return(moved as _));
    }
    let in_is_pipe = in_pipe.is_some();
    let out_is_pipe = out_pipe.is_some();
    if (!in_is_pipe && !out_is_pipe)
        || (!in_is_pipe && input.path().inode().type_() != InodeType::File)
        || (!out_is_pipe && output.path().inode().type_() != InodeType::File)
        || Arc::ptr_eq(input.path().inode(), output.path().inode())
    {
        return Err(errno!(
            EINVAL,
            "expected a pipe and a distinct pipe or regular file"
        ));
    }

    let read_offset = |ptr: Vaddr, is_pipe: bool| -> Result<Option<usize>> {
        if ptr == 0 {
            return Ok(None);
        }
        if is_pipe {
            return Err(errno!(ESPIPE, "a pipe has no file offset"));
        }
        let offset: i64 = ctx.user_space().read_val(ptr)?;
        if offset < 0 {
            return Err(errno!(EINVAL, "offset cannot be negative"));
        }
        Ok(Some(offset as usize))
    };
    let off_in = read_offset(off_in_ptr, in_is_pipe)?;
    let off_out = read_offset(off_out_ptr, out_is_pipe)?;
    let out_flags = out_file.status_flags();
    if !out_is_pipe && out_flags.contains(StatusFlags::O_APPEND) {
        return Err(errno!(EINVAL, "cannot splice to an append-mode file"));
    }

    let size = len.min(PAGE_SIZE);
    let check_offset = |offset: usize| {
        if offset > i64::MAX as usize - size {
            return Err(errno!(EINVAL, "file offset overflow"));
        }
        Ok(())
    };
    if let Some(offset) = off_in.or(off_out) {
        check_offset(offset)?;
    }
    let mut buffer = vec![0u8; size].into_boxed_slice();
    let nonblocking = nonblocking
        || (in_is_pipe && in_file.status_flags().contains(StatusFlags::O_NONBLOCK))
        || (out_is_pipe && out_flags.contains(StatusFlags::O_NONBLOCK));

    let mut transfer = || {
        let write = |bytes: &[u8]| {
            if let Some(pipe) = out_pipe {
                // Retry outside the source reservation or file position lock.
                let mut reader = VmReader::from(bytes).to_fallible();
                pipe.write(&mut reader, out_flags | StatusFlags::O_NONBLOCK)
            } else if let Some(offset) = off_out {
                out_file.write_bytes_at(offset, bytes)
            } else {
                out_file.write_bytes(bytes)
            }
        };
        if let Some(pipe) = in_pipe {
            return pipe.splice_to(&mut buffer, nonblocking, write);
        }
        let mut copy = |offset| {
            check_offset(offset)?;
            let n = in_file.read_bytes_at(offset, &mut buffer)?;
            if n == 0 {
                return Ok(0);
            }
            write(&buffer[..n])
        };
        match off_in {
            Some(offset) => copy(offset),
            None => input.splice_from_offset(copy),
        }
    };
    let moved = if let Some(pipe) = out_pipe
        && !nonblocking
    {
        pipe.wait_events(IoEvents::OUT, None, transfer)?
    } else {
        transfer()?
    };

    if let Some(offset) = off_in {
        ctx.user_space()
            .write_val(off_in_ptr, &((offset + moved) as i64))?;
    }
    if let Some(offset) = off_out {
        ctx.user_space()
            .write_val(off_out_ptr, &((offset + moved) as i64))?;
    }
    if moved != 0 {
        fs::vfs::notify::on_access(&in_file);
        fs::vfs::notify::on_modify(&out_file);
    }
    Ok(SyscallReturn::Return(moved as _))
}

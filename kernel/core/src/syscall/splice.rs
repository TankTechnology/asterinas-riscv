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

    let in_inode = in_file.downcast_ref::<InodeHandle>();
    let out_inode = out_file.downcast_ref::<InodeHandle>();
    let in_pipe = in_inode
        .map(|h| h.downcast_open_file::<PipeHandle>())
        .transpose()?
        .flatten();
    let out_pipe = out_inode
        .map(|h| h.downcast_open_file::<PipeHandle>())
        .transpose()?
        .flatten();
    if let Some(pipe) = out_pipe
        && let Some(input) = in_inode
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
    let in_is_socket = in_file.as_socket().is_some();
    let out_is_socket = out_file.as_socket().is_some();
    let in_is_reg = in_inode.is_some_and(|h| h.path().inode().type_() == InodeType::File);
    let out_is_reg = out_inode.is_some_and(|h| h.path().inode().type_() == InodeType::File);
    let same_inode = matches!(
        (in_inode, out_inode),
        (Some(i), Some(o)) if Arc::ptr_eq(i.path().inode(), o.path().inode())
    );
    if (!in_is_pipe && !out_is_pipe)
        || (!in_is_pipe && !in_is_reg && !in_is_socket)
        || (!out_is_pipe && !out_is_reg && !out_is_socket)
        || same_inode
    {
        return Err(errno!(
            EINVAL,
            "expected a pipe and a distinct pipe, regular file, or socket"
        ));
    }

    let read_offset = |ptr: Vaddr, no_offset: bool| -> Result<Option<usize>> {
        if ptr == 0 {
            return Ok(None);
        }
        if no_offset {
            return Err(errno!(ESPIPE, "pipes and sockets have no file offset"));
        }
        let offset: i64 = ctx.user_space().read_val(ptr)?;
        if offset < 0 {
            return Err(errno!(EINVAL, "offset cannot be negative"));
        }
        Ok(Some(offset as usize))
    };
    let off_in = read_offset(off_in_ptr, in_is_pipe || in_is_socket)?;
    let off_out = read_offset(off_out_ptr, out_is_pipe || out_is_socket)?;
    let out_flags = out_file.status_flags();
    if !out_is_pipe && !out_is_socket && out_flags.contains(StatusFlags::O_APPEND) {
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
        || ((in_is_pipe || in_is_socket)
            && in_file.status_flags().contains(StatusFlags::O_NONBLOCK))
        || ((out_is_pipe || out_is_socket) && out_flags.contains(StatusFlags::O_NONBLOCK));

    let mut transfer = || {
        let write = |bytes: &[u8]| {
            if let Some(pipe) = out_pipe {
                // Retry outside the source reservation or file position lock.
                let mut reader = VmReader::from(bytes).to_fallible();
                pipe.write(&mut reader, out_flags | StatusFlags::O_NONBLOCK)
            } else if out_is_socket {
                if nonblocking
                    && out_file
                        .poll(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP, None)
                        .is_empty()
                {
                    return Err(errno!(EAGAIN, "socket is not ready for writing"));
                }
                out_file.write_bytes(bytes)
            } else if let Some(offset) = off_out {
                out_file.write_bytes_at(offset, bytes)
            } else {
                out_file.write_bytes(bytes)
            }
        };
        if let Some(pipe) = in_pipe {
            return pipe.splice_to(&mut buffer, nonblocking, write);
        }
        if in_is_socket {
            if nonblocking
                && in_file
                    .poll(
                        IoEvents::IN | IoEvents::ERR | IoEvents::HUP | IoEvents::RDHUP,
                        None,
                    )
                    .is_empty()
            {
                return Err(errno!(EAGAIN, "socket is not ready for reading"));
            }
            let n = in_file.read_bytes(&mut buffer)?;
            if n == 0 {
                return Ok(0);
            }
            return write(&buffer[..n]);
        }
        let input = in_inode.unwrap();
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

/// Duplicates pipe bytes from `fd_in` to `fd_out` without consuming `fd_in`.
pub(super) fn sys_tee(
    fd_in: RawFileDesc,
    fd_out: RawFileDesc,
    len: usize,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    const VALID_FLAGS: u32 = 0xf;
    const SPLICE_F_NONBLOCK: u32 = 0x2;
    if flags & !VALID_FLAGS != 0 {
        return Err(errno!(EINVAL));
    }

    let (in_file, out_file) = ctx
        .thread_local
        .borrow_file_table_mut()
        .read_with(|inner| {
            let in_file = inner.get_file(fd_in.try_into()?)?.clone();
            let out_file = inner.get_file(fd_out.try_into()?)?.clone();
            Ok::<_, Error>((in_file, out_file))
        })?;
    if !in_file.access_mode().is_readable() || !out_file.access_mode().is_writable() {
        return Err(errno!(EBADF, "tee endpoint access mode mismatch"));
    }

    let input = in_file
        .downcast_ref::<InodeHandle>()
        .ok_or_else(|| errno!(EINVAL))?;
    let output = out_file
        .downcast_ref::<InodeHandle>()
        .ok_or_else(|| errno!(EINVAL))?;
    let in_pipe = input
        .downcast_open_file::<PipeHandle>()?
        .ok_or_else(|| errno!(EINVAL, "tee input must be a pipe"))?;
    let out_pipe = output
        .downcast_open_file::<PipeHandle>()?
        .ok_or_else(|| errno!(EINVAL, "tee output must be a pipe"))?;
    if in_pipe.same_pipe(out_pipe) {
        return Err(errno!(EINVAL, "tee requires distinct pipes"));
    }
    if len == 0 {
        return Ok(SyscallReturn::Return(0));
    }

    let size = len.min(PAGE_SIZE);
    let mut buffer = vec![0u8; size].into_boxed_slice();
    let nonblocking = flags & SPLICE_F_NONBLOCK != 0
        || in_file.status_flags().contains(StatusFlags::O_NONBLOCK)
        || out_file.status_flags().contains(StatusFlags::O_NONBLOCK);
    let out_flags = out_file.status_flags() | StatusFlags::O_NONBLOCK;

    let mut transfer = || {
        in_pipe.tee_to(&mut buffer, nonblocking, |bytes| {
            let mut reader = VmReader::from(bytes).to_fallible();
            out_pipe.write(&mut reader, out_flags)
        })
    };
    let moved = if !nonblocking {
        out_pipe.wait_events(IoEvents::OUT, None, transfer)?
    } else {
        transfer()?
    };
    if moved != 0 {
        fs::vfs::notify::on_access(&in_file);
        fs::vfs::notify::on_modify(&out_file);
    }
    Ok(SyscallReturn::Return(moved as _))
}

/// Splices user pages into a pipe (copying into pipe buffers is standard Linux
/// behavior when pages are not gifted).
pub(super) fn sys_vmsplice(
    fd_out: RawFileDesc,
    io_vec_ptr: Vaddr,
    io_vec_count: usize,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    const VALID_FLAGS: u32 = 0xf;
    const SPLICE_F_NONBLOCK: u32 = 0x2;
    const IOV_MAX: usize = 1024;
    if flags & !VALID_FLAGS != 0 {
        return Err(errno!(EINVAL));
    }

    let out_file = ctx
        .thread_local
        .borrow_file_table_mut()
        .read_with(|inner| inner.get_file(fd_out.try_into()?).map(|f| f.clone()))?;
    if !out_file.access_mode().is_writable() {
        return Err(errno!(EBADF, "vmsplice fd is not open for writing"));
    }
    let output = out_file
        .downcast_ref::<InodeHandle>()
        .ok_or_else(|| errno!(EBADF))?;
    let out_pipe = output
        .downcast_open_file::<PipeHandle>()?
        .ok_or_else(|| errno!(EBADF, "vmsplice target must be a pipe"))?;
    if io_vec_count == 0 {
        return Ok(SyscallReturn::Return(0));
    }
    if io_vec_count > IOV_MAX {
        return Err(errno!(EINVAL, "vmsplice iovec count exceeds IOV_MAX"));
    }

    let user_space = ctx.user_space();
    let mut reader_array =
        crate::util::VmReaderArray::from_user_io_vecs(&user_space, io_vec_ptr, io_vec_count)?;
    let mut write_flags = out_file.status_flags();
    if flags & SPLICE_F_NONBLOCK != 0 {
        write_flags.insert(StatusFlags::O_NONBLOCK);
    }
    let n = out_pipe.write(&mut reader_array, write_flags)?;
    if n != 0 {
        fs::vfs::notify::on_modify(&out_file);
    }
    Ok(SyscallReturn::Return(n as _))
}

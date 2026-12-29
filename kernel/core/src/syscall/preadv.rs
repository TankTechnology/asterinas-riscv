// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs,
    fs::file::file_table::{RawFileDesc, get_file_fast},
    net::socket::util::RecvFlags,
    prelude::*,
    util::VmWriterArray,
};

pub(super) fn sys_readv(
    raw_fd: RawFileDesc,
    io_vec_ptr: Vaddr,
    io_vec_count: usize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let res = do_sys_readv(raw_fd, io_vec_ptr, io_vec_count, ctx)?;
    ctx.posix_thread.usage.io.read(res);
    Ok(SyscallReturn::Return(res as _))
}

pub(super) fn sys_preadv(
    raw_fd: RawFileDesc,
    io_vec_ptr: Vaddr,
    io_vec_count: usize,
    offset_low: u64,
    _offset_high: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    // On 64-bit platforms, Linux assumes the `offset_low` contains the full
    // 64-bit offset.
    // Reference: <https://elixir.bootlin.com/linux/v6.16.9/source/fs/read_write.c#L1114-L1118>.
    let offset = offset_low.cast_signed();
    let res = do_sys_preadv(
        raw_fd,
        io_vec_ptr,
        io_vec_count,
        offset,
        RWFFlag::empty(),
        ctx,
    )?;
    ctx.posix_thread.usage.io.read(res);
    Ok(SyscallReturn::Return(res as _))
}

pub(super) fn sys_preadv2(
    raw_fd: RawFileDesc,
    io_vec_ptr: Vaddr,
    io_vec_count: usize,
    offset_low: u64,
    _offset_high: u64,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    // Linux looks up the file descriptor before validating flags, so invalid
    // fds report EBADF rather than EOPNOTSUPP.
    {
        let mut file_table = ctx.thread_local.borrow_file_table_mut();
        get_file_fast!(&mut file_table, raw_fd.try_into()?);
    }

    // On 64-bit platforms, Linux assumes the `offset_low` contains the full
    // 64-bit offset.
    // Reference: <https://elixir.bootlin.com/linux/v6.16.9/source/fs/read_write.c#L1114-L1118>.
    let offset = offset_low.cast_signed();
    let flags = match RWFFlag::from_bits(flags) {
        Some(flags) => flags,
        None => return Err(errno!(EOPNOTSUPP, "unsupported flags")),
    };
    let res = if offset == -1 {
        do_sys_readv(raw_fd, io_vec_ptr, io_vec_count, ctx)?
    } else {
        do_sys_preadv(raw_fd, io_vec_ptr, io_vec_count, offset, flags, ctx)?
    };
    ctx.posix_thread.usage.io.read(res);
    Ok(SyscallReturn::Return(res as _))
}

fn do_sys_preadv(
    raw_fd: RawFileDesc,
    io_vec_ptr: Vaddr,
    io_vec_count: usize,
    offset: i64,
    flags: RWFFlag,
    ctx: &Context,
) -> Result<usize> {
    debug!(
        "preadv: raw_fd = {}, io_vec_ptr = 0x{:x}, io_vec_counter = 0x{:x}, offset = 0x{:x}",
        raw_fd, io_vec_ptr, io_vec_count, offset
    );

    if offset < 0 {
        return Err(errno!(EINVAL, "offset cannot be negative"));
    }

    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, raw_fd.try_into()?);
    // Non-blocking I/O is not supported by our file systems; reject RWF_NOWAIT
    // explicitly rather than silently performing a blocking I/O operation.
    if flags.contains(RWFFlag::RWF_NOWAIT) {
        return Err(errno!(EOPNOTSUPP, "RWF_NOWAIT is not supported"));
    }

    let user_space = ctx.user_space();
    let mut writer_array = VmWriterArray::from_user_io_vecs(&user_space, io_vec_ptr, io_vec_count)?;

    // Probe with a zero-length read so that unsupported files (e.g., pipes)
    // still return the correct errno even when all buffers are empty.
    if writer_array.writers_mut().is_empty() {
        let mut empty = [0u8; 0];
        let mut writer = VmWriter::from(empty.as_mut_slice()).to_fallible();
        file.read_at(offset as usize, &mut writer)?;
        return Ok(0);
    }

    let mut total_len: usize = 0;
    let mut cur_offset = offset as usize;

    for writer in writer_array.writers_mut() {
        debug_assert!(writer.has_avail());

        // TODO: According to the man page
        // at <https://man7.org/linux/man-pages/man2/readv.2.html>,
        // readv must be atomic,
        // but the current implementation does not ensure atomicity.
        // A suitable fix would be to add a `readv` method for the `FileLike` trait,
        // allowing each subsystem to implement atomicity.
        match file.read_at(cur_offset, writer) {
            Ok(read_len) => {
                total_len += read_len;
                cur_offset += read_len;
            }
            Err(_) if total_len > 0 => break,
            Err(err) => return Err(err),
        }
        if writer.has_avail() {
            // End of file reached or no more data to read
            break;
        }
    }

    if total_len > 0 {
        fs::vfs::notify::on_access(&file);
    }

    Ok(total_len)
}

fn do_sys_readv(
    raw_fd: RawFileDesc,
    io_vec_ptr: Vaddr,
    io_vec_count: usize,
    ctx: &Context,
) -> Result<usize> {
    debug!(
        "raw_fd = {}, io_vec_ptr = 0x{:x}, io_vec_counter = 0x{:x}",
        raw_fd, io_vec_ptr, io_vec_count
    );

    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, raw_fd.try_into()?);

    if io_vec_count == 0 {
        return Ok(0);
    }

    let mut total_len = 0;

    let user_space = ctx.user_space();
    let mut writer_array = VmWriterArray::from_user_io_vecs(&user_space, io_vec_ptr, io_vec_count)?;
    if !writer_array.writers_mut().is_empty()
        && let Some(inode) = file.downcast_ref::<fs::file::InodeHandle>()
        && let Some(pipe) = inode.downcast_open_file::<fs::pipe::PipeHandle>()?
    {
        let len = pipe.read(&mut writer_array, inode.status_flags())?;
        if len > 0 {
            fs::vfs::notify::on_access(&file);
        }
        return Ok(len);
    }
    if !writer_array.writers_mut().is_empty()
        && let Some(inode) = file.downcast_ref::<fs::file::InodeHandle>()
        && let Some(tun) = inode.downcast_open_file::<crate::device::misc::tun::TunFile>()?
    {
        if !inode.access_mode().is_readable() {
            return Err(errno!(EBADF));
        }
        return tun.read_multi(&mut writer_array, inode.status_flags());
    }
    // A vector denotes a single socket operation. Iterating over its elements
    // would split a datagram on write or consume multiple packets on read.
    if !writer_array.writers_mut().is_empty()
        && let Some(socket) = file.as_socket()
    {
        let len = socket
            .recvmsg(&mut writer_array, RecvFlags::empty())?
            .0
            .len();
        if len > 0 {
            fs::vfs::notify::on_access(&file);
        }
        return Ok(len);
    }
    for writer in writer_array.writers_mut() {
        debug_assert!(writer.has_avail());

        // TODO: According to the man page
        // at <https://man7.org/linux/man-pages/man2/readv.2.html>,
        // readv must be atomic,
        // but the current implementation does not ensure atomicity.
        // A suitable fix would be to add a `readv` method for the `FileLike` trait,
        // allowing each subsystem to implement atomicity.
        match file.read(writer) {
            Ok(read_len) => total_len += read_len,
            Err(_) if total_len > 0 => break,
            Err(err) => return Err(err),
        }
        if writer.has_avail() {
            // End of file reached or no more data to read
            break;
        }
    }

    if total_len > 0 {
        fs::vfs::notify::on_access(&file);
    }

    Ok(total_len)
}

bitflags! {
    #[derive(Clone, Copy, Debug)]
    struct RWFFlag: u32 {
        const RWF_HIPRI    = 0x00000001;
        const RWF_DSYNC    = 0x00000002;
        const RWF_SYNC     = 0x00000004;
        const RWF_NOWAIT   = 0x00000008;
        const RWF_NOAPPEND = 0x00000020;
    }
}

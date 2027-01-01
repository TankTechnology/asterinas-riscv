// SPDX-License-Identifier: MPL-2.0

use alloc::boxed::Box;

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::{
        self,
        file::{
            InodeHandle, InodeType, SeekFrom, StatusFlags,
            file_table::{RawFileDesc, WithFileTable},
        },
    },
    prelude::*,
};

const SENDFILE_STACK_BUF_SIZE: usize = 8 * 1024;
const SENDFILE_POOL_BUF_SIZE: usize = 128 * 1024;
const SENDFILE_POOL_CAP: usize = 16;

static SENDFILE_BUF_POOL: SpinLock<Vec<Box<[u8]>>> = SpinLock::new(Vec::new());

struct PooledSendfileBuf(Option<Box<[u8]>>);

impl PooledSendfileBuf {
    fn acquire() -> Self {
        let buf = SENDFILE_BUF_POOL
            .lock()
            .pop()
            .unwrap_or_else(|| vec![0u8; SENDFILE_POOL_BUF_SIZE].into_boxed_slice());
        Self(Some(buf))
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        self.0.as_deref_mut().unwrap()
    }
}

impl Drop for PooledSendfileBuf {
    fn drop(&mut self) {
        if let Some(buf) = self.0.take() {
            let mut pool = SENDFILE_BUF_POOL.lock();
            if pool.len() < SENDFILE_POOL_CAP {
                pool.push(buf);
            }
        }
    }
}

pub(super) fn sys_sendfile(
    out_fd: RawFileDesc,
    in_fd: RawFileDesc,
    offset_ptr: Vaddr,
    count: isize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!("raw offset ptr = 0x{:x}", offset_ptr);

    let offset = if offset_ptr == 0 {
        None
    } else {
        let offset: isize = ctx.user_space().read_val(offset_ptr)?;
        if offset < 0 {
            return Err(errno!(EINVAL, "offset cannot be negative"));
        }
        Some(offset)
    };

    debug!(
        "out_fd = {}, in_fd = {}, offset = {:x?}, count = 0x{:x}",
        out_fd, in_fd, offset, count
    );

    if offset.is_some_and(|off| off.checked_add(count).is_none()) {
        return Err(errno!(EINVAL, "offset + count overflows"));
    }

    let mut count = if count < 0 {
        return Err(errno!(EINVAL, "count cannot be negative"));
    } else {
        count.cast_unsigned()
    };

    let (out_file, in_file) = ctx
        .thread_local
        .borrow_file_table_mut()
        .read_with(|inner| {
            let out_file = inner.get_file(out_fd.try_into()?)?.clone();
            let in_file = inner.get_file(in_fd.try_into()?)?.clone();
            Ok::<_, Error>((out_file, in_file))
        })?;

    // `sendfile` can transfer at most `MAX_COUNT` bytes.
    const MAX_COUNT: usize = 0x7fff_f000;
    if count > MAX_COUNT {
        count = MAX_COUNT;
    }

    let outfile_is_pipe = out_file
        .downcast_ref::<InodeHandle>()
        .is_some_and(|inode_handle| inode_handle.path().inode().type_() == InodeType::NamedPipe);

    // The saved offset is used to restore the correct file position in case a short write occurs.
    let origin_f_pos = if offset.is_none() {
        // When no explicit offset is provided,
        // `in_file` must be seekable
        // so that we can track and restore its file position correctly.
        //
        // Linux normally requires `in_file` to be seekable.
        // See <https://elixir.bootlin.com/linux/v7.0/source/fs/splice.c#L1038>.
        // The one exception is when `out_file` is a pipe,
        // where `sendfile` is desugared into `splice`,
        // which can handle non-seekable `in_file`s.
        //
        // We do not yet support the pipe case
        // and reject non-seekable `in_file`s unconditionally for simplicity.
        // TODO: Support `sendfile` from a non-seekable `in_file` to a pipe.
        Some(in_file.seek(SeekFrom::Current(0)).map_err(|_| {
            if outfile_is_pipe {
                warn!("sendfile from a non-seekable in_file to a pipe is not yet supported");
            }
            errno!(EINVAL, "in_file is not seekable")
        })?)
    } else {
        None
    };

    // Verify that `in_file` is readable and `out_file` is writable upfront,
    // even if the total transfer count is zero.
    if !in_file.access_mode().is_readable() {
        return Err(errno!(EBADF, "in_file is not readable"));
    }
    if !out_file.access_mode().is_writable() {
        return Err(errno!(EBADF, "out_file is not writable"));
    }

    // Linux returns `EINVAL` when `in_file` is a directory,
    // because directories do not implement `splice_read`.
    // We do not yet have `splice_read` on `FileLike`,
    // so we perform this check manually.
    let in_file_is_dir = in_file
        .downcast_ref::<InodeHandle>()
        .is_some_and(|inode_handle| inode_handle.path().inode().type_() == InodeType::Dir);
    if in_file_is_dir {
        return Err(errno!(EINVAL, "in_file is a directory"));
    }

    // Sending to an append-only file is not allowed.
    if !outfile_is_pipe && out_file.status_flags().contains(StatusFlags::O_APPEND) {
        return Err(errno!(EINVAL, "out_file is opened with O_APPEND"));
    }

    let mut total_len = 0;
    let mut offset = offset.map(|offset| offset.cast_unsigned());
    let mut short_write_occurs = false;

    // Zero-bounce fast path for loopback TCP sockets: reads `in_file` directly
    // into a recycled 128 KiB loopback channel chunk (eliminating the second
    // full-payload copy on Nginx/wrk `sendfile`!).
    if let Some(stream_sock) = out_file.downcast_ref::<crate::net::socket::ip::StreamSocket>() {
        let mut used_fast_path = false;
        while total_len < count {
            let remaining = count - total_len;
            match stream_sock.try_sendfile_from(in_file.as_ref(), offset, remaining) {
                Some(Ok(0)) => {
                    used_fast_path = true;
                    break;
                }
                Some(Ok(n)) => {
                    used_fast_path = true;
                    total_len += n;
                    if let Some(off) = offset.as_mut() {
                        *off += n;
                    }
                    if n < remaining && n < SENDFILE_POOL_BUF_SIZE {
                        break;
                    }
                }
                Some(Err(e)) => {
                    if total_len > 0 {
                        if e.error() != Errno::EAGAIN {
                            warn!("error occurs when trying to write file: {:?}", e);
                        }
                        short_write_occurs = true;
                        used_fast_path = true;
                        break;
                    }
                    if e.error() == Errno::EAGAIN
                        && !out_file.status_flags().contains(StatusFlags::O_NONBLOCK)
                    {
                        break;
                    }
                    if offset.is_none() {
                        in_file.seek(SeekFrom::Start(origin_f_pos.unwrap()))?;
                    }
                    return Err(e);
                }
                None => break,
            }
        }
        if used_fast_path {
            if let Some(offset) = offset {
                let Some(offset_val) = i64::try_from(offset)
                    .ok()
                    .and_then(|val| isize::try_from(val).ok())
                else {
                    return Err(errno!(EOVERFLOW, "offset overflow"));
                };
                ctx.user_space().write_val(offset_ptr, &offset_val)?;
            } else if short_write_occurs {
                in_file.seek(SeekFrom::Start(origin_f_pos.unwrap() + total_len))?;
            }
            return Ok(SyscallReturn::Return(total_len as _));
        }
    }

    let mut stack_buf = [0u8; SENDFILE_STACK_BUF_SIZE];
    let mut pooled_buf = if count > SENDFILE_STACK_BUF_SIZE {
        Some(PooledSendfileBuf::acquire())
    } else {
        None
    };
    let buffer: &mut [u8] = match pooled_buf.as_mut() {
        Some(b) => b.as_mut_slice(),
        None => &mut stack_buf[..],
    };

    while total_len < count {
        // The offset decides how to read from `in_file`.
        // If the offset is `Some(_)`, the data will be read from the given offset,
        // and after reading, the file offset of `in_file` will remain unchanged.
        // If the offset is `None`, the data will be read from the file offset,
        // and the file offset of `in_file` is adjusted
        // to reflect the number of bytes read from `in_file`.
        let max_readlen = buffer.len().min(count - total_len);

        // Read from `in_file`.
        let read_res = if let Some(offset) = offset {
            in_file.read_bytes_at(offset, &mut buffer[..max_readlen])
        } else {
            in_file.read_bytes(&mut buffer[..max_readlen])
        };

        let read_len = match read_res {
            Ok(len) => len,
            Err(e) => {
                if total_len > 0 {
                    warn!("error occurs when trying to read file: {:?}", e);
                    break;
                }
                return Err(e);
            }
        };

        if read_len == 0 {
            break;
        }

        // Note: `sendfile` allows sending partial data,
        // so short reads and short writes are all acceptable.
        let write_res = out_file.write_bytes(&buffer[..read_len]);

        match write_res {
            Ok(len) => {
                total_len += len;
                if let Some(offset) = offset.as_mut() {
                    *offset += len;
                }
                if len < read_len {
                    short_write_occurs = true;
                    break;
                }
            }
            Err(e) => {
                if total_len > 0 {
                    if e.error() != Errno::EAGAIN {
                        warn!("error occurs when trying to write file: {:?}", e);
                    }
                    short_write_occurs = true;
                    break;
                }
                if offset.is_none() {
                    in_file.seek(SeekFrom::Start(origin_f_pos.unwrap()))?;
                }
                return Err(e);
            }
        }
    }

    if let Some(offset) = offset {
        ctx.user_space().write_val(offset_ptr, &(offset as isize))?;
    } else if short_write_occurs {
        // Seek `in_file` to the position corresponding to the last byte actually transferred.
        // Note: Since the file offset lock is not held
        // between saving `origin_f_pos` and this point,
        // a race condition may occur if another thread reads from the same file concurrently.
        // Linux permits this behavior and leaves it to userspace to avoid such races.
        let new_f_pos = origin_f_pos.unwrap() + total_len;
        in_file.seek(SeekFrom::Start(new_f_pos))?;
    }

    fs::vfs::notify::on_access(&in_file);
    fs::vfs::notify::on_modify(&out_file);

    ctx.posix_thread.usage.io.read(total_len);
    ctx.posix_thread.usage.io.write(total_len);
    Ok(SyscallReturn::Return(total_len as _))
}

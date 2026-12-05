// SPDX-License-Identifier: MPL-2.0

use core::time::Duration;

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::file::{
        CreationFlags, FileLike, StatusFlags,
        file_table::{FileDesc, get_file_fast},
    },
    ipc::posix_queue::{QueueAttributes, QueueFile},
    prelude::*,
    time::{clocks::RealTimeClock, timer::Timeout, timespec_t, wait::ManagedTimeout},
};

fn name(ctx: &Context, address: Vaddr) -> Result<CString> {
    let name = ctx.user_space().read_cstring(address, 256)?;
    let bytes = name.as_bytes();
    if bytes.is_empty() {
        return Err(Errno::ENOENT.into());
    }
    if bytes.contains(&b'/') || bytes == b"." || bytes == b".." {
        return Err(Errno::EACCES.into());
    }
    Ok(name)
}

pub(super) fn sys_mq_open(
    address: Vaddr,
    flags: u32,
    mode: u16,
    attr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let create = CreationFlags::from_bits_truncate(flags).contains(CreationFlags::O_CREAT);
    let attr = (create && attr != 0)
        .then(|| ctx.user_space().read_val::<QueueAttributes>(attr))
        .transpose()?;
    let name = name(ctx, address)?;
    let ns = ctx.thread_local.borrow_ns_proxy();
    let fd = ns
        .unwrap()
        .ipc_ns()
        .posix_queues()
        .open(name.as_bytes(), flags, mode, attr, ctx)?;
    Ok(SyscallReturn::Return(fd.into()))
}

pub(super) fn sys_mq_unlink(address: Vaddr, ctx: &Context) -> Result<SyscallReturn> {
    let name = name(ctx, address)?;
    let ns = ctx.thread_local.borrow_ns_proxy();
    ns.unwrap()
        .ipc_ns()
        .posix_queues()
        .unlink(name.as_bytes(), ctx)?;
    Ok(SyscallReturn::Return(0))
}

fn with_queue<T>(
    fd: i32,
    ctx: &Context,
    operate: impl FnOnce(&QueueFile) -> Result<T>,
) -> Result<T> {
    let fd = FileDesc::try_from(fd)?;
    let file = {
        let mut table = ctx.thread_local.borrow_file_table_mut();
        get_file_fast!(&mut table, fd).into_owned()
    };
    operate(file.downcast_ref::<QueueFile>().ok_or(Errno::EBADF)?)
}

fn deadline(ctx: &Context, addr: Vaddr) -> Result<Option<ManagedTimeout<'static>>> {
    if addr == 0 {
        return Ok(None);
    }
    let ts: timespec_t = ctx.user_space().read_val(addr)?;
    Ok(Some(ManagedTimeout::new_with_manager(
        Timeout::When(Duration::try_from(ts)?),
        RealTimeClock::timer_manager(),
    )))
}

pub(super) fn sys_mq_timedsend(
    fd: i32,
    address: Vaddr,
    len: usize,
    priority: u32,
    time: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let timeout = deadline(ctx, time)?;
    if priority >= 32768 {
        return Err(Errno::EINVAL.into());
    }
    with_queue(fd, ctx, |queue| {
        if !queue.access_mode().is_writable() {
            return Err(Errno::EBADF.into());
        }
        if len > queue.message_size() {
            return Err(Errno::EMSGSIZE.into());
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| Errno::ENOMEM)?;
        bytes.resize(len, 0);
        if len != 0 {
            ctx.user_space().read_bytes(address, &mut bytes)?;
        }
        queue.send(bytes, priority, timeout, ctx.thread)
    })?;
    Ok(SyscallReturn::Return(0))
}

pub(super) fn sys_mq_timedreceive(
    fd: i32,
    address: Vaddr,
    len: usize,
    priority: Vaddr,
    time: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let timeout = deadline(ctx, time)?;
    let (data, prio) = with_queue(fd, ctx, |queue| {
        if !queue.access_mode().is_readable() {
            return Err(Errno::EBADF.into());
        }
        if len < queue.message_size() {
            return Err(Errno::EMSGSIZE.into());
        }
        queue.receive(timeout, ctx.thread)
    })?;
    let user = ctx.user_space();
    if priority != 0 {
        user.write_val(priority, &prio)?;
    }
    if !data.is_empty() {
        user.write_bytes(address, &data)?;
    }
    Ok(SyscallReturn::Return(data.len() as isize))
}

pub(super) fn sys_mq_getsetattr(
    fd: i32,
    new: Vaddr,
    old: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let user = ctx.user_space();
    let new = (new != 0)
        .then(|| user.read_val::<QueueAttributes>(new))
        .transpose()?;
    if new.is_some_and(|a| a.flags & !i64::from(StatusFlags::O_NONBLOCK.bits()) != 0) {
        return Err(Errno::EINVAL.into());
    }
    let previous = with_queue(fd, ctx, |queue| {
        Ok(queue.attributes(new.map(|a| a.flags != 0)))
    })?;
    if old != 0 {
        user.write_val(old, &previous)?;
    }
    Ok(SyscallReturn::Return(0))
}

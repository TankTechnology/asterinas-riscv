// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    ipc::{
        IpcFlags,
        message_queue::{Message, MessageLimit, MessageQueues, MsqidDs, QueueLookup, Selection},
    },
    prelude::*,
};

const MSG_NOERROR: u32 = 0o10_000;
const MSG_EXCEPT: u32 = 0o20_000;
const MSG_COPY: u32 = 0o40_000;
const IPC_NOWAIT: u32 = IpcFlags::IPC_NOWAIT.bits();

pub(super) fn sys_msgget(key: i32, flags: u32, ctx: &Context) -> Result<SyscallReturn> {
    let id = current_queues(ctx).get_or_create(key, flags, ctx.posix_thread)?;
    Ok(SyscallReturn::Return(id as isize))
}

pub(super) fn sys_msgsnd(
    id: i32,
    buffer: Vaddr,
    size: usize,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let queues = current_queues(ctx);
    if id < 0 || size > queues.read_limit(MessageLimit::MaxMessageSize) as usize {
        return_errno_with_message!(Errno::EINVAL, "invalid message queue ID or message size");
    }

    let user_space = ctx.user_space();
    let kind = user_space.read_val::<i64>(buffer)?;
    if kind <= 0 {
        return_errno_with_message!(Errno::EINVAL, "message type must be positive");
    }

    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| Error::new(Errno::ENOMEM))?;
    bytes.resize(size, 0);
    if size != 0 {
        user_space.read_bytes(payload_address(buffer)?, &mut bytes)?;
    }
    queues.send(id, Message { kind, bytes }, flags & IPC_NOWAIT != 0, ctx)?;
    Ok(SyscallReturn::Return(0))
}

pub(super) fn sys_msgrcv(
    id: i32,
    buffer: Vaddr,
    size: usize,
    kind: i64,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if id < 0 || size > isize::MAX as usize {
        return_errno_with_message!(Errno::EINVAL, "invalid message queue ID or receive size");
    }
    let nowait = flags & IPC_NOWAIT != 0;
    let except = flags & MSG_EXCEPT != 0;
    let selection = if flags & MSG_COPY != 0 {
        if !nowait || except {
            return_errno_with_message!(
                Errno::EINVAL,
                "MSG_COPY requires IPC_NOWAIT without MSG_EXCEPT"
            );
        }
        let index = usize::try_from(kind).map_err(|_| Error::new(Errno::ENOMSG))?;
        Selection::CopyAt(index)
    } else if kind == 0 {
        Selection::First
    } else if kind < 0 {
        Selection::LowestAtMost(kind.saturating_abs())
    } else if except {
        Selection::Except(kind)
    } else {
        Selection::Equal(kind)
    };

    let message =
        current_queues(ctx).receive(id, selection, size, flags & MSG_NOERROR != 0, nowait, ctx)?;
    let user_space = ctx.user_space();
    user_space.write_val(buffer, &message.kind)?;
    let count = message.bytes.len().min(size);
    if count != 0 {
        user_space.write_bytes(payload_address(buffer)?, &message.bytes[..count])?;
    }
    Ok(SyscallReturn::Return(count as isize))
}

pub(super) fn sys_msgctl(
    id: i32,
    command: i32,
    buffer: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    const IPC_RMID: i32 = 0;
    const IPC_SET: i32 = 1;
    const IPC_STAT: i32 = 2;
    const IPC_INFO: i32 = 3;
    const MSG_STAT: i32 = 11;
    const MSG_INFO: i32 = 12;
    const MSG_STAT_ANY: i32 = 13;

    if id < 0 {
        return_errno_with_message!(Errno::EINVAL, "negative message queue ID");
    }
    let queues = current_queues(ctx);
    let user_space = ctx.user_space();
    let value = match command {
        IPC_RMID => {
            queues.remove(id, ctx.posix_thread)?;
            0
        }
        IPC_SET => {
            queues.set(id, user_space.read_val::<MsqidDs>(buffer)?, ctx)?;
            0
        }
        IPC_STAT | MSG_STAT | MSG_STAT_ANY => {
            let lookup = match command {
                IPC_STAT => QueueLookup::ById(id),
                MSG_STAT => QueueLookup::ByIndex(id),
                _ => QueueLookup::Inventory(id),
            };
            let (id, status) = queues.stat(lookup, ctx.posix_thread)?;
            let local_ns = ctx.thread_local.borrow_user_ns();
            user_space.write_val(buffer, &status.for_user_namespace(&local_ns))?;
            if command == IPC_STAT { 0 } else { id }
        }
        IPC_INFO | MSG_INFO => {
            let (highest_index, info) = queues.info(command == MSG_INFO);
            user_space.write_val(buffer, &info)?;
            highest_index
        }
        _ => return_errno_with_message!(Errno::EINVAL, "unknown message queue control command"),
    };
    Ok(SyscallReturn::Return(value as isize))
}

fn current_queues(ctx: &Context) -> Arc<MessageQueues> {
    ctx.thread_local
        .borrow_ns_proxy()
        .unwrap()
        .ipc_ns()
        .message_queues()
        .clone()
}

fn payload_address(buffer: Vaddr) -> Result<Vaddr> {
    buffer
        .checked_add(size_of::<i64>())
        .ok_or_else(|| Error::new(Errno::EFAULT))
}

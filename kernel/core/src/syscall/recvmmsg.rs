// SPDX-License-Identifier: MPL-2.0

use core::time::Duration;

use ostd::mm::VmIo;

use super::{
    SyscallReturn,
    recvmsg::{receive_message, write_received_message},
};
use crate::{
    fs::file::file_table::RawFileDesc,
    net::socket::util::RecvFlags,
    prelude::*,
    time::{Clock, clocks::MonotonicClock, timespec_t},
    util::net::{CUserMmsgHdr, CUserMsgHdr, MSG_CMSG_COMPAT},
};

pub(super) fn sys_recvmmsg(
    sockfd: RawFileDesc,
    messages: Vaddr,
    count: u32,
    flags: i32,
    timeout_addr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags & MSG_CMSG_COMPAT != 0 {
        return Err(errno!(
            EINVAL,
            "compatibility message headers are not supported"
        ));
    }

    let user_space = ctx.user_space();
    let mut timeout = if timeout_addr == 0 {
        None
    } else {
        let duration = Duration::try_from(user_space.read_val::<timespec_t>(timeout_addr)?)?;
        Some((duration, MonotonicClock::get().read_time(), duration))
    };
    let mut flags = RecvFlags::from_bits_truncate(flags);
    let wait_for_one = flags.contains(RecvFlags::MSG_WAITFORONE);
    flags.remove(RecvFlags::MSG_WAITFORONE);

    // Hold one file identity for the batch, without a table borrow during
    // SCM_RIGHTS copyout or while waiting for subsequent messages.
    let file = {
        let file_table = ctx.thread_local.borrow_file_table();
        file_table.read().get_file(sockfd.try_into()?)?.clone()
    };
    let socket = file.as_socket_or_err()?;
    let mut received = 0;
    for i in 0..count as usize {
        let receive_entry = || {
            let addr = CUserMmsgHdr::entry_addr(messages, i)?;
            let user_header = user_space.read_val::<CUserMsgHdr>(addr)?;
            let (output, header) = receive_message(socket, &user_header, &user_space, flags)?;
            write_received_message(user_header, addr, &header, &output, flags, &user_space)?;
            CUserMmsgHdr::write_len(&user_space, addr, output.len())?;
            Ok::<_, Error>(output.flags())
        };
        let output_flags = match receive_entry() {
            Ok(flags) => flags,
            Err(error) if received == 0 => return Err(error),
            Err(_) => break,
        };
        received += 1;
        if wait_for_one {
            flags.insert(RecvFlags::MSG_DONTWAIT);
        }
        if let Some((duration, start, remaining)) = &mut timeout {
            // Linux checks the batch timeout between successful receives.
            // The socket's own receive policy governs each blocking call.
            *remaining =
                duration.saturating_sub(MonotonicClock::get().read_time().saturating_sub(*start));
            if remaining.is_zero() {
                break;
            }
        }
        if output_flags.contains(RecvFlags::MSG_OOB) {
            break;
        }
    }
    if received != 0
        && let Some((_, _, remaining)) = timeout
    {
        user_space.write_val(timeout_addr, &timespec_t::from(remaining))?;
    }
    Ok(SyscallReturn::Return(received))
}

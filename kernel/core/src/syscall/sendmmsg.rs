// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use crate::{
    fs::file::file_table::RawFileDesc,
    net::socket::{Socket, util::SendFlags},
    prelude::*,
    syscall::{SyscallReturn, sendmsg::send_one_message},
    util::net::{CUserMmsgHdr, CUserMsgHdr},
};

pub(super) fn sys_sendmmsg(
    sockfd: RawFileDesc,
    mmsghdrs_addr: Vaddr,
    count: usize,
    flags: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let flags = SendFlags::from_bits(flags).ok_or_else(|| errno!(EINVAL, "invalid send flags"))?;

    debug!(
        "sockfd = {}, mmsghdrs = {:#x}, count = {}, flags = {:?}",
        sockfd, mmsghdrs_addr, count, flags
    );

    if !flags.difference(SendFlags::MSG_NOSIGNAL).is_empty() {
        debug!("sendmmsg flags {:?} are not supported", flags);
    }

    let file = {
        // Reading control messages may access the file table,
        // so we have to clone the file and drop the file table reference here.
        let file_table = ctx.thread_local.borrow_file_table();
        let file_table_locked = file_table.read();
        file_table_locked.get_file(sockfd.try_into()?)?.clone()
    };
    let socket = file.as_socket_or_err()?;

    let mut sent_msgs = 0;
    match send_mmsg_hdrs(socket, mmsghdrs_addr, count, flags, &mut sent_msgs, ctx) {
        // Only return error if no packets are sent successfully.
        Err(e) if sent_msgs == 0 => Err(e),
        _ => Ok(SyscallReturn::Return(sent_msgs as _)),
    }
}

fn send_mmsg_hdrs(
    socket: &dyn Socket,
    mmsghdrs_addr: Vaddr,
    count: usize,
    flags: SendFlags,
    sent_msgs: &mut usize,
    ctx: &Context,
) -> Result<()> {
    let user_space = ctx.user_space();

    for i in 0..count {
        let addr = CUserMmsgHdr::entry_addr(mmsghdrs_addr, i)?;
        let header = user_space.read_val::<CUserMsgHdr>(addr)?;
        let (sent_bytes, has_remaining_bytes) =
            send_one_message::<true>(socket, &header, &user_space, flags)?;
        CUserMmsgHdr::write_len(&user_space, addr, sent_bytes)?;

        *sent_msgs += 1;
        // Preserve stream order when the socket accepts only part of this entry.
        if has_remaining_bytes {
            break;
        }
    }

    Ok(())
}

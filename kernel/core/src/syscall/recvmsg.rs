// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::file::file_table::{RawFileDesc, get_file_fast},
    net::socket::{
        Socket,
        util::{MessageHeader, RecvFlags, RecvOutput},
    },
    prelude::*,
    util::net::CUserMsgHdr,
};

pub(super) fn sys_recvmsg(
    sockfd: RawFileDesc,
    user_msghdr_ptr: Vaddr,
    flags: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, sockfd.try_into()?);
    let socket = file.as_socket_or_err()?;

    let user_space = ctx.user_space();
    let c_user_msghdr: CUserMsgHdr = user_space.read_val(user_msghdr_ptr)?;
    let flags = RecvFlags::from_bits_truncate(flags);

    debug!(
        "sockfd = {}, user_msghdr = {:x?}, flags = {:?}",
        sockfd, c_user_msghdr, flags
    );

    let (output, header) = receive_message(socket, &c_user_msghdr, &user_space, flags)?;

    // Receiving SCM_RIGHTS may insert descriptors into the file table.
    drop(file_table);
    write_received_message(
        c_user_msghdr,
        user_msghdr_ptr,
        &header,
        &output,
        flags,
        &user_space,
    )?;
    Ok(SyscallReturn::Return(output.len() as _))
}

pub(super) fn receive_message(
    socket: &dyn Socket,
    user_header: &CUserMsgHdr,
    user_space: &CurrentUserSpace,
    flags: RecvFlags,
) -> Result<(RecvOutput, MessageHeader)> {
    if user_header.msg_name != 0 && user_header.msg_namelen < 0 {
        return Err(errno!(
            EINVAL,
            "the socket address length cannot be negative"
        ));
    }

    let mut writer = user_header.copy_writer_array_from_user(user_space)?;
    socket.recvmsg(&mut writer, flags)
}

pub(super) fn write_received_message(
    mut user_header: CUserMsgHdr,
    addr: Vaddr,
    header: &MessageHeader,
    output: &RecvOutput,
    flags: RecvFlags,
    user_space: &CurrentUserSpace,
) -> Result<()> {
    user_header.msg_namelen = user_header.write_socket_addr_to_user(header.addr())?;
    let (control_len, control_flags) = user_header.write_control_messages_to_user(
        header.control_messages(),
        user_space,
        flags.contains(RecvFlags::MSG_CMSG_CLOEXEC),
    )?;
    user_header.msg_controllen = control_len as _;
    user_header.msg_flags =
        (output.flags() | control_flags | (flags & RecvFlags::MSG_CMSG_CLOEXEC))
            .bits()
            .cast_unsigned();
    user_space.write_val(addr, &user_header)?;
    Ok(())
}

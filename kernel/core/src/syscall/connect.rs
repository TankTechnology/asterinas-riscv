// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs::file::file_table::{RawFileDesc, get_file_fast},
    prelude::*,
    util::net::read_socket_addr_from_user,
};

pub(super) fn sys_connect(
    sockfd: RawFileDesc,
    sockaddr_ptr: Vaddr,
    addr_len: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let socket_addr = read_socket_addr_from_user(sockaddr_ptr, addr_len as _)?;
    debug!("fd = {sockfd}, socket_addr = {socket_addr:?}");
    if let Some(policy) = ctx.process.agent_policy() {
        policy.check_connect(&socket_addr)?;
    }
    if let Some(domain) = ctx.process.landlock_domain() {
        domain.check_net(
            &socket_addr,
            crate::security::landlock::LANDLOCK_ACCESS_NET_CONNECT_TCP,
        )?;
    }

    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, sockfd.try_into()?);
    let socket = file.as_socket_or_err()?;

    socket.connect(socket_addr)?;

    Ok(SyscallReturn::Return(0))
}

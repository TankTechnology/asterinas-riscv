// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::file::file_table::{RawFileDesc, get_file_fast},
    prelude::*,
    util::net::{CSocketOptionLevel, new_raw_socket_option},
};

pub(super) fn sys_setsockopt(
    sockfd: RawFileDesc,
    level: i32,
    optname: i32,
    optval: Vaddr,
    optlen: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let level = CSocketOptionLevel::try_from(level).map_err(|_| Errno::ENOPROTOOPT)?;

    if optlen < 0 {
        return Err(errno!(EINVAL, "optlen is negative"));
    }
    let optlen = optlen.cast_unsigned();

    debug!(
        "level = {:?}, sockfd = {}, optname = {}, optval = {}",
        level, sockfd, optname, optlen
    );

    let file = {
        let mut file_table = ctx.thread_local.borrow_file_table_mut();
        get_file_fast!(&mut file_table, sockfd.try_into()?).into_owned()
    };
    let socket = file.as_socket_or_err()?;

    const SO_ATTACH_FILTER: i32 = 26;
    const SO_ATTACH_BPF: i32 = 50;
    const SO_DETACH_FILTER: i32 = 27;
    if matches!(level, CSocketOptionLevel::SOL_SOCKET) {
        if optname == SO_ATTACH_FILTER
            && let Some(filter) = socket.socket_filter()
        {
            // sock_fprog is a padded u16 length followed by a user pointer.
            if optlen as usize != 2 * size_of::<Vaddr>() {
                return Err(errno!(EINVAL, "invalid sock_fprog size"));
            }
            filter.attach_classic(crate::util::bpf::read_prog_from_user(ctx, optval)?);
            return Ok(SyscallReturn::Return(0));
        }
        if optname == SO_ATTACH_BPF {
            let filter = socket
                .socket_filter()
                .ok_or_else(|| errno!(EOPNOTSUPP, "unsupported socket filter"))?;
            if optlen as usize != size_of::<i32>() {
                return Err(errno!(EINVAL, "expected a program descriptor"));
            }
            let fd = ctx.user_space().read_val::<i32>(optval)?;
            let program = super::bpf::socket_filter_from_fd(ctx, fd)?;
            filter.attach(program);
            return Ok(SyscallReturn::Return(0));
        }
        if optname == SO_DETACH_FILTER
            && let Some(filter) = socket.socket_filter()
        {
            filter.detach()?;
            return Ok(SyscallReturn::Return(0));
        }
    }

    let raw_option = {
        let mut option = new_raw_socket_option(level, optname)?;
        option.read_from_user(optval, optlen)?;
        option
    };
    debug!("raw option: {:?}", raw_option);

    socket.set_option(raw_option.as_sock_option())?;

    Ok(SyscallReturn::Return(0))
}

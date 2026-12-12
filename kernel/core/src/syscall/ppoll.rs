// SPDX-License-Identifier: MPL-2.0

use core::time::Duration;

use ostd::mm::VmIo;

use super::{
    SyscallReturn,
    poll::do_sys_poll,
    rt_sigprocmask::{RequireFullSize, UserSigSetPtr},
    select::with_poll_select_timeout,
};
use crate::{prelude::*, process::posix_thread::ContextPthreadAdminApi, time::timespec_t};

pub(super) fn sys_ppoll(
    fds: Vaddr,
    nfds: u32,
    timespec_addr: Vaddr,
    sigmask_addr: Vaddr,
    sigmask_size: usize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let user_space = ctx.user_space();

    let timeout = if timespec_addr != 0 {
        let time_spec = user_space.read_val::<timespec_t>(timespec_addr)?;
        Some(Duration::try_from(time_spec)?)
    } else {
        None
    };

    if sigmask_addr != 0 {
        let sigmask_ptr = {
            let size_policy = RequireFullSize::new(sigmask_size)?;
            UserSigSetPtr::new(&user_space, sigmask_addr, size_policy)
        };
        let sigmask = sigmask_ptr.read_val()?;
        ctx.save_and_set_sig_mask(sigmask);
    }

    with_poll_select_timeout::<timespec_t>(timeout, timespec_addr, ctx, || {
        do_sys_poll(fds, nfds, timeout, ctx)
    })
}

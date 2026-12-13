// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::{Pgid, Pid},
};

pub(super) fn sys_setpgid(pid: Pid, pgid: Pgid, ctx: &Context) -> Result<SyscallReturn> {
    let current = ctx.process.as_ref();

    // The documentation quoted below is from
    // <https://www.man7.org/linux/man-pages/man2/setpgid.2.html>.

    if pid.cast_signed() < 0 || pgid.cast_signed() < 0 {
        return Err(errno!(EINVAL, "negative PIDs or PGIDs are not valid"));
    }

    // "If `pid` is zero, then the process ID of the calling process is used."
    let pid = if pid == 0 { current.local_pid() } else { pid };
    // "If `pgid` is zero, then the PGID of the process specified by `pid` is made the same as its
    // process ID."
    let pgid = if pgid == 0 { pid } else { pgid };

    debug!("pid = {}, pgid = {}", pid, pgid);

    let namespace = current.pid_ns();
    let global_pid = namespace
        .global_id(pid)
        .ok_or_else(|| Error::new(Errno::ESRCH))?;
    let global_group = if pgid == pid {
        global_pid
    } else if namespace.is_init() {
        pgid
    } else {
        namespace
            .group_of_vpgid(pgid)
            .ok_or_else(|| Error::new(Errno::EPERM))?
            .pgid()
    };
    current.move_process_to_group(global_pid, global_group)?;

    Ok(SyscallReturn::Return(0))
}

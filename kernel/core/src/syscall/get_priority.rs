// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::{Pgid, Pid, Uid, pid_table, posix_thread::AsPosixThread},
    thread::Thread,
};

pub(super) fn sys_get_priority(which: i32, who: u32, ctx: &Context) -> Result<SyscallReturn> {
    let prio_target = PriorityTarget::new(which, who, ctx)?;
    debug!("get_priority: prio_target = {:?}", prio_target);

    let threads = get_threads(prio_target)?;
    let minimum = threads.iter().map(|t| t.sched_attr().nice()).min().unwrap();
    // The kernel ABI encodes nice -20 through 19 as 40 through 1.
    Ok(SyscallReturn::Return((20 - minimum.value().get()) as _))
}

pub(super) fn get_threads(target: PriorityTarget) -> Result<Vec<Arc<Thread>>> {
    let threads: Vec<_> = match target {
        PriorityTarget::Process(tid) => pid_table::pid_table_mut()
            .get_thread(tid)
            .into_iter()
            .collect(),
        PriorityTarget::ProcessGroup(_) | PriorityTarget::User(_) => {
            let snapshot: Vec<_> = pid_table::pid_table_mut().iter_threads().collect();
            snapshot
                .into_iter()
                .filter(|thread| {
                    let target_thread = thread.as_posix_thread().unwrap();
                    match target {
                        PriorityTarget::ProcessGroup(pgid) => target_thread
                            .weak_process()
                            .upgrade()
                            .is_some_and(|process| process.pgid() == pgid),
                        PriorityTarget::User(uid) => target_thread.credentials().ruid() == uid,
                        PriorityTarget::Process(_) => unreachable!(),
                    }
                })
                .collect()
        }
    };
    if threads.is_empty() {
        return Err(errno!(ESRCH, "the target does not exist"));
    }
    Ok(threads)
}

#[derive(Debug)]
pub(super) enum PriorityTarget {
    /// Apply to the process of the specified process ID.
    Process(Pid),
    /// Apply to the processes that belong to the specified process group.
    ProcessGroup(Pgid),
    /// Apply to the processes that are running under the specified user.
    User(Uid),
}

impl PriorityTarget {
    pub(super) fn new(which: i32, who: u32, ctx: &Context) -> Result<Self> {
        let which = Which::try_from(which).map_err(|_| errno!(EINVAL, "invalid which value"))?;
        match which {
            Which::PRIO_PROCESS => {
                let pid = if who == 0 {
                    ctx.posix_thread.tid()
                } else {
                    who as Pid
                };
                Ok(Self::Process(pid))
            }
            Which::PRIO_PGRP => {
                let pgid = if who == 0 {
                    ctx.process.pgid()
                } else {
                    who as Pgid
                };
                Ok(Self::ProcessGroup(pgid))
            }
            Which::PRIO_USER => {
                let uid = if who == 0 {
                    ctx.posix_thread.credentials().ruid()
                } else {
                    Uid::new(who)
                };
                Ok(Self::User(uid))
            }
        }
    }
}

#[expect(non_camel_case_types)]
#[repr(i32)]
#[derive(Clone, Debug, TryFromInt)]
enum Which {
    PRIO_PROCESS = 0,
    PRIO_PGRP = 1,
    PRIO_USER = 2,
}

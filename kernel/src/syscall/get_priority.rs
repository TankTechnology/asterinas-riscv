// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::{Pgid, Uid, pid_table, posix_thread::AsPosixThread},
    thread::{Thread, Tid},
};

pub fn sys_get_priority(which: i32, who: u32, ctx: &Context) -> Result<SyscallReturn> {
    let prio_target = PriorityTarget::new(which, who, ctx)?;
    debug!("get_priority prio_target: {:?}", prio_target);

    let threads = get_threads(prio_target)?;
    let minimum = threads
        .iter()
        .map(|thread| thread.sched_attr().nice())
        .min()
        .unwrap();
    // The kernel ABI encodes nice values -20 through 19 as 40 through 1.
    Ok(SyscallReturn::Return((20 - minimum.value().get()) as _))
}

pub(super) fn get_threads(target: PriorityTarget) -> Result<Vec<Arc<Thread>>> {
    let threads: Vec<_> = match target {
        PriorityTarget::Thread(tid) => pid_table::pid_table_mut()
            .get_thread(tid)
            .into_iter()
            .collect(),
        PriorityTarget::ProcessGroup(_) | PriorityTarget::User(_) => {
            // Release the PID table before inspecting thread credentials or groups.
            let snapshot: Vec<_> = pid_table::pid_table_mut().iter_threads().collect();
            snapshot
                .into_iter()
                .filter(|thread| {
                    let Some(thread) = thread.as_posix_thread() else {
                        return false;
                    };
                    match target {
                        PriorityTarget::ProcessGroup(pgid) => thread
                            .weak_process()
                            .upgrade()
                            .is_some_and(|process| process.pgid() == pgid),
                        PriorityTarget::User(uid) => thread.credentials().ruid() == uid,
                        PriorityTarget::Thread(_) => unreachable!(),
                    }
                })
                .collect()
        }
    };
    if threads.is_empty() {
        return_errno_with_message!(Errno::ESRCH, "the priority target does not exist");
    }
    Ok(threads)
}

#[derive(Debug)]
pub(super) enum PriorityTarget {
    Thread(Tid),
    ProcessGroup(Pgid),
    User(Uid),
}

impl PriorityTarget {
    pub(super) fn new(which: i32, who: u32, ctx: &Context) -> Result<Self> {
        let which = Which::try_from(which)
            .map_err(|_| Error::with_message(Errno::EINVAL, "invalid which value"))?;
        Ok(match which {
            Which::PRIO_PROCESS => {
                let tid = if who == 0 {
                    ctx.posix_thread.tid()
                } else {
                    who
                };
                Self::Thread(tid)
            }
            Which::PRIO_PGRP => {
                let pgid = if who == 0 {
                    ctx.process.pgid()
                } else {
                    who as Pgid
                };
                Self::ProcessGroup(pgid)
            }
            Which::PRIO_USER => {
                let uid = if who == 0 {
                    ctx.posix_thread.credentials().ruid()
                } else {
                    Uid::new(who)
                };
                Self::User(uid)
            }
        })
    }
}

#[expect(non_camel_case_types)]
#[repr(i32)]
#[derive(Clone, Debug, TryFromInt)]
pub(super) enum Which {
    PRIO_PROCESS = 0,
    PRIO_PGRP = 1,
    PRIO_USER = 2,
}

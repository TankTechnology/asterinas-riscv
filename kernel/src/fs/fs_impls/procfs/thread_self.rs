// SPDX-License-Identifier: MPL-2.0

use alloc::format;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcSym, ProcSymOps},
        vfs::inode::{Inode, SymbolicLink},
    },
    prelude::*,
    process::{PidNamespace, posix_thread::AsPosixThread},
};

/// Represents the inode at `/proc/thread-self`.
pub(super) struct ThreadSelfSymOps(Arc<PidNamespace>);

impl ThreadSelfSymOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        // Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/fs/proc/thread_self.c#L50>
        ProcSym::new(Self(super::mount_pid_ns(&parent)), parent, mkmod!(a+rwx))
    }
}

impl ProcSymOps for ThreadSelfSymOps {
    fn read_link(&self) -> Result<SymbolicLink> {
        let process = current!();
        let pid = process.pid_in_ns(&self.0).ok_or(Errno::ENOENT)?;
        let tid = current_thread!()
            .as_posix_thread()
            .unwrap()
            .proc_tid_in(&process, &self.0)
            .ok_or(Errno::ENOENT)?;
        Ok(SymbolicLink::Plain(format!("{}/task/{}", pid, tid)))
    }
}

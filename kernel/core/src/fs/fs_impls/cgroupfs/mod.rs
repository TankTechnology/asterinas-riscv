// SPDX-License-Identifier: MPL-2.0

pub(crate) use cgroup_ns::CgroupNamespace;
pub(in crate::fs) use controller::controller_names;
pub(crate) use controller::cpu::{CpuGroup, CpuStatKind, charge_cpu_time};
use controller::memory::MemoryAccount;
use fs::CgroupFsType;
use inode::CgroupInode;
pub(crate) use systree_node::{CgroupMembership, CgroupNode, CgroupSysNode};
pub(in crate::fs) use systree_node::{CgroupSystem, cgroup_count};

use crate::{
    fs::{
        file::file_table::{RawFileDesc, get_file_fast},
        utils::systree_inode::{SysTreeInodeTy, SysTreeNodeKind},
    },
    prelude::*,
};
pub(crate) fn current_memory_account() -> Option<Arc<MemoryAccount>> {
    let process = crate::process::Process::current()?;
    let group = process.cgroup();
    let account = if let Some(node) = group.get().as_deref() {
        node.controller().memory_account.clone()
    } else {
        CgroupSystem::singleton()
            .controller()
            .memory_account
            .clone()
    };
    Some(account)
}

/// Handles a `memory.max` charge failure from the page fault path.
///
/// Page fault handling cannot sleep or wait for reclaim. Queue an uncatchable
/// SIGKILL on the faulting process (its thread group) and return immediately:
/// its pages (and `MemoryCharge`s) are released during process exit, which lets
/// surviving processes sharing the limit allocate again on their next fault.
pub(crate) fn handle_cgroup_oom(failing: &Arc<MemoryAccount>) {
    failing.record_oom();
    let Some(process) = crate::process::Process::current() else {
        return;
    };
    // Never OOM-kill the global init from a cgroup limit.
    if process.pid() == 1 {
        return;
    }
    failing.record_oom_kill();
    process.enqueue_signal(Box::new(
        crate::process::signal::signals::kernel::KernelSignal::forced(
            crate::process::signal::constants::SIGKILL,
        ),
    ));
}

/// Resolves a cgroup-v2 directory file descriptor (as passed to `clone3`'s
/// `CLONE_INTO_CGROUP` via its `cgroup` field) to the corresponding
/// [`CgroupNode`], or `Ok(None)` when the descriptor refers to the root
/// cgroup (`/sys/fs/cgroup`).
pub(crate) fn cgroup_node_from_fd(fd: u64, ctx: &Context) -> Result<Option<Arc<CgroupNode>>> {
    let raw_fd =
        RawFileDesc::try_from(fd).map_err(|_| errno!(EBADF, "invalid cgroup file descriptor"))?;

    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, raw_fd.try_into()?);
    let inode_handle = file.as_inode_handle_or_err()?;

    let inode = inode_handle.path().inode();
    let cgroup_inode = inode
        .as_ref()
        .downcast_ref::<CgroupInode>()
        .ok_or_else(|| errno!(EINVAL, "the fd is not a cgroup directory"))?;

    let SysTreeNodeKind::Branch(branch_node) = cgroup_inode.node_kind() else {
        return Err(errno!(EINVAL, "the cgroup inode is not a directory node"));
    };
    if let Ok(cgroup_node) = Arc::downcast::<CgroupNode>(branch_node.clone()) {
        return Ok(Some(cgroup_node));
    }
    if Arc::downcast::<CgroupSystem>(branch_node.clone()).is_ok() {
        return Ok(None);
    }
    Err(errno!(EINVAL, "cannot resolve the cgroup node"))
}

// Set this module's log prefix for `ostd::log`.
macro_rules! __log_prefix {
    () => {
        "cgroup: "
    };
}

mod cgroup_ns;
mod controller;
mod fs;
mod inode;
mod systree_node;

// This method should be called during kernel file system initialization,
// _after_ `aster_systree::init`.
pub(super) fn init() {
    crate::fs::vfs::registry::register(&CgroupFsType).unwrap();
}

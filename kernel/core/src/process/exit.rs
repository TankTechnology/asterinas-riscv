// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::Ordering;

use super::{INIT_PROCESS_PID, Pid, Process, pid_table};
use crate::{
    events::IoEvents,
    fs::cgroupfs::CgroupMembership,
    prelude::*,
    process::signal::{
        constants::{CLD_EXITED, CLD_KILLED, SIGCHLD},
        signals::{kernel::KernelSignal, raw::RawSignal},
    },
};

/// Exits the current POSIX process.
///
/// This is for internal use. Do NOT call this directly. When the last thread in the process exits,
/// [`do_exit`] or [`do_exit_group`] will invoke this method automatically.
///
/// [`do_exit`]: crate::process::posix_thread::do_exit
/// [`do_exit_group`]: crate::process::posix_thread::do_exit_group
pub(super) fn exit_process(current_process: &Process) {
    current_process.status().set_vfork_child(false);

    if !current_process.pid_ns().is_init() && current_process.local_pid() == 1 {
        current_process.pid_ns().shut_down();
        super::wait::reap_namespace_orphans(current_process);
    }

    // Drop fields in `Process`.
    current_process.clear_vm_checkpoints();
    drop_after!(current_process.lock_vmar().set_vmar(None));

    // Move the children to the reaper process and send them signals. The children should see a new
    // parent when they receive the signal.
    let children = move_children_to_reaper_process(current_process);
    send_parent_death_signal(&children);
    for child in children.values() {
        super::wait::recheck_zombie(child);
    }
    drop(children);

    // Mark the current process as a zombie. After this point, it may be reaped concurrently and
    // removed from the process tree. For example, the process may no longer have a live parent if
    // the parent exits after reaping the process.
    //
    // This must happen after `move_children_to_reaper_process`. See the comments in
    // `find_reaper_process` for details.
    {
        let mut membership = CgroupMembership::write_lock();
        membership.move_process_to_root(current_process);
    }
    let parent = super::wait::publish_child_exit(current_process);
    for (namespace, _) in current_process.namespace_pids() {
        namespace.notify_process_exit();
    }

    if let Some(pollee) = current_process.pidfile_pollee.get() {
        pollee.notify(IoEvents::IN);
    }

    if let Some(parent) = parent {
        send_child_death_signal(current_process, &parent);
    }
}

/// Drops a value after releasing the lock or borrow guard.
///
/// For example, [`ThreadLocal::vmar`] needs to be borrowed during a context switch. This means that
/// the kernel may panic if we borrow it as mutable and tries to acquire a mutex while dropping the
/// last [`VmarHandle`]. This utility macro ensures that the value is dropped only after the borrow
/// guard has been released, preventing all these issues.
///
/// [`ThreadLocal::vmar`]: super::posix_thread::ThreadLocal::vmar
/// [`VmarHandle`]: crate::vm::vmar::VmarHandle
macro_rules! drop_after {
    ($expr:expr) => {
        let val = $expr;
        drop(val);
    };
}

pub(super) use drop_after;

/// Moves the children to a reaper process.
///
/// Returns the moved children. Note that no new processes can become this process's children after
/// this point, so the returned children reliably represent the set of children at the time the
/// process exits.
fn move_children_to_reaper_process(current_process: &Process) -> BTreeMap<Pid, Arc<Process>> {
    if current_process.is_init_process() {
        return BTreeMap::new();
    }

    while let Some(reaper_process) = find_reaper_process(current_process) {
        if let Ok(children) = move_process_children(current_process, &reaper_process) {
            reaper_process.children_wait_queue().wake_all();
            return children;
        }
    }

    // A nested namespace init takes orphans in its own namespace. While it is
    // exiting, children may instead be adopted by the nearest living ancestor init.
    for (namespace, local_pid) in current_process.namespace_pids() {
        if local_pid == 1 {
            continue;
        }
        if let Some(reaper) = namespace.process_of_vpid(1)
            && let Ok(children) = move_process_children(current_process, &reaper)
        {
            reaper.children_wait_queue().wake_all();
            return children;
        }
    }

    let init_process = pid_table::pid_table_mut()
        .get_process(INIT_PROCESS_PID)
        .unwrap();
    let children = move_process_children(current_process, &init_process).unwrap();
    init_process.children_wait_queue().wake_all();

    children
}

/// Finds a reaper process for `current_process`.
///
/// If there is no reaper process for `current_process`, returns `None`.
fn find_reaper_process(current_process: &Process) -> Option<Arc<Process>> {
    // The current process is not yet zombie (see `exit_process`), so it cannot have been reaped,
    // and it is still present in its parent's children map. An exiting parent will move the
    // current process to a new reaper (updating this `Weak` reference) before becoming zombie
    // itself. Therefore, the parent is always alive and `upgrade` cannot fail.
    let mut parent = current_process.parent().lock().process().upgrade().unwrap();

    loop {
        if !Arc::ptr_eq(current_process.pid_ns(), parent.pid_ns()) {
            return None;
        }
        if parent.is_init_process() {
            return Some(parent);
        }

        if !parent.has_child_subreaper.load(Ordering::Acquire) {
            return None;
        }

        let is_reaper = parent.is_child_subreaper();
        let is_zombie = parent.status().is_zombie();
        if is_reaper && !is_zombie {
            return Some(parent);
        }

        let grandparent = parent.parent().lock().process().upgrade();
        if let Some(grandparent) = grandparent {
            parent = grandparent;
        } else {
            // The grandparent was concurrently reaped and dropped, so we lost the path up the
            // ancestor chain. Retry from the current process's parent to pick up the latest reaper
            // assignment. This `upgrade` won't fail for the same reason explained above.
            parent = current_process.parent().lock().process().upgrade().unwrap();
        }
    }
}

/// Moves the children of `current_process` to be the children of `reaper_process`.
///
/// Returns the moved children on success. Otherwise, if the `reaper_process` is zombie, returns
/// `Err(())`.
fn move_process_children(
    current_process: &Process,
    reaper_process: &Arc<Process>,
) -> Result<BTreeMap<Pid, Arc<Process>>, ()> {
    // Lock order: children of process -> parent of process
    let mut reaper_process_children = reaper_process.children().lock();
    let Some(reaper_process_children) = reaper_process_children.as_mut() else {
        // The reaper process has exited, and it is not the init process
        // (since we never clear the init process's children).
        return Err(());
    };

    // We hold the lock of children while updating the children's parents.
    // This ensures when dealing with CLONE_PARENT,
    // the retrial will see an up-to-date real parent.
    let mut current_children = current_process.children().lock();
    let children = current_children.take().unwrap();

    for child_process in children.values() {
        let mut parent = child_process.parent.lock();
        reaper_process_children.insert(child_process.pid(), child_process.clone());
        // An adopted child reports SIGCHLD even if clone requested a different
        // exit signal. Publish this before the new parent can reap the child.
        child_process.set_exit_signal(SIGCHLD);
        parent.set_process(reaper_process);
    }

    Ok(children)
}

/// Sends parent-death signals to the children.
//
// FIXME: According to the Linux implementation, the signal should be sent when the POSIX thread
// that created the child exits, not when the whole process exits. For more details, see the
// "CAVEATS" section in <https://man7.org/linux/man-pages/man2/pr_set_pdeathsig.2const.html>.
fn send_parent_death_signal(children: &BTreeMap<Pid, Arc<Process>>) {
    for child in children.values() {
        let Some(signum) = child.parent_death_signal() else {
            continue;
        };

        // FIXME: Set `si_pid` in the `siginfo_t` argument.
        let signal = Box::new(KernelSignal::new(signum));
        child.enqueue_signal(signal);
    }
}

/// Sends a child-death signal to the parent.
fn send_child_death_signal(current_process: &Process, parent: &Process) {
    if let Some(signum) = current_process.exit_signal() {
        if signum == SIGCHLD {
            let exit_code = current_process.status().exit_code();
            let signal = exit_code & 0x7f;
            let (code, status) = if signal != 0 {
                (CLD_KILLED, signal as i32)
            } else {
                (CLD_EXITED, ((exit_code >> 8) & 0xff) as i32)
            };
            let info = current_process.child_state_siginfo(parent, code, status);
            parent.enqueue_signal(Box::new(RawSignal::new(info)));
        } else {
            parent.enqueue_signal(Box::new(KernelSignal::new(signum)));
        }
    };
    parent.children_wait_queue().wake_all();
}

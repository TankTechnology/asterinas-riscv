// SPDX-License-Identifier: MPL-2.0

use super::{
    ExitCode, Pid, Process, UsageCounts,
    process_filter::ProcessFilter,
    signal::{constants::SIGCHLD, with_sigmask_changed},
};
use crate::{
    prelude::*,
    process::{
        ReapedChildrenStats, Uid, pid_table,
        posix_thread::{AsPosixThread, PosixThread, ptrace::PtraceWaitStatus},
        signal::sig_num::SigNum,
        status::StopWaitStatus,
    },
    thread::{Thread, Tid},
    time::clocks::ProfClock,
};

// The definition of WaitOptions is from Occlum
bitflags! {
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct WaitOptions: u32 {
        const WNOHANG    = 0x1;
        const WSTOPPED   = 0x2; // Same as WUNTRACED
        const WEXITED    = 0x4;
        const WCONTINUED = 0x8;
        const WNOWAIT    = 0x01000000;
        const WNOTHREAD  = 0x20000000;
        const WALL       = 0x40000000;
        const WCLONE     = 0x80000000;
    }
}

impl WaitOptions {
    pub(crate) fn check(&self) -> Result<()> {
        let supported_args = WaitOptions::WNOHANG
            | WaitOptions::WSTOPPED
            | WaitOptions::WCONTINUED
            | WaitOptions::WEXITED
            | WaitOptions::WNOWAIT
            | WaitOptions::WALL;
        if !supported_args.contains(*self) {
            warn!(
                "unsupported wait options are found: {:?}",
                *self - supported_args
            );
        }

        Ok(())
    }
}

pub(crate) fn do_wait(
    child_filter: ProcessFilter,
    wait_options: WaitOptions,
    ctx: &Context,
) -> Result<Option<WaitStatus>> {
    wait_options.check()?;

    let is_nonblocking = if let ProcessFilter::WithPidfd(pid_file) = &child_filter {
        pid_file.is_nonblocking()
    } else {
        false
    };

    let zombie_child = with_sigmask_changed(
        ctx,
        |sigmask| sigmask + SIGCHLD,
        || {
            ctx.process.children_wait_queue().pause_until(|| {
                let has_unready_tracee = match try_wait_tracees(&child_filter, wait_options, ctx) {
                    WaitResult::Found(status) => return Some(Ok(Some(status))),
                    WaitResult::MatchedButUnready => true,
                    WaitResult::NoMatch => false,
                };

                let has_unready_child = match try_wait_children(&child_filter, wait_options, ctx) {
                    WaitResult::Found(status) => return Some(Ok(Some(status))),
                    WaitResult::MatchedButUnready => true,
                    WaitResult::NoMatch => false,
                };

                if !has_unready_tracee && !has_unready_child {
                    return Some(Err(errno!(ECHILD, "the process has no child to wait",)));
                }

                if wait_options.contains(WaitOptions::WNOHANG) {
                    return Some(Ok(None));
                }

                if is_nonblocking {
                    return Some(Err(errno!(
                        EAGAIN,
                        "the PID file is nonblocking and the child has not terminated",
                    )));
                }

                // wait
                None
            })
        },
    )??;

    Ok(zombie_child)
}

fn wait_filter(
    child_pid: Option<Pid>,
    child: &Arc<Process>,
    child_filter: &ProcessFilter,
    observer: &Arc<crate::process::PidNamespace>,
) -> bool {
    let Some(child_pid) = child_pid else {
        return false;
    };
    match &child_filter {
        ProcessFilter::Any => true,
        ProcessFilter::WithPid(pid) => child_pid == *pid,
        ProcessFilter::WithPgid(pgid) => child.pgid_in(observer) == Some(*pgid),
        ProcessFilter::CallerGroup(pgid) => child.pgid() == *pgid,
        ProcessFilter::WithPidfd(pid_file) => match pid_file.process_opt() {
            Some(process) => Arc::ptr_eq(&process, child),
            None => false,
        },
    }
}

pub(crate) enum WaitStatus {
    Zombie(Arc<Process>),
    Stop(Arc<Process>, SigNum),
    Continue(Arc<Process>),
    TraceeContinue(Arc<Thread>, Arc<Process>),
    TraceeExit(Arc<Thread>, Arc<Process>),
    TraceeStop(Arc<Thread>, Arc<Process>, PtraceWaitStatus),
}

impl WaitStatus {
    pub(crate) fn pid_in(&self, observer: &Arc<crate::process::PidNamespace>) -> Pid {
        match self {
            Self::Zombie(process) | Self::Stop(process, _) | Self::Continue(process) => {
                process.pid_in(observer)
            }
            Self::TraceeContinue(thread, process)
            | Self::TraceeExit(thread, process)
            | Self::TraceeStop(thread, process, _) => {
                thread.as_posix_thread().unwrap().tid_in(process, observer)
            }
        }
        .expect("wait only returns targets visible to the caller")
    }

    pub(crate) fn uid(&self) -> Uid {
        match self.source() {
            WaitStatusSource::Process(process) => process
                .main_thread()
                .as_posix_thread()
                .unwrap()
                .credentials()
                .ruid(),
            WaitStatusSource::Thread(thread) => thread.credentials().ruid(),
        }
    }

    pub(crate) fn prof_clock(&self) -> &Arc<ProfClock> {
        match self.source() {
            WaitStatusSource::Process(process) => process.prof_clock(),
            WaitStatusSource::Thread(thread) => thread.prof_clock(),
        }
    }

    pub(crate) fn peak_rss_pages(&self) -> usize {
        match self {
            Self::Zombie(process) | Self::Stop(process, _) | Self::Continue(process) => {
                family_peak_rss_pages(process)
            }
            Self::TraceeContinue(_, process)
            | Self::TraceeExit(_, process)
            | Self::TraceeStop(_, process, _) => process.lock_vmar().peak_rss_pages(),
        }
    }

    pub(crate) fn usage_counts(&self) -> UsageCounts {
        match self.source() {
            WaitStatusSource::Process(process) => family_usage_counts(process),
            WaitStatusSource::Thread(thread) => thread.usage.snapshot(),
        }
    }

    fn source(&self) -> WaitStatusSource<'_> {
        match self {
            WaitStatus::Zombie(process)
            | WaitStatus::Stop(process, _)
            | WaitStatus::Continue(process) => WaitStatusSource::Process(process.as_ref()),
            WaitStatus::TraceeContinue(thread, _)
            | WaitStatus::TraceeExit(thread, _)
            | WaitStatus::TraceeStop(thread, _, _) => {
                WaitStatusSource::Thread(thread.as_posix_thread().unwrap())
            }
        }
    }
}

enum WaitStatusSource<'a> {
    Process(&'a Process),
    Thread(&'a PosixThread),
}

/// The result of trying to wait for a child/tracee state change.
enum WaitResult {
    /// A waitable status is found.
    Found(WaitStatus),
    /// At least one target matches, but none is waitable yet.
    MatchedButUnready,
    /// No target matches the wait filter.
    NoMatch,
}

/// Checks tracees for exited or ptrace-stopped threads.
///
/// Unless `WNOTHREAD` is set, tracees attached by any thread in `ctx.process`
/// are waitable by any thread in the same thread group (matching Linux).
fn try_wait_tracees(
    child_filter: &ProcessFilter,
    wait_options: WaitOptions,
    ctx: &Context,
) -> WaitResult {
    if wait_options.contains(WaitOptions::WNOTHREAD) {
        return try_wait_thread_tracees(ctx.posix_thread, child_filter, wait_options, ctx);
    }

    // Check the calling thread first (fast path, no allocation).
    let mut fallback_result =
        match try_wait_thread_tracees(ctx.posix_thread, child_filter, wait_options, ctx) {
            WaitResult::Found(status) => return WaitResult::Found(status),
            other => other,
        };

    // Snapshot sibling tasks and drop the tasks lock before acquiring any `tracees` lock.
    let sibling_tasks: Vec<_> = ctx
        .process
        .tasks()
        .lock()
        .as_slice()
        .iter()
        .cloned()
        .collect();

    for task in sibling_tasks {
        let Some(posix_thread) = task.as_posix_thread() else {
            continue;
        };
        if core::ptr::eq(posix_thread, ctx.posix_thread) {
            continue;
        }
        match try_wait_thread_tracees(posix_thread, child_filter, wait_options, ctx) {
            WaitResult::Found(status) => return WaitResult::Found(status),
            WaitResult::MatchedButUnready => fallback_result = WaitResult::MatchedButUnready,
            WaitResult::NoMatch => {}
        }
    }

    fallback_result
}

fn try_wait_thread_tracees(
    tracer: &PosixThread,
    child_filter: &ProcessFilter,
    wait_options: WaitOptions,
    ctx: &Context,
) -> WaitResult {
    // Lock order: tracer.tracees -> tracee.tracee_status
    let Some(tracees) = tracer.tracees() else {
        return WaitResult::NoMatch;
    };
    let tracees = tracees.lock();

    let mut fallback_result = WaitResult::NoMatch;

    for thread in tracees.values() {
        let tracee = thread.as_posix_thread().unwrap();
        let Some(process) = tracee.weak_process().upgrade() else {
            continue;
        };
        if !wait_filter(
            tracee.tid_in(&process, ctx.process.pid_ns()),
            &process,
            child_filter,
            ctx.process.pid_ns(),
        ) {
            continue;
        }

        let exited = thread.is_exited();
        if exited && !wait_options.contains(WaitOptions::WEXITED) {
            continue;
        }

        // We have found at least one tracee matching `child_filter`.
        fallback_result = WaitResult::MatchedButUnready;

        // Exit/death by signal is reported first to the tracer, then,
        // when the tracer consumes the waitpid(2) result, to the real
        // parent (to the real parent only when the whole multithreaded
        // process exits). If the tracer and the real parent are the same
        // process, the report is sent only once.
        //
        // Reference: <https://man7.org/linux/man-pages/man2/ptrace.2.html>
        if exited {
            // Lock order: tracer.tracees -> tracee_process.tasks
            if Arc::ptr_eq(&process.main_thread(), thread) && !process.status().is_zombie() {
                // Delay reporting `TraceeExit` for a process's main-thread tracee until the
                // process becomes zombie.
                //
                // This avoids a race when the main thread is the last thread to exit and its
                // tracer is also its parent: the thread has called `Thread::exit()` but
                // `ProcessStatus::set_zombie()` has not run yet, so an early wait could
                // report the same exit twice, first as `WaitStatus::TraceeExit` and
                // later as `WaitStatus::Zombie`.
                //
                // Also matches Linux behavior:
                // <https://elixir.bootlin.com/linux/v6.16.5/source/kernel/exit.c#L1486-L1487>.
                continue;
            }

            let thread = thread.clone();
            if !wait_options.contains(WaitOptions::WNOWAIT) {
                cleanup_exited_tracee(&process, &thread, tracees, ctx);
            }
            return WaitResult::Found(WaitStatus::TraceeExit(thread, process));
        }

        // Waiting for ptrace-stops does not require `WaitOptions::WSTOPPED`.
        if let Some(sig_num) = tracee.wait_ptrace_stopped(wait_options) {
            return WaitResult::Found(WaitStatus::TraceeStop(thread.clone(), process, sig_num));
        }
        // Unlike stopped state, continuation has one process-wide wait slot.
        // A tracer explicitly requesting WCONTINUED can consume it before the
        // real parent. Never consume the parent's group-stop slot here.
        let continued_options = wait_options & (WaitOptions::WCONTINUED | WaitOptions::WNOWAIT);
        if matches!(
            process.wait_stopped_or_continued(continued_options),
            Some(StopWaitStatus::Continue)
        ) {
            return WaitResult::Found(WaitStatus::TraceeContinue(thread.clone(), process));
        }
    }

    fallback_result
}

fn cleanup_exited_tracee(
    process: &Arc<Process>,
    thread: &Arc<Thread>,
    mut tracees: MutexGuard<BTreeMap<Tid, Arc<Thread>>>,
    ctx: &Context,
) {
    let tracee = thread.as_posix_thread().unwrap();
    tracees.remove(&tracee.tid());
    tracee.detach_tracer();
    drop(tracees);

    if !process.status().is_zombie() {
        return;
    }
    if !Arc::ptr_eq(&process.main_thread(), thread) {
        return;
    }
    let tracee_parent = process.parent().lock().process().clone();
    let is_our_child = core::ptr::eq(Weak::as_ptr(&tracee_parent), Arc::as_ptr(&ctx.process));
    if !is_our_child {
        recheck_zombie(process);
        return;
    }

    let mut children = ctx.process.children().lock();
    if let Some(children) = children.as_mut()
        && children
            .get(&process.pid())
            .is_some_and(|child| Arc::ptr_eq(child, process))
    {
        reap_zombie_child(process.pid(), children, ctx.process.reaped_children_stats());
    }
}

/// Checks children for zombie or stopped/continued events.
fn try_wait_children(
    child_filter: &ProcessFilter,
    wait_options: WaitOptions,
    ctx: &Context,
) -> WaitResult {
    // Acquire the children lock at first to prevent race conditions.
    // We want to ensure that multiple waiting threads
    // do not return the same waited process status.
    let mut children_lock = ctx.process.children().lock();
    let children_mut = children_lock.as_mut().unwrap();

    let mut fallback_result = WaitResult::NoMatch;

    for child in children_mut.values() {
        if !wait_filter(
            child.pid_in(ctx.process.pid_ns()),
            child,
            child_filter,
            ctx.process.pid_ns(),
        ) {
            continue;
        }

        let zombie = child.status().is_zombie();
        if zombie && !wait_options.contains(WaitOptions::WEXITED) {
            continue;
        }

        // We have found at least one child matching `child_filter`.
        fallback_result = WaitResult::MatchedButUnready;

        if zombie {
            // Exit remains owned by the tracer until it consumes the result.
            // This does not hide a live child's independent group-stop state
            // from its real parent when a different process is the tracer.
            if child.main_thread().as_posix_thread().unwrap().is_traced() {
                continue;
            }
            let child = child.clone();
            if !wait_options.contains(WaitOptions::WNOWAIT) {
                reap_zombie_child(
                    child.pid(),
                    children_mut,
                    ctx.process.reaped_children_stats(),
                );
            }
            return WaitResult::Found(WaitStatus::Zombie(child));
        }

        if !wait_options.intersects(WaitOptions::WSTOPPED | WaitOptions::WCONTINUED) {
            continue;
        }
        let Some(stop_wait_status) = child
            .main_thread()
            .as_posix_thread()
            .unwrap()
            .wait_child_group_status(wait_options, &ctx.process)
        else {
            continue;
        };
        let wait_status = match stop_wait_status {
            StopWaitStatus::Stopped(sig_num) => WaitStatus::Stop(child.clone(), sig_num),
            StopWaitStatus::Continue => WaitStatus::Continue(child.clone()),
        };
        return WaitResult::Found(wait_status);
    }

    fallback_result
}

fn family_peak_rss_pages(process: &Process) -> usize {
    let pages = process.lock_vmar().peak_rss_pages();
    pages.max(process.reaped_children_stats().lock().max_rss_pages)
}

pub(crate) fn family_usage_counts(process: &Process) -> UsageCounts {
    let mut counts = process.tasks().lock().usage_counts();
    counts += process.reaped_children_stats().lock().usage;
    counts
}

/// Once all namespace members have exited, reap the namespace init's children
/// before reporting the init's own death to its parent.
pub(super) fn reap_namespace_orphans(init: &Process) {
    let mut children = init.children().lock();
    let children = children.as_mut().unwrap();
    while let Some((&pid, child)) = children.first_key_value() {
        debug_assert!(child.status().is_zombie());
        reap_zombie_child(pid, children, init.reaped_children_stats());
    }
}

/// Free zombie child with `child_pid`, returns the exit code of child process.
fn reap_zombie_child(
    child_pid: Pid,
    children_lock: &mut BTreeMap<Pid, Arc<Process>>,
    reaped_children_stats: &Mutex<ReapedChildrenStats>,
) -> ExitCode {
    let child_process = unlink_zombie_child(child_pid, children_lock);
    let usage = family_usage_counts(&child_process);
    let peak = family_peak_rss_pages(&child_process);
    let (mut user_time, mut kernel_time) = child_process.reaped_children_stats().lock().get();
    user_time += child_process.prof_clock().user_clock().read_time();
    kernel_time += child_process.prof_clock().kernel_clock().read_time();
    reaped_children_stats
        .lock()
        .add(user_time, kernel_time, usage, peak);

    child_process.status().exit_code()
}

/// Removes a zombie from the process tree. Only an explicit wait charges its
/// statistics to the parent.
fn unlink_zombie_child(
    child_pid: Pid,
    children_lock: &mut BTreeMap<Pid, Arc<Process>>,
) -> Arc<Process> {
    let child_process = children_lock.remove(&child_pid).unwrap();
    assert!(child_process.status().is_zombie());

    let mut pid_table = pid_table::pid_table_mut();

    // Lock order: children of process -> PID table -> tasks of process
    debug_assert_eq!(child_process.tasks().lock().as_slice().len(), 1);
    debug_assert_eq!(
        child_process.tasks().lock().as_slice()[0]
            .as_posix_thread()
            .unwrap()
            .tid(),
        child_pid
    );

    // Lock order: children of process -> PID table
    // -> group of process -> group inner -> session inner

    // Remove the process from the global table
    pid_table.remove_process(child_process.pid());
    child_process.unlink_namespace_pids();

    // Remove the process group and the session from global table, if necessary
    let mut child_group_mut = child_process.process_group.lock();
    child_process.clear_old_group_and_session(&mut child_group_mut, &mut pid_table);

    drop(child_group_mut);
    drop(pid_table);
    child_process
}

/// Publishes the zombie and decides whether it is waitable under the same
/// children lock used by wait and reparenting.
pub(super) fn publish_child_exit(child: &Process) -> Option<Arc<Process>> {
    let parent = with_parent_children(child, |parent, children| {
        child.status().set_zombie();
        auto_reap_if_requested(parent, child, children);
    });
    if parent.is_none() {
        child.status().set_zombie();
    }
    parent
}

/// A zombie can become eligible for automatic reaping when adopted or detached.
pub(in crate::process) fn recheck_zombie(child: &Process) {
    if child.status().is_zombie()
        && let Some(parent) = with_parent_children(child, |parent, children| {
            auto_reap_if_requested(parent, child, children);
        })
    {
        parent.children_wait_queue().wake_all();
    }
}

fn with_parent_children(
    child: &Process,
    act: impl FnOnce(&Process, &mut BTreeMap<Pid, Arc<Process>>),
) -> Option<Arc<Process>> {
    loop {
        let parent = child.parent().lock().process().upgrade()?;
        let mut children = parent.children().lock();
        if let Some(children) = children.as_mut()
            && children
                .get(&child.pid())
                .is_some_and(|member| core::ptr::eq(Arc::as_ptr(member), child))
        {
            act(&parent, children);
            return Some(parent.clone());
        }
        // Reparenting changes both the map and the child's parent while holding
        // the map lock. A child absent from its current parent's map was reaped.
        if Weak::ptr_eq(child.parent().lock().process(), &Arc::downgrade(&parent)) {
            return None;
        }
    }
}

fn auto_reap_if_requested(
    parent: &Process,
    child: &Process,
    children: &mut BTreeMap<Pid, Arc<Process>>,
) {
    if child.exit_signal() != Some(SIGCHLD) {
        return;
    }
    let action = parent.sig_dispositions().lock().lock().get(SIGCHLD);
    if action.auto_reaps_children() && !child.main_thread().as_posix_thread().unwrap().is_traced() {
        unlink_zombie_child(child.pid(), children);
    }
}

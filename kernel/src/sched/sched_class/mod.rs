// SPDX-License-Identifier: MPL-2.0

//! Completely Fair Scheduler (CFS).

#![warn(unused)]

use alloc::{boxed::Box, sync::Arc};
use core::{
    cell::Cell,
    fmt,
    ops::Bound,
    sync::atomic::{AtomicBool, Ordering},
};

use ostd::{
    arch::read_tsc as sched_clock,
    cpu::{CpuId, CpuSet, PinCurrentCpu, all_cpus},
    cpu_local,
    irq::{DisabledLocalIrqGuard, disable_local},
    sync::{LocalIrqDisabled, SpinLock},
    task::{
        AtomicCpuId, Task,
        scheduler::{
            EnqueueFlags, LocalRunQueue, Scheduler, UpdateFlags, enable_preemption_on_cpu,
            info::CommonSchedInfo, inject_scheduler,
        },
    },
    util::id_set::Id,
};

use super::{
    nice::Nice,
    stats::{SchedulerStats, set_stats_from_scheduler},
};
use crate::thread::{AsThread, Thread};

mod policy;
mod sched_info;
mod time;

mod fair;
mod idle;
mod real_time;
mod stop;

pub use self::{
    policy::{LinuxSchedPolicy, SchedPolicy},
    real_time::{RealTimePolicy, RealTimePriority},
};
use self::{
    policy::{SchedPolicyKind, SchedPolicyState},
    sched_info::SchedInfo,
};

type SchedEntity = (Arc<Task>, Arc<Thread>);

cpu_local! {
    /// Timestamp sampled during the scheduler's `update_current` / `try_pick_next`
    /// critical section immediately preceding a context switch on this CPU.
    /// Consumed and cleared unconditionally by `post_schedule_handler` so
    /// `pre_schedule_handler` and `post_schedule_handler` avoid two redundant
    /// M-mode OpenSBI `rdtime` traps on RISC-V.
    static LAST_SCHED_TSC: Cell<Option<u64>> = Cell::new(None);
}

#[inline]
pub fn peek_last_sched_tsc(guard: &DisabledLocalIrqGuard) -> Option<u64> {
    LAST_SCHED_TSC.get_with(guard).get()
}

#[inline]
pub fn take_last_sched_tsc(guard: &DisabledLocalIrqGuard) -> Option<u64> {
    LAST_SCHED_TSC.get_with(guard).take()
}

pub fn init() {
    let scheduler = Box::leak(Box::new(ClassScheduler::new()));

    // Inject the scheduler into the ostd for actual scheduling work.
    inject_scheduler(scheduler);

    // Set the scheduler into the system for statistics.
    // We set this after injecting the scheduler into ostd,
    // so that the loadavg statistics are updated after the scheduler is used.
    set_stats_from_scheduler(scheduler);
}

pub fn init_on_each_cpu() {
    enable_preemption_on_cpu();
}

/// Represents the middle layer between scheduling classes and generic scheduler
/// traits. It consists of all the sets of run queues for CPU cores. Other global
/// information may also be stored here.
pub struct ClassScheduler {
    /// The per-CPU runqueues.
    ///
    /// We use the `LocalIrqDisabled` marker for this spinlock to ensure local IRQs are always disabled,
    /// preventing potential deadlocks due to the fact that
    /// the runqueues may be accessed in both the task and interrupt context (L1 and L2).
    rqs: Box<[SpinLock<PerCpuClassRqSet, LocalIrqDisabled>]>,
    last_chosen_cpu: AtomicCpuId,
}

/// Represents the run queue for each CPU core. It stores a list of run queues for
/// scheduling classes in its corresponding CPU core. The current task of this CPU
/// core is also stored in this structure.
struct PerCpuClassRqSet {
    stop: stop::StopClassRq,
    real_time: real_time::RealTimeClassRq,
    fair: fair::FairClassRq,
    idle: idle::IdleClassRq,
    current: Option<(SchedEntity, CurrentRuntime)>,
    cached_now: Option<u64>,
}

/// Stores the runtime information of the current task.
///
/// This is used to calculate the time slice of the current task.
///
/// This struct is independent of the current `Arc<Task>` instead encapsulating the
/// task, because the scheduling class implementations use `CurrentRuntime` and
/// `SchedAttr` only.
struct CurrentRuntime {
    start: u64,
    delta: u64,
    period_delta: u64,
}

impl CurrentRuntime {
    fn new_at(now: u64) -> Self {
        CurrentRuntime {
            start: now,
            delta: 0,
            period_delta: 0,
        }
    }

    fn update_at(&mut self, now: u64) {
        self.delta = now.saturating_sub(core::mem::replace(&mut self.start, now));
        self.period_delta += self.delta;
    }
}

/// The run queue for scheduling classes (the main trait). Scheduling classes
/// should implement this trait to function as expected.
trait SchedClassRq: Send + fmt::Debug {
    /// Enqueues a task into the run queue.
    fn enqueue(&mut self, task: Arc<Task>, flags: Option<EnqueueFlags>);

    /// Returns the number of threads in the run queue.
    fn len(&self) -> usize;

    /// Checks if the run queue is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Picks the next task for running.
    fn pick_next(&mut self) -> Option<Arc<Task>>;

    /// Update the information of the current task.
    ///
    /// The return value of this method indicates whether there is another task
    /// **in this run queue** to replace the current one.
    fn update_current(&mut self, rt: &CurrentRuntime, attr: &SchedAttr, flags: UpdateFlags)
    -> bool;
}

/// The scheduling attribute for a thread.
///
/// This is used to store the scheduling policy and runtime parameters for each
/// scheduling class.
#[derive(Debug)]
pub struct SchedAttr {
    policy: SchedPolicyState,
    nice: crate::sched::AtomicNice,
    last_cpu: AtomicCpuId,
    sched_info: SchedInfo,
    real_time: real_time::RealTimeAttr,
    fair: fair::FairAttr,
    reset_on_fork: AtomicBool,
}

impl SchedAttr {
    /// Constructs a new `SchedAttr` with the given scheduling policy.
    pub fn new(policy: SchedPolicy) -> Self {
        let nice = match policy {
            SchedPolicy::Fair(nice) | SchedPolicy::Batch(nice) => nice,
            _ => Nice::default(),
        };
        Self {
            policy: SchedPolicyState::new(policy),
            nice: crate::sched::AtomicNice::new(nice),
            last_cpu: AtomicCpuId::default(),
            sched_info: SchedInfo::new(),
            real_time: {
                let (prio, policy) = match policy {
                    SchedPolicy::RealTime { rt_prio, rt_policy } => (rt_prio.get(), rt_policy),
                    _ => (RealTimePriority::MAX.get(), Default::default()),
                };
                real_time::RealTimeAttr::new(prio, policy)
            },
            fair: fair::FairAttr::new(nice),
            reset_on_fork: AtomicBool::new(false),
        }
    }

    /// Retrieves the current scheduling policy of the thread.
    pub fn policy(&self) -> SchedPolicy {
        self.policy.get()
    }

    /// Returns this thread's nice value, including outside the fair class.
    pub fn nice(&self) -> Nice {
        self.nice.load(Ordering::Relaxed)
    }

    pub(crate) fn set_nice<E>(
        &self,
        nice: Nice,
        check: impl FnOnce(Nice) -> Result<(), E>,
    ) -> Result<(), E> {
        self.policy.modify(|policy| {
            check(self.nice())?;
            self.nice.store(nice, Ordering::Relaxed);
            if let SchedPolicy::Fair(current) | SchedPolicy::Batch(current) = policy {
                *current = nice;
                self.fair.update(nice);
            }
            Ok(())
        })
    }

    /// Sets whether the thread's scheduling policy is reset on `fork`.
    ///
    /// This corresponds to Linux's `SCHED_RESET_ON_FORK` flag.
    pub fn set_reset_on_fork(&self, reset: bool) {
        self.reset_on_fork.store(reset, Ordering::Relaxed);
    }

    /// Returns whether the thread's scheduling policy is reset on `fork`.
    pub fn reset_on_fork(&self) -> bool {
        self.reset_on_fork.load(Ordering::Relaxed)
    }

    /// Returns the scheduling policy and nice value for a newly cloned task.
    pub(crate) fn fork_child_policy(&self) -> (SchedPolicy, Nice) {
        self.policy.modify(|policy| {
            let nice = self.nice();
            if !self.reset_on_fork() {
                return (*policy, nice);
            }
            let nice = nice.max(Nice::default());
            let policy = match *policy {
                SchedPolicy::Fair(_) => SchedPolicy::Fair(nice),
                SchedPolicy::Batch(_) => SchedPolicy::Batch(nice),
                SchedPolicy::Deadline { .. } | SchedPolicy::RealTime { .. } => {
                    SchedPolicy::Fair(nice)
                }
                policy => policy,
            };
            (policy, nice)
        })
    }

    fn policy_kind(&self) -> SchedPolicyKind {
        self.policy.kind()
    }

    /// Updates the scheduling policy of the thread.
    ///
    /// Specifically for real-time policies, if the new policy doesn't
    /// specify a base slice factor for RR, the old one will be kept.
    pub fn set_policy(&self, policy: SchedPolicy) {
        self.policy.set(policy, |policy| match policy {
            SchedPolicy::RealTime { rt_prio, rt_policy } => {
                self.real_time.update(rt_prio.get(), rt_policy);
            }
            SchedPolicy::Fair(nice) | SchedPolicy::Batch(nice) => {
                self.nice.store(nice, Ordering::Relaxed);
                self.fair.update(nice);
            }
            _ => {}
        });
    }

    pub fn last_cpu(&self) -> Option<CpuId> {
        self.last_cpu.get()
    }

    fn set_last_cpu(&self, cpu_id: CpuId) {
        self.last_cpu.set_anyway(cpu_id);
    }

    pub(crate) fn sched_info(&self) -> &SchedInfo {
        &self.sched_info
    }
}

impl Scheduler for ClassScheduler {
    fn enqueue(&self, task: Arc<Task>, flags: EnqueueFlags) -> Option<CpuId> {
        let thread = task.as_thread()?.clone();

        let (still_in_rq, cpu) = {
            let selected_cpu_id = self.select_cpu_with_flags(&thread, flags);

            if let Err(task_cpu_id) = task.cpu().set_if_is_none(selected_cpu_id) {
                debug_assert!(flags != EnqueueFlags::Spawn);
                (true, task_cpu_id)
            } else {
                (false, selected_cpu_id)
            }
        };

        let mut rq = self.rqs[cpu.as_usize()].lock();

        // Note: call set_if_is_none again to prevent a race condition.
        if still_in_rq && task.cpu().set_if_is_none(cpu).is_err() {
            return None;
        }

        // Preempt if the new task has a higher priority.
        let should_preempt = rq
            .current
            .as_ref()
            .is_none_or(|((_, rq_current_thread), _)| {
                thread
                    .sched_attr()
                    .policy()
                    .outranks(&rq_current_thread.sched_attr().policy())
            });

        thread.sched_attr().set_last_cpu(cpu);
        let wake_preempt = rq.enqueue_entity((task, thread), Some(flags));

        (should_preempt || wake_preempt).then_some(cpu)
    }

    fn mut_local_rq_with(&self, f: &mut dyn FnMut(&mut dyn LocalRunQueue)) {
        let guard = disable_local();
        let mut lock = self.rqs[guard.current_cpu().as_usize()].lock();
        f(&mut *lock)
    }

    fn local_rq_with(&self, f: &mut dyn FnMut(&dyn LocalRunQueue)) {
        let guard = disable_local();
        f(&*self.rqs[guard.current_cpu().as_usize()].lock())
    }
}

impl ClassScheduler {
    pub fn new() -> Self {
        let class_rq = |cpu| {
            SpinLock::new(PerCpuClassRqSet {
                stop: stop::StopClassRq::new(),
                real_time: real_time::RealTimeClassRq::new(cpu),
                fair: fair::FairClassRq::new(cpu),
                idle: idle::IdleClassRq::new(),
                current: None,
                cached_now: None,
            })
        };
        ClassScheduler {
            rqs: all_cpus().map(class_rq).collect(),
            last_chosen_cpu: AtomicCpuId::default(),
        }
    }

    // TODO: Implement a better algorithm and replace the current naive implementation.
    #[cfg(ktest)]
    fn select_cpu(&self, thread: &Thread) -> CpuId {
        self.select_cpu_with_flags(thread, EnqueueFlags::Wake)
    }

    fn select_cpu_with_flags(&self, thread: &Thread, flags: EnqueueFlags) -> CpuId {
        let affinity = thread.atomic_cpu_affinity().load(Ordering::Relaxed);
        let guard = disable_local();

        // Wake-affine synchronous IPC handoff (matching Linux `WF_SYNC` for pipes,
        // `AF_UNIX`, and epoll notifications triggered by them): when the waker's
        // CPU has no other queued runnable tasks (`queue_len == 0`) and is allowed
        // by affinity, wake the peer directly onto the waker's CPU to avoid cross-CPU
        // SBI IPIs, idle-task context switches, and ring-buffer cache-line bouncing.
        if flags == EnqueueFlags::WakeSync {
            let this_cpu = guard.current_cpu();
            if affinity.contains(this_cpu)
                && self.rqs[this_cpu.as_usize()].lock().load_stats().queue_len == 0
            {
                return this_cpu;
            }
        }

        let last_cpu = thread
            .sched_attr()
            .last_cpu()
            .filter(|cpu| affinity.contains(*cpu));

        if let Some(last_cpu) = last_cpu {
            // Probe one rotating alternative on each wake instead of scanning every CPU in this
            // hot path. A tie stays on the previous CPU to retain cache locality.
            let probe_after = self.last_chosen_cpu.get().unwrap_or(last_cpu);
            let candidate = Self::cycle_after(probe_after, &affinity).next().unwrap();
            self.last_chosen_cpu.set_anyway(candidate);
            if candidate == last_cpu {
                return last_cpu;
            }

            let last_load = self.rqs[last_cpu.as_usize()]
                .lock()
                .load_stats()
                .runnable_load();
            let candidate_load = self.rqs[candidate.as_usize()]
                .lock()
                .load_stats()
                .runnable_load();
            return if candidate_load < last_load {
                candidate
            } else {
                last_cpu
            };
        }

        let mut selected = guard.current_cpu();
        let mut minimum_load = u32::MAX;

        // Set `selected` as `candidate` if the candidate's load is smaller.
        //
        // Count the currently running task too: a CPU running one task has
        // `queue_len == 0`, exactly like an idle CPU, so comparing only the
        // queue length stacks new tasks on busy CPUs and leaves harts idle
        // (four CPU-bound processes were observed to occupy three harts).
        let test_candidate = |candidate: CpuId| {
            let load = self.rqs[candidate.as_usize()]
                .lock()
                .load_stats()
                .runnable_load();
            if load < minimum_load {
                minimum_load = load;
                selected = candidate;
            }
        };

        match self.last_chosen_cpu.get() {
            Some(cpu) => {
                // Perform a round-robin selection starting after the last chosen CPU.
                //
                // It still checks every CPU in the affinity set to find the one with the
                // minimum load, but avoids selecting the same CPU again in case of a tie.
                Self::cycle_after(cpu, &affinity).for_each(test_candidate)
            }
            None => affinity.iter().for_each(test_candidate),
        }

        self.last_chosen_cpu.set_anyway(selected);
        selected
    }

    /// Returns a cycling iterator over the CPUs in the [`CpuSet`], starting *after*
    /// the given [`CpuId`].
    ///
    /// The iteration order is ascending up to the wrapping point, after which it
    /// continues from the first CPU in the set in ascending order again.
    ///
    /// If the given [`CpuId`] is in the set, it will be the last element yielded.
    fn cycle_after(cpu: CpuId, cpu_set: &CpuSet) -> impl Iterator<Item = CpuId> + '_ {
        cpu_set
            .iter_in((Bound::Excluded(cpu), Bound::Unbounded))
            .chain(cpu_set.iter_in(..=cpu))
    }
}

impl PerCpuClassRqSet {
    fn pick_next_entity(&mut self) -> Option<SchedEntity> {
        (self.stop.pick_next())
            .or_else(|| self.real_time.pick_next())
            .or_else(|| self.fair.pick_next())
            .or_else(|| self.idle.pick_next())
            .and_then(|task| {
                let thread = task.as_thread()?.clone();
                Some((task, thread))
            })
    }

    fn enqueue_entity(&mut self, (task, thread): SchedEntity, flags: Option<EnqueueFlags>) -> bool {
        self.enqueue_entity_at((task, thread), flags, sched_clock())
    }

    /// Enqueues an entity and reports whether it should preempt the current task.
    ///
    /// A fair entity whose vruntime is smaller than the current fair task's
    /// would be picked before it, so it must not wait for the current task to
    /// exhaust its whole time slice. This is the wakeup preemption rule; without
    /// it a thread woken on a busy CPU waits up to one scheduling period
    /// (hundreds of milliseconds were measured for `fork`+`wait`).
    fn enqueue_entity_at(
        &mut self,
        (task, thread): SchedEntity,
        flags: Option<EnqueueFlags>,
        now: u64,
    ) -> bool {
        thread.sched_attr().sched_info().enqueue_at(now);

        let current_fair_vruntime = self.current.as_ref().and_then(|((_, current), _)| {
            (current.sched_attr().policy_kind() == SchedPolicyKind::Fair)
                .then(|| current.sched_attr().fair.vruntime())
        });
        let new_is_fair = thread.sched_attr().policy_kind() == SchedPolicyKind::Fair;

        match thread.sched_attr().policy_kind() {
            SchedPolicyKind::Stop => self.stop.enqueue(task, flags),
            SchedPolicyKind::RealTime => self.real_time.enqueue(task, flags),
            SchedPolicyKind::Fair => self.fair.enqueue(task, flags),
            SchedPolicyKind::Idle => self.idle.enqueue(task, flags),
        }

        flags.is_some()
            && new_is_fair
            && current_fair_vruntime.is_some_and(|current| self.fair.has_entity_below(current))
    }

    fn try_pick_next_at(&mut self, now: u64) -> Option<&Arc<Task>> {
        self.pick_next_entity().and_then(|next| {
            // A task appears at most once in this runqueue, so `next` cannot
            // also be the current task.
            next.1.sched_attr().sched_info().dispatch_at(now);
            if let Some((old, _)) = self.current.replace((next, CurrentRuntime::new_at(now))) {
                self.enqueue_entity_at(old, None, now);
            }
            self.current.as_ref().map(|((task, _), _)| task)
        })
    }

    fn load_stats(&self) -> PerCpuLoadStats {
        let queue_len = (self.stop.len() + self.real_time.len() + self.fair.len()) as u32;
        let is_idle = match &self.current {
            Some(((_, thread), _)) => thread.sched_attr().policy_kind() == SchedPolicyKind::Idle,
            None => true,
        };
        PerCpuLoadStats { queue_len, is_idle }
    }
}

impl LocalRunQueue for PerCpuClassRqSet {
    fn current(&self) -> Option<&Arc<Task>> {
        self.current.as_ref().map(|((task, _), _)| task)
    }

    fn try_pick_next(&mut self) -> Option<&Arc<Task>> {
        let now = self.cached_now.take().unwrap_or_else(sched_clock);
        let picked = self.try_pick_next_at(now);
        if picked.is_some() {
            let guard = disable_local();
            LAST_SCHED_TSC.get_with(&guard).set(Some(now));
        }
        picked
    }

    fn update_current(&mut self, flags: UpdateFlags) -> bool {
        let (should_preempt, mut lookahead) = if let Some(((_, cur), rt)) = &mut self.current {
            let attr = cur.sched_attr();
            let kind = attr.policy_kind();
            if kind == SchedPolicyKind::Idle {
                self.cached_now = None;
                (self.idle.update_current(rt, attr, flags), 3)
            } else {
                let now = sched_clock();
                rt.update_at(now);
                self.cached_now =
                    matches!(flags, UpdateFlags::Wait | UpdateFlags::Yield | UpdateFlags::Exit)
                        .then_some(now);
                match kind {
                    SchedPolicyKind::Stop => (self.stop.update_current(rt, attr, flags), 0),
                    SchedPolicyKind::RealTime => {
                        (self.real_time.update_current(rt, attr, flags), 1)
                    }
                    SchedPolicyKind::Fair => (self.fair.update_current(rt, attr, flags), 2),
                    SchedPolicyKind::Idle => unreachable!(),
                }
            }
        } else {
            self.cached_now = None;
            (false, 4)
        };

        if matches!(flags, UpdateFlags::Wait | UpdateFlags::Exit) {
            lookahead = 4;
        }

        should_preempt
            || (lookahead >= 1 && !self.stop.is_empty())
            || (lookahead >= 2 && !self.real_time.is_empty())
            || (lookahead >= 3 && !self.fair.is_empty())
            || (lookahead >= 4 && !self.idle.is_empty())
    }

    fn dequeue_current(&mut self) -> Option<Arc<Task>> {
        self.current.take().map(|((cur_task, _), _)| {
            cur_task.schedule_info().cpu.set_to_none();
            cur_task
        })
    }
}

/// Holds per-CPU load information.
struct PerCpuLoadStats {
    /// The length of the run queue (excluding the idle task).
    queue_len: u32,
    /// If the CPU is currently idle.
    ///
    /// A CPU is said to be idle when it is running the idle task, or it is not
    /// running any task at all. The latter case is very unlikely to happen
    /// (almost a bug if it happens) as the idle task should always be runnable.
    is_idle: bool,
}

impl PerCpuLoadStats {
    fn runnable_load(&self) -> u32 {
        self.queue_len.saturating_add(u32::from(!self.is_idle))
    }
}

impl SchedulerStats for ClassScheduler {
    fn nr_queued_and_running(&self) -> (u32, u32) {
        self.rqs.iter().fold((0, 0), |(queued, running), rq| {
            let PerCpuLoadStats { queue_len, is_idle } = rq.lock().load_stats();
            (queued + queue_len, running + u32::from(!is_idle))
        })
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;
    use crate::thread::kernel_thread::ThreadOptions;

    #[ktest]
    fn sched_class() {
        fixed_ticks_account_dispatch_and_requeue();
        duplicate_wake_preserves_queued_timestamp();
    }

    fn fixed_ticks_account_dispatch_and_requeue() {
        let scheduler = ClassScheduler::new();
        let higher = ThreadOptions::new(|| {})
            .sched_policy(SchedPolicy::Stop)
            .build();
        let peer = ThreadOptions::new(|| {}).build();
        let entity = |task: &Arc<Task>| (task.clone(), task.as_thread().unwrap().clone());
        let mut rq = scheduler.rqs[CpuId::bsp().as_usize()].lock();

        rq.enqueue_entity_at(entity(&higher), None, 10);
        rq.enqueue_entity_at(entity(&peer), None, 20);
        assert!(Arc::ptr_eq(rq.try_pick_next_at(50).unwrap(), &higher));
        assert_eq!(
            higher
                .as_thread()
                .unwrap()
                .sched_attr()
                .sched_info()
                .snapshot_at_frequency(1_000_000_000),
            Some(sched_info::Snapshot {
                run_delay_ns: 40,
                dispatches: 1,
            })
        );

        assert!(Arc::ptr_eq(rq.try_pick_next_at(70).unwrap(), &peer));
        assert_eq!(
            peer.as_thread()
                .unwrap()
                .sched_attr()
                .sched_info()
                .snapshot_at_frequency(1_000_000_000),
            Some(sched_info::Snapshot {
                run_delay_ns: 50,
                dispatches: 1,
            })
        );
        assert!(
            higher
                .as_thread()
                .unwrap()
                .sched_attr()
                .sched_info()
                .is_queued()
        );
        assert_eq!(
            higher
                .as_thread()
                .unwrap()
                .sched_attr()
                .sched_info()
                .queued_at(),
            70
        );
    }

    fn duplicate_wake_preserves_queued_timestamp() {
        let scheduler = ClassScheduler::new();
        let task = ThreadOptions::new(|| {}).build();

        let _ = scheduler.enqueue(task.clone(), EnqueueFlags::Wake);
        let thread = task.as_thread().unwrap().clone();
        let info = thread.sched_attr().sched_info();
        let first_queued_at = info.queued_at();
        while sched_clock() == first_queued_at {
            core::hint::spin_loop();
        }
        assert_eq!(scheduler.enqueue(task, EnqueueFlags::Wake), None);
        assert_eq!(info.queued_at(), first_queued_at);
    }

    #[ktest]
    fn wake_prefers_less_loaded_allowed_cpu() {
        let mut cpus = all_cpus();
        let overloaded_cpu = cpus.next().unwrap();
        if cpus.next().is_none() {
            return;
        }

        let scheduler = ClassScheduler::new();
        let peer = ThreadOptions::new(|| {}).build();
        let peer_thread = peer.as_thread().unwrap().clone();
        scheduler.rqs[overloaded_cpu.as_usize()]
            .lock()
            .enqueue_entity((peer, peer_thread), None);

        let waking = ThreadOptions::new(|| {}).build();
        let waking_thread = waking.as_thread().unwrap();
        waking_thread.sched_attr().set_last_cpu(overloaded_cpu);

        assert_ne!(scheduler.select_cpu(waking_thread), overloaded_cpu);
    }

    #[ktest]
    fn wake_preserves_last_cpu_when_load_is_equal() {
        let scheduler = ClassScheduler::new();
        let waking = ThreadOptions::new(|| {}).build();
        let waking_thread = waking.as_thread().unwrap();
        let last_cpu = all_cpus().next().unwrap();
        waking_thread.sched_attr().set_last_cpu(last_cpu);

        assert_eq!(scheduler.select_cpu(waking_thread), last_cpu);
    }

    #[ktest]
    fn fair_yield_preserves_class_priority() {
        // This scheduler is not injected; none of these tasks is spawned.
        let scheduler = ClassScheduler::new();
        let first = ThreadOptions::new(|| {}).build();
        let peer = ThreadOptions::new(|| {}).build();
        let higher = ThreadOptions::new(|| {})
            .sched_policy(SchedPolicy::Stop)
            .build();
        let entity = |task: &Arc<Task>| (task.clone(), task.as_thread().unwrap().clone());
        let mut rq = scheduler.rqs[CpuId::bsp().as_usize()].lock();

        rq.enqueue_entity(entity(&first), None);
        assert!(Arc::ptr_eq(rq.try_pick_next().unwrap(), &first));
        rq.enqueue_entity(entity(&peer), None);
        assert!(rq.update_current(UpdateFlags::Yield));
        assert!(Arc::ptr_eq(rq.try_pick_next().unwrap(), &peer));
        assert_eq!(rq.fair.len(), 1);
        assert!(Arc::ptr_eq(rq.current().unwrap(), &peer));

        // A same-class peer must not displace a queued higher-priority task.
        rq.enqueue_entity(entity(&higher), None);
        assert!(rq.update_current(UpdateFlags::Yield));
        assert!(Arc::ptr_eq(rq.try_pick_next().unwrap(), &higher));
        assert_eq!(rq.fair.len(), 2);
        assert!(rq.stop.is_empty());

        // The previous tasks each remain queued exactly once.
        let a = rq.fair.pick_next().unwrap();
        let b = rq.fair.pick_next().unwrap();
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(Arc::ptr_eq(&a, &first) || Arc::ptr_eq(&a, &peer));
        assert!(Arc::ptr_eq(&b, &first) || Arc::ptr_eq(&b, &peer));
        assert!(rq.fair.is_empty());
    }
}

impl Default for ClassScheduler {
    fn default() -> Self {
        Self::new()
    }
}

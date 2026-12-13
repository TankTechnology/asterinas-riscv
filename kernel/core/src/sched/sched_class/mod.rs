// SPDX-License-Identifier: MPL-2.0

//! Completely Fair Scheduler (CFS).

#![warn(unused)]

use alloc::{boxed::Box, sync::Arc};
use core::{fmt, ops::Bound, sync::atomic::Ordering};

use ostd::{
    arch::read_tsc as sched_clock,
    cpu::{CpuId, CpuSet, PinCurrentCpu, all_cpus},
    irq::disable_local,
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

use self::policy::{SchedPolicyKind, SchedPolicyState};
pub(crate) use self::{
    policy::{LinuxSchedPolicy, SchedPolicy},
    real_time::{RealTimePolicy, RealTimePriority},
};

type SchedEntity = (Arc<Task>, Arc<Thread>);

pub(crate) fn init() {
    let scheduler = Box::leak(Box::new(ClassScheduler::new()));

    // Inject the scheduler into the ostd for actual scheduling work.
    inject_scheduler(scheduler);

    // Set the scheduler into the system for statistics.
    // We set this after injecting the scheduler into ostd,
    // so that the loadavg statistics are updated after the scheduler is used.
    set_stats_from_scheduler(scheduler);
}

pub(crate) fn init_on_each_cpu() {
    enable_preemption_on_cpu();
}

/// Represents the middle layer between scheduling classes and generic scheduler
/// traits. It consists of all the sets of run queues for CPU cores. Other global
/// information may also be stored here.
pub(crate) struct ClassScheduler {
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
    fair: fair::FairGroupRq,
    current_fair_group: Option<usize>,
    idle: idle::IdleClassRq,
    current: Option<(SchedEntity, CurrentRuntime)>,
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
        self.delta = now - core::mem::replace(&mut self.start, now);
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
pub(crate) struct SchedAttr {
    policy: SchedPolicyState,
    nice: crate::sched::AtomicNice,
    sched_info: sched_info::SchedInfo,
    last_cpu: AtomicCpuId,
    real_time: real_time::RealTimeAttr,
    fair: fair::FairAttr,
}

impl SchedAttr {
    /// Constructs a new `SchedAttr` with the given scheduling policy.
    pub(crate) fn new(policy: SchedPolicy, saved_nice: Nice) -> Self {
        Self {
            policy: SchedPolicyState::new(policy),
            nice: crate::sched::AtomicNice::new(match policy {
                SchedPolicy::Fair(nice) | SchedPolicy::Batch(nice) => nice,
                _ => saved_nice,
            }),
            sched_info: sched_info::SchedInfo::new(),
            last_cpu: AtomicCpuId::default(),
            real_time: {
                let (prio, policy) = match policy {
                    SchedPolicy::RealTime { rt_prio, rt_policy } => (rt_prio.get(), rt_policy),
                    _ => (RealTimePriority::MAX.get(), Default::default()),
                };
                real_time::RealTimeAttr::new(prio, policy)
            },
            fair: fair::FairAttr::new(match policy {
                SchedPolicy::Fair(nice) | SchedPolicy::Batch(nice) => nice,
                _ => Nice::default(),
            }),
        }
    }

    /// Retrieves the current scheduling policy of the thread.
    pub(crate) fn policy(&self) -> SchedPolicy {
        self.policy.read(|policy, _| policy)
    }

    pub(crate) fn policy_and_reset(&self) -> (SchedPolicy, bool) {
        self.policy.read(|policy, reset| (policy, reset))
    }

    /// Snapshot the policy and saved nice value before publishing a new task.
    /// The reset flag itself is never passed on to the child.
    pub(crate) fn fork_child_policy(&self) -> (SchedPolicy, Nice) {
        self.policy.read(|policy, reset| {
            let nice = self.nice();
            if !reset {
                return (policy, nice);
            }
            match policy {
                SchedPolicy::RealTime { .. } => (SchedPolicy::default(), Nice::default()),
                SchedPolicy::Fair(_) => {
                    let nice = nice.max(Nice::default());
                    (SchedPolicy::Fair(nice), nice)
                }
                SchedPolicy::Batch(_) => {
                    let nice = nice.max(Nice::default());
                    (SchedPolicy::Batch(nice), nice)
                }
                _ => (policy, nice),
            }
        })
    }

    fn policy_kind(&self) -> SchedPolicyKind {
        self.policy.kind()
    }

    /// Retained across transitions out of fair scheduling.
    pub(crate) fn nice(&self) -> Nice {
        self.nice.load(Ordering::Relaxed)
    }

    pub(crate) fn set_nice<E>(
        &self,
        nice: Nice,
        check: impl FnOnce(Nice) -> Result<(), E>,
    ) -> Result<(), E> {
        self.update_policy(|policy, _| {
            check(self.nice())?;
            if let SchedPolicy::Fair(current) | SchedPolicy::Batch(current) = policy {
                *current = nice;
            } else {
                self.nice.store(nice, Ordering::Relaxed);
            }
            Ok(())
        })
    }

    /// Check against the current policy and publish only a successful update.
    pub(crate) fn update_policy<E>(
        &self,
        change: impl FnOnce(&mut SchedPolicy, &mut bool) -> Result<(), E>,
    ) -> Result<(), E> {
        self.policy.update(change, |policy| match policy {
            SchedPolicy::RealTime { rt_prio, rt_policy } => {
                self.real_time.update(rt_prio.get(), rt_policy);
            }
            SchedPolicy::Fair(nice) | SchedPolicy::Batch(nice) => {
                self.nice.store(nice, Ordering::Relaxed);
                self.fair.update(nice);
            }
            _ => {}
        })
    }

    pub(crate) fn sched_info(&self) -> &sched_info::SchedInfo {
        &self.sched_info
    }

    pub(crate) fn last_cpu(&self) -> Option<CpuId> {
        self.last_cpu.get()
    }

    fn set_last_cpu(&self, cpu_id: CpuId) {
        self.last_cpu.set_anyway(cpu_id);
    }
}

impl Scheduler for ClassScheduler {
    fn enqueue(&self, task: Arc<Task>, flags: EnqueueFlags) -> Option<CpuId> {
        let thread = task.as_thread()?.clone();

        let (still_in_rq, cpu) = {
            let selected_cpu_id = self.select_cpu(&thread, flags);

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
                let new = thread.sched_attr().policy();
                let current = rq_current_thread.sched_attr().policy();
                // Batch tasks get fair CPU time but do not preempt other
                // fair tasks on wakeup.
                match (new, current) {
                    (SchedPolicy::Batch(_), SchedPolicy::Fair(_) | SchedPolicy::Batch(_)) => false,
                    (SchedPolicy::Fair(a), SchedPolicy::Batch(b)) => a < b,
                    _ => new < current,
                }
            });

        thread.sched_attr().set_last_cpu(cpu);
        use crate::trace::events::sched::{SCHED_WAKEUP, trace_wakeup};
        let target = (flags == EnqueueFlags::Wake && SCHED_WAKEUP.enabled())
            .then(|| crate::thread::task_ids(&task));
        let waiting = rq.load_stats().queue_len != 0;
        let wake_preempt = rq.enqueue_entity((task, thread), Some(flags), sched_clock());
        let now_waiting = rq.load_stats().queue_len != 0;
        if waiting != now_waiting {
            crate::pressure::cpu_queue_changed(cpu.as_usize(), now_waiting);
        }
        if let Some(target) = target {
            // Capture enqueue before the receiver can run, but emit outside the lock.
            let timestamp = aster_time::read_monotonic_time();
            drop(rq);
            trace_wakeup(target, timestamp);
        }

        (should_preempt || wake_preempt).then_some(cpu)
    }

    fn mut_local_rq_with(&self, f: &mut dyn FnMut(&mut dyn LocalRunQueue)) {
        let guard = disable_local();
        let cpu = guard.current_cpu().as_usize();
        let mut lock = self.rqs[cpu].lock();
        let waiting = lock.load_stats().queue_len != 0;
        f(&mut *lock);
        let now_waiting = lock.load_stats().queue_len != 0;
        if waiting != now_waiting {
            crate::pressure::cpu_queue_changed(cpu, now_waiting);
        }
    }

    fn local_rq_with(&self, f: &mut dyn FnMut(&dyn LocalRunQueue)) {
        let guard = disable_local();
        f(&*self.rqs[guard.current_cpu().as_usize()].lock())
    }
}

impl ClassScheduler {
    pub(crate) fn new() -> Self {
        let class_rq = |cpu| {
            SpinLock::new(PerCpuClassRqSet {
                stop: stop::StopClassRq::new(),
                real_time: real_time::RealTimeClassRq::new(cpu),
                fair: fair::FairGroupRq::new(cpu),
                current_fair_group: None,
                idle: idle::IdleClassRq::new(),
                current: None,
            })
        };
        ClassScheduler {
            rqs: all_cpus().map(class_rq).collect(),
            last_chosen_cpu: AtomicCpuId::default(),
        }
    }

    // TODO: Implement a better algorithm and replace the current naive implementation.
    fn select_cpu(&self, thread: &Thread, _flags: EnqueueFlags) -> CpuId {
        let affinity = thread.atomic_cpu_affinity().load(Ordering::Relaxed);
        let guard = disable_local();

        let last_cpu = thread
            .sched_attr()
            .last_cpu()
            .filter(|cpu| affinity.contains(*cpu));

        if let Some(last_cpu) = last_cpu {
            let last_load = self.rqs[last_cpu.as_usize()]
                .lock()
                .load_stats()
                .runnable_load();
            if last_load == 0 {
                return last_cpu;
            }

            let mut selected = last_cpu;
            let mut minimum_load = last_load;
            let start_after = self.last_chosen_cpu.get().unwrap_or(last_cpu);
            for candidate in Self::cycle_after(start_after, &affinity) {
                if candidate == last_cpu {
                    continue;
                }
                let load = self.rqs[candidate.as_usize()]
                    .lock()
                    .load_stats()
                    .runnable_load();
                if load < minimum_load {
                    minimum_load = load;
                    selected = candidate;
                    if minimum_load == 0 {
                        break;
                    }
                }
            }
            if selected != last_cpu {
                self.last_chosen_cpu.set_anyway(selected);
            }
            return selected;
        }

        let mut selected = guard.current_cpu();
        let mut minimum_load = u32::MAX;

        // Set `selected` as `candidate` if the candidate's load is smaller.
        // Count the currently running non-idle task as well so busy CPUs with
        // an empty wait queue are not mistaken for idle harts.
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
    fn pick_next_entity(&mut self) -> Option<(SchedEntity, Option<usize>)> {
        (self.stop.pick_next())
            .or_else(|| self.real_time.pick_next())
            .map(|task| (task, None))
            .or_else(|| {
                self.fair
                    .pick_next(self.current_fair_group)
                    .map(|(task, group)| (task, Some(group)))
            })
            .or_else(|| self.idle.pick_next().map(|task| (task, None)))
            .and_then(|(task, group)| {
                let thread = task.as_thread()?.clone();
                Some(((task, thread), group))
            })
    }

    fn enqueue_entity(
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
        let new_is_fair =
            flags.is_some() && matches!(thread.sched_attr().policy(), SchedPolicy::Fair(_));

        match thread.sched_attr().policy_kind() {
            SchedPolicyKind::Stop => self.stop.enqueue(task, flags),
            SchedPolicyKind::RealTime => self.real_time.enqueue(task, flags),
            SchedPolicyKind::Fair => self.fair.enqueue(task, flags),
            SchedPolicyKind::Idle => self.idle.enqueue(task, flags),
        }

        new_is_fair
            && current_fair_vruntime.is_some_and(|current| {
                self.current_fair_group
                    .is_some_and(|id| self.fair.has_entity_below(id, current))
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
        // An enqueue can request preemption between timer ticks. Charge
        // that final interval before the task leaves its bandwidth window.
        if self.current_fair_group.is_some() {
            let _ = self.update_current(UpdateFlags::Tick);
        }
        self.pick_next_entity().and_then(|(next, group)| {
            // We guarantee that a task can appear at once in a `PerCpuClassRqSet`. So, the `next` cannot be the same
            // as the current task here.
            let now = sched_clock();
            next.1.sched_attr().sched_info().dispatch_at(now);
            if let Some((old, mut rt)) = self.current.replace((next, CurrentRuntime::new_at(now))) {
                rt.update_at(now);
                old.1.sched_attr().sched_info().charge_runtime(rt.delta);
                if let Some(group) = self.current_fair_group {
                    self.fair.leave_queue(&old.1, group);
                }
                let _ = self.enqueue_entity(old, None, now);
            }
            let previous_group = core::mem::replace(&mut self.current_fair_group, group);
            if let Some(previous) = previous_group {
                self.fair.prune(previous, group);
            }
            self.current.as_ref().map(|((task, _), _)| task)
        })
    }

    fn update_current(&mut self, flags: UpdateFlags) -> bool {
        self.fair.replenish(sched_clock());
        let (should_preempt, mut lookahead) = if let Some(((_, cur), rt)) = &mut self.current {
            rt.update_at(sched_clock());
            let attr = &cur.sched_attr();
            attr.sched_info().charge_runtime(rt.delta);

            match attr.policy_kind() {
                SchedPolicyKind::Stop => (self.stop.update_current(rt, attr, flags), 0),
                SchedPolicyKind::RealTime => (self.real_time.update_current(rt, attr, flags), 1),
                SchedPolicyKind::Fair => {
                    let preempt = self
                        .current_fair_group
                        .is_none_or(|group| self.fair.update_current(cur, group, rt, flags));
                    (preempt, 2)
                }
                SchedPolicyKind::Idle => (self.idle.update_current(rt, attr, flags), 3),
            }
        } else {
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
        if let Some(group) = self.current_fair_group.take() {
            if let Some(((_, thread), _)) = &self.current {
                self.fair.leave_queue(thread, group);
            }
            self.fair.prune(group, None);
        }
        self.current.take().map(|((cur_task, thread), mut rt)| {
            rt.update_at(sched_clock());
            thread.sched_attr().sched_info().charge_runtime(rt.delta);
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

impl Default for ClassScheduler {
    fn default() -> Self {
        Self::new()
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Completely Fair Scheduler (CFS).

#![warn(unused)]

use alloc::{boxed::Box, sync::Arc};
use core::{fmt, ops::Bound, sync::atomic::Ordering};

use ostd::{
    arch::read_cycle as sched_clock,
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
    policy::{DeadlineParams, LinuxSchedPolicy, SchedPolicy},
    real_time::{RealTimePolicy, RealTimePriority},
};

type SchedEntity = (Arc<Task>, Arc<Thread>);

static SCHEDULER_INSTANCE: spin::Once<&'static ClassScheduler> = spin::Once::new();

pub(crate) fn init() {
    let scheduler = Box::leak(Box::new(ClassScheduler::new()));
    SCHEDULER_INSTANCE.call_once(|| scheduler);

    // Inject the scheduler into the ostd for actual scheduling work.
    inject_scheduler(scheduler);

    // Start large-slot heap reclamation only after the scheduler is injected.
    ostd::mm::heap::start_large_slot_reclaim_worker();

    // Set the scheduler into the system for statistics.
    // We set this after injecting the scheduler into ostd,
    // so that the loadavg statistics are updated after the scheduler is used.
    set_stats_from_scheduler(scheduler);
}

pub(crate) fn init_on_each_cpu() {
    enable_preemption_on_cpu();
}

/// Lock-free check whether the current CPU has another runnable task waiting in
/// its local runqueue (used by `sched_yield` fast path).
pub(crate) fn has_other_runnable_on_current_cpu() -> bool {
    let Some(sched) = SCHEDULER_INSTANCE.get() else {
        return true;
    };
    let cpu = ostd::cpu::CpuId::current_racy().as_usize();
    sched
        .rq_queue_lens
        .get(cpu)
        .is_none_or(|len| len.load(Ordering::Relaxed) != 0)
}

/// Lock-free scheduler snapshot safe to call from timer IRQ watchdog context.
pub(crate) fn watchdog_sched_snapshot() -> ([u32; 8], u64, usize) {
    let Some(sched) = SCHEDULER_INSTANCE.get() else {
        return ([0; 8], 0, 0);
    };
    let mut lens = [0u32; 8];
    let ncpus = sched.rq_queue_lens.len().min(8);
    for (slot, len) in lens.iter_mut().zip(sched.rq_queue_lens.iter()).take(ncpus) {
        *slot = len.load(Ordering::Relaxed);
    }
    let idle_mask = sched.idle_cpus.load(Ordering::Relaxed);
    (lens, idle_mask, ncpus)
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
    /// Lock-free mirror of each CPU runqueue's `queue_len` for fast `select_cpu`.
    rq_queue_lens: Box<[core::sync::atomic::AtomicU32]>,
    /// Lock-free bitmask of CPUs currently running the idle task (bit `i` = CPU `i` idle).
    idle_cpus: core::sync::atomic::AtomicU64,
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
            SchedPolicy::Deadline(_) => {
                self.fair.update(self.nice());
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
        let new_stats = rq.load_stats();
        self.rq_queue_lens[cpu.as_usize()].store(new_stats.queue_len, Ordering::Relaxed);
        self.set_cpu_idle(cpu.as_usize(), new_stats.is_idle);
        let now_waiting = new_stats.queue_len != 0;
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
        self.pull_fair_if_needed(guard.current_cpu(), &mut lock);
        let waiting = lock.load_stats().queue_len != 0;
        f(&mut *lock);
        let new_stats = lock.load_stats();
        self.rq_queue_lens[cpu].store(new_stats.queue_len, Ordering::Relaxed);
        self.set_cpu_idle(cpu, new_stats.is_idle);
        let now_waiting = new_stats.queue_len != 0;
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
            rq_queue_lens: all_cpus()
                .map(|_| core::sync::atomic::AtomicU32::new(0))
                .collect(),
            idle_cpus: core::sync::atomic::AtomicU64::new(0),
            last_chosen_cpu: AtomicCpuId::default(),
        }
    }

    #[inline]
    fn set_cpu_idle(&self, cpu_idx: usize, is_idle: bool) {
        if cpu_idx < 64 {
            let bit = 1u64 << cpu_idx;
            if is_idle {
                self.idle_cpus.fetch_or(bit, Ordering::Relaxed);
            } else {
                self.idle_cpus.fetch_and(!bit, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    fn is_cpu_idle_and_empty(&self, idle_mask: u64, cpu: CpuId) -> bool {
        let idx = cpu.as_usize();
        idx < 64
            && (idle_mask & (1u64 << idx)) != 0
            && self.rq_queue_lens[idx].load(Ordering::Relaxed) == 0
    }

    fn select_cpu(&self, thread: &Thread, flags: EnqueueFlags) -> CpuId {
        let affinity = thread.atomic_cpu_affinity().load(Ordering::Relaxed);
        let guard = disable_local();
        let current_cpu = guard.current_cpu();

        // Fast idle-CPU placement on wakeup: if an idle CPU exists in the
        // wakee's affinity mask, immediately dispatch it there (preferring
        // cache-warm `last_cpu` first) so it wakes from `wfi` via IPI instead
        // of queuing behind a still-running waker on `current_cpu`.
        if flags == EnqueueFlags::Wake {
            let last_cpu = thread.sched_attr().last_cpu();
            let cur_empty = affinity.contains(current_cpu)
                && self.rq_queue_lens[current_cpu.as_usize()].load(Ordering::Relaxed) == 0;

            // Keep tight synchronous IPC (`hackbench`, `Nginx`) on `current_cpu`
            // with zero remote runqueue locks and zero SBI IPIs whenever the
            // wakee's warm `last_cpu` is already `current_cpu` or no other CPU
            // is idle.
            let idle_mask = self.idle_cpus.load(Ordering::Relaxed);
            if cur_empty && (last_cpu == Some(current_cpu) || idle_mask == 0) {
                self.last_chosen_cpu.set_anyway(current_cpu);
                return current_cpu;
            }

            if idle_mask != 0 {
                if let Some(last) = last_cpu
                    && affinity.contains(last)
                    && self.is_cpu_idle_and_empty(idle_mask, last)
                {
                    self.last_chosen_cpu.set_anyway(last);
                    return last;
                }
                for candidate in Self::cycle_after(current_cpu, &affinity) {
                    if self.is_cpu_idle_and_empty(idle_mask, candidate) {
                        self.last_chosen_cpu.set_anyway(candidate);
                        return candidate;
                    }
                }
            }

            if cur_empty {
                self.last_chosen_cpu.set_anyway(current_cpu);
                return current_cpu;
            }
        }

        // Only consider CPUs in the thread's affinity mask. On spawn, ties favor
        // the parent's current CPU since the parent is about to block or yield;
        // on wake, ties favor the last CPU for cache locality.
        let first_cpu = if flags == EnqueueFlags::Spawn && affinity.contains(current_cpu) {
            current_cpu
        } else {
            thread
                .sched_attr()
                .last_cpu()
                .filter(|cpu| affinity.contains(*cpu))
                .or_else(|| affinity.contains(current_cpu).then_some(current_cpu))
                .or_else(|| affinity.iter().next())
                .unwrap_or(current_cpu)
        };

        let mut selected = first_cpu;
        let mut minimum_load = self.rqs[first_cpu.as_usize()]
            .lock()
            .load_stats()
            .runnable_load();
        if minimum_load == 0 {
            self.last_chosen_cpu.set_anyway(selected);
            return selected;
        }

        for candidate in Self::cycle_after(first_cpu, &affinity) {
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

        self.last_chosen_cpu.set_anyway(selected);
        selected
    }

    /// Pulls one queued fair task from another CPU when this CPU has no queued tasks.
    ///
    /// Remote runqueue locks are only acquired with `try_lock`, so holding the
    /// local runqueue lock can never deadlock against another CPU's locks.
    fn pull_fair_if_needed(&self, local_cpu: CpuId, local: &mut PerCpuClassRqSet) {
        // Only genuinely idle CPUs pull work; busy CPUs never scan remote locks.
        let local_stats = local.load_stats();
        if local_stats.queue_len != 0 || !local_stats.is_idle {
            return;
        }
        for src in all_cpus() {
            if src == local_cpu {
                continue;
            }
            let Some(mut remote) = self.rqs[src.as_usize()].try_lock() else {
                continue;
            };
            let rstats = remote.load_stats();
            if rstats.queue_len < 1
                || (rstats.is_idle && rstats.queue_len < 2)
                || remote.fair.len() == 0
            {
                continue;
            }
            let Some((task, group_id)) = remote.fair.pick_next(None) else {
                continue;
            };
            let thread = task.as_thread().unwrap().clone();
            if !thread
                .atomic_cpu_affinity()
                .load(Ordering::Relaxed)
                .contains(local_cpu)
            {
                // pick_next already removed the task from remote.fair; put it
                // back before skipping so it is never dropped from all queues.
                remote.fair.enqueue(task, None);
                continue;
            }
            remote.fair.leave_queue(thread.as_ref(), group_id);
            let cur_group = remote.current_fair_group;
            remote.fair.prune(group_id, cur_group);
            let remote_qlen = remote.load_stats().queue_len;
            self.rq_queue_lens[src.as_usize()].store(remote_qlen, Ordering::Relaxed);
            drop(remote);

            task.cpu().set_to_none();
            let _ = task.cpu().set_if_is_none(local_cpu);
            thread.sched_attr().set_last_cpu(local_cpu);
            let now = sched_clock();
            let _ = local.enqueue_entity((task, thread), None, now);
            break;
        }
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
        let sleep_dur = if flags == Some(EnqueueFlags::Wake) {
            thread.sched_attr().sched_info().take_sleep_duration(now)
        } else {
            0
        };
        thread.sched_attr().sched_info().enqueue_at(now);
        // Only apply immediate `live_vruntime` wakeup preemption for threads
        // that slept >= 4 * base_slice (~3 ms, e.g. `schbench` workers) on a
        // lightly loaded core (`fair.len() <= 2`), never on saturated IPC
        // queues (`hackbench` with ~10 tasks/core or `Nginx`), eliminating
        // cross-CPU OpenSBI IPI preemption storms.
        let interactive_wake =
            sleep_dur >= time::base_slice_clocks().saturating_mul(4) && self.fair.len() <= 2;
        let current_fair_vruntime = self.current.as_ref().and_then(|((_, current), rt)| {
            (current.sched_attr().policy_kind() == SchedPolicyKind::Fair).then(|| {
                if interactive_wake {
                    current
                        .sched_attr()
                        .fair
                        .live_vruntime(now.saturating_sub(rt.start))
                } else {
                    current.sched_attr().fair.vruntime()
                }
            })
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
        self.fair
            .replenish(crate::fs::cgroupfs::CpuGroup::bandwidth_clock_ns());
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
            let now = sched_clock();
            rt.update_at(now);
            thread.sched_attr().sched_info().charge_runtime(rt.delta);
            thread.sched_attr().sched_info().record_sleep(now);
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

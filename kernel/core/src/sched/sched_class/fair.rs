// SPDX-License-Identifier: MPL-2.0

use alloc::{collections::BinaryHeap, sync::Arc};
use core::{
    cmp::{self, Reverse},
    sync::atomic::{AtomicU64, Ordering},
};

pub(super) use group::FairGroupRq;
use ostd::{
    cpu::{CpuId, num_cpus},
    sync::SpinLock,
    task::{
        Task,
        scheduler::{EnqueueFlags, UpdateFlags},
    },
};

use super::{
    CurrentRuntime, SchedAttr, SchedClassRq,
    time::{base_slice_clocks, min_period_clocks},
};

mod group;
use crate::{
    sched::nice::{Nice, NiceValue},
    thread::AsThread,
};

const WEIGHT_0: u64 = 1024;

const HAS_PENDING: u64 = 1 << (u64::BITS - 1);

pub(crate) const fn nice_to_weight(nice: Nice) -> u64 {
    // Calculated by the formula below:
    //
    //     weight = 1024 * 1.25^(-nice)
    //
    // We propose that every increment of the nice value results
    // in 12.5% change of the CPU load weight.
    const FACTOR_NUMERATOR: u64 = 5;
    const FACTOR_DENOMINATOR: u64 = 4;

    const NICE_TO_WEIGHT: [u64; 40] = const {
        let mut ret = [0; 40];

        let mut index = 0;
        let mut nice = NiceValue::MIN.get();
        while nice <= NiceValue::MAX.get() {
            ret[index] = match nice {
                0 => WEIGHT_0,
                nice @ 1.. => {
                    let numerator = FACTOR_DENOMINATOR.pow(nice as u32);
                    let denominator = FACTOR_NUMERATOR.pow(nice as u32);
                    WEIGHT_0 * numerator / denominator
                }
                nice => {
                    let numerator = FACTOR_NUMERATOR.pow((-nice) as u32);
                    let denominator = FACTOR_DENOMINATOR.pow((-nice) as u32);
                    WEIGHT_0 * numerator / denominator
                }
            };
            assert!(ret[index] & HAS_PENDING == 0);

            index += 1;
            nice += 1;
        }
        ret
    };

    NICE_TO_WEIGHT[(nice.value().get() + 20) as usize]
}

/// The scheduling entity for the FAIR scheduling class.
///
/// The structure contains a significant indicator: `vruntime`.
///
/// # `vruntime`
///
/// The vruntime (virtual runtime) is calculated by the formula:
///
///     vruntime += runtime_delta * WEIGHT_0 / weight
///
/// and a thread with a lower vruntime gains a greater privilege to be
/// scheduled, making the whole run queue balanced on vruntime (thus FAIR).
///
/// # Scheduling periods
///
/// Scheduling periods are designed to calculate the time slice for each threads.
///
/// The time slice for each threads is calculated by the formula:
///
///     time_slice = period * weight / total_weight
///
/// where `total_weight` is the sum of all weights in the run queue including
/// the current thread and [`period`](FairClassRq::period) is calculated
/// regarding the number of running threads.
///
/// When a thread meets the condition below, it will be preempted to the
/// run queue. See [`FairClassRq::update_current`] for more details.
///
///     period_delta > time_slice
///         || vruntime > rq_min_vruntime + normalized_time_slice
///
/// # The weight update process
///
/// The weight of a thread can be updated by the `sched_setattr` syscall series in
/// any thread. This makes it difficult to re-evaluate the data of its run queue
/// instantly after the update without a direct backward reference (which is
/// impossible to be represented in safe Rust).
///
/// To handle this problem, we use a `pending_weight` field to store the new weight.
/// When the thread is scheduled within the run queue, we will check if the weight
/// needs to be updated since both the old and new weights are needed for re-evaluation.
///
/// To indicate whether the weight needs to be updated, we pack the `weight` field
/// with a bit flag `HAS_PENDING`. When accessing the `weight` field:
///
/// - If the weight does not need to be updated (i.e., `weight & HAS_PENDING == 0`),
///   we simply return the weight.
/// - If the weight needs to be updated (i.e., `weight & HAS_PENDING != 0`), we try to
///   store the new weight into the `weight` field, which shouldn't take too much time
///   since the update frequency is usually relatively low.
/// - After a successful update, we re-evaluate the data of the run queue.
///
/// Most of the time, this mechanism allows the access to the weight lock-free and
/// ensures that only one load is needed.
#[derive(Debug)]
pub(crate) struct FairAttr {
    // Updates to the `weight` field must be serialized with the `pending_weight` lock.
    weight: AtomicU64,
    pending_weight: SpinLock<u64>,
    // Lock order: runqueue -> runtime. Policy updates only take pending_weight.
    runtime: SpinLock<FairRuntime>,
}

#[derive(Debug, Default)]
struct FairRuntime {
    value: u64,
    // The source clock is sampled before its queue can be pruned. Sleeping
    // tasks keep absolute time on the same queue, but migrations must rebase.
    origin: Option<(CpuId, usize, u64)>,
}

impl FairAttr {
    pub(crate) fn new(nice: Nice) -> Self {
        let weight = nice_to_weight(nice);
        FairAttr {
            weight: weight.into(),
            pending_weight: SpinLock::new(weight),
            runtime: SpinLock::new(FairRuntime::default()),
        }
    }

    pub(crate) fn update(&self, nice: Nice) {
        let mut pending_weight = self.pending_weight.lock();
        *pending_weight = nice_to_weight(nice);
        self.weight.store(
            self.weight.load(Ordering::Relaxed) | HAS_PENDING,
            Ordering::Relaxed,
        );
    }

    fn update_vruntime(&self, delta: u64, weight: u64) -> u64 {
        let delta = delta * WEIGHT_0 / weight;
        let mut runtime = self.runtime.lock();
        runtime.value = runtime.value.saturating_add(delta);
        runtime.value
    }

    /// Returns the accumulated virtual runtime of this entity.
    pub(super) fn vruntime(&self) -> u64 {
        self.runtime.lock().value
    }

    /// Returns the live virtual runtime including `elapsed_delta` since the
    /// last tick/dispatch without mutating stored state (used for interactive
    /// wakeup preemption checks).
    pub(super) fn live_vruntime(&self, elapsed_delta: u64) -> u64 {
        let weight = self.weight.load(Ordering::Relaxed) & !HAS_PENDING;
        let w = if weight == 0 { WEIGHT_0 } else { weight };
        let delta_v = elapsed_delta.saturating_mul(WEIGHT_0) / w;
        self.runtime.lock().value.saturating_add(delta_v)
    }

    pub(super) fn leave_queue(&self, cpu: CpuId, group: usize, minimum: u64) {
        self.runtime.lock().origin = Some((cpu, group, minimum));
    }

    pub(super) fn enter_queue(&self, cpu: CpuId, group: usize, minimum: u64) {
        let mut runtime = self.runtime.lock();
        if let Some((source_cpu, source_group, source_minimum)) = runtime.origin.take()
            && (source_cpu != cpu || source_group != group || minimum < source_minimum)
        {
            // A lower minimum on the same CPU/group means the old queue was
            // pruned and recreated. Its clock has a new origin as well.
            runtime.value = minimum.saturating_add(runtime.value.saturating_sub(source_minimum));
        }
    }

    fn fetch_weight(&self) -> (u64, u64) {
        // Synchronization is done via the `pending_weight` lock. Therefore, no additional ordering
        // is required to access the atomic variable.
        let weight = self.weight.load(Ordering::Relaxed);
        if weight & HAS_PENDING == 0 {
            return (weight, weight);
        }

        let new_weight = {
            // `pending_weight` always stores the latest weight.
            let pending_weight = self.pending_weight.lock();
            self.weight.store(*pending_weight, Ordering::Relaxed);
            *pending_weight
        };
        let old_weight = weight & !HAS_PENDING;

        // The `vruntime` field is an accumulated value, and we don't update
        // it here.

        (old_weight, new_weight)
    }
}

/// The wrapper for threads in the FAIR run queue.
///
/// This structure is used to provide the capability for keying in the
/// run queue implemented by `BTreeSet` in the `FairClassRq`.
struct FairQueueItem(Arc<Task>, u64);

impl core::fmt::Debug for FairQueueItem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self.key())
    }
}

impl FairQueueItem {
    fn key(&self) -> u64 {
        self.1
    }
}

impl PartialEq for FairQueueItem {
    fn eq(&self, other: &Self) -> bool {
        self.key().eq(&other.key())
    }
}

impl Eq for FairQueueItem {}

impl PartialOrd for FairQueueItem {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FairQueueItem {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

/// The per-cpu run queue for the FAIR scheduling class.
///
/// See [`FairAttr`] for the explanation of vruntimes and scheduling periods.
///
/// The structure contains a `BTreeSet` to store the threads in the run queue to
/// ensure the efficiency for finding next-to-run threads.
#[derive(Debug)]
pub(super) struct FairClassRq {
    #[expect(unused)]
    cpu: CpuId,
    /// The ready-to-run threads.
    entities: BinaryHeap<Reverse<FairQueueItem>>,
    /// The minimum of vruntime in the run queue. Serves as the initial
    /// value of newly-enqueued threads.
    min_vruntime: u64,
    total_weight: u64,
}

impl FairClassRq {
    pub(crate) fn new(cpu: CpuId) -> Self {
        Self {
            cpu,
            entities: BinaryHeap::new(),
            min_vruntime: 0,
            total_weight: 0,
        }
    }

    /// Returns whether a queued entity has a smaller vruntime than `vruntime`.
    ///
    /// Used for wakeup preemption: the queued entity would run before the
    /// current task in the fair order, so the current task should not be
    /// allowed to finish its whole time slice first.
    pub(super) fn has_entity_below(&self, vruntime: u64) -> bool {
        self.entities
            .peek()
            .is_some_and(|Reverse(item)| item.key() < vruntime)
    }

    /// The scheduling period is calculated as the maximum of the following two values:
    ///
    /// 1. The minimum period value, defined by [`min_period_clocks`].
    /// 2. `period = min_granularity * n` where
    ///    `min_granularity = log2(1 + num_cpus) * base_slice_clocks`, and `n` is the number of
    ///    runnable threads (including the current running thread).
    ///
    /// The formula is chosen by 3 principles:
    ///
    /// 1. The scheduling period should reflect the running threads and CPUs;
    /// 2. The scheduling period should not be too low to limit the overhead of context switching;
    /// 3. The scheduling period should not be too high to ensure the scheduling latency
    ///    & responsiveness.
    fn period(&self) -> u64 {
        let base_slice_clks = base_slice_clocks();
        let min_period_clks = min_period_clocks();

        // `+ 1` means including the current running thread.
        let period_single_cpu =
            (base_slice_clks * (self.entities.len() + 1) as u64).max(min_period_clks);
        period_single_cpu * u64::from((1 + num_cpus()).ilog2())
    }

    /// The virtual time slice for each thread in the run queue, measured in vruntime clocks.
    fn vtime_slice(&self) -> u64 {
        self.period() / (self.entities.len() + 1) as u64
    }

    /// The time slice for each thread in the run queue, measured in sched clocks.
    fn time_slice(&self, cur_weight: u64) -> u64 {
        self.period() * cur_weight / (self.total_weight + cur_weight)
    }
}

impl SchedClassRq for FairClassRq {
    fn enqueue(&mut self, entity: Arc<Task>, flags: Option<EnqueueFlags>) {
        let fair_attr = &entity.as_thread().unwrap().sched_attr().fair;
        let vruntime = match flags {
            Some(EnqueueFlags::Spawn) => self.min_vruntime + self.vtime_slice(),
            _ => self.min_vruntime,
        };
        let (_old_weight, weight) = fair_attr.fetch_weight();

        let vruntime = {
            let mut runtime = fair_attr.runtime.lock();
            runtime.value = runtime.value.max(vruntime);
            runtime.value
        };

        self.total_weight += weight;
        self.entities.push(Reverse(FairQueueItem(entity, vruntime)));
    }

    fn len(&self) -> usize {
        self.entities.len()
    }

    fn is_empty(&self) -> bool {
        self.entities.is_empty()
    }

    fn pick_next(&mut self) -> Option<Arc<Task>> {
        let Reverse(FairQueueItem(entity, _)) = self.entities.pop()?;

        let sched_attr = entity.as_thread().unwrap().sched_attr();
        let (old_weight, _weight) = sched_attr.fair.fetch_weight();
        // Equals to:
        //
        // self.total_weight = self.total_weight + weight - old_weight;
        // self.total_weight -= weight;
        self.total_weight -= old_weight;

        Some(entity)
    }

    fn update_current(
        &mut self,
        rt: &CurrentRuntime,
        attr: &SchedAttr,
        flags: UpdateFlags,
    ) -> bool {
        match flags {
            UpdateFlags::Tick | UpdateFlags::Yield | UpdateFlags::Wait => {
                let (_old_weight, weight) = attr.fair.fetch_weight();
                let vruntime = attr.fair.update_vruntime(rt.delta, weight);
                let leftmost = self.entities.peek();
                self.min_vruntime = match leftmost {
                    Some(Reverse(leftmost)) => vruntime.min(leftmost.key()),
                    None => vruntime,
                };
                if leftmost.is_none() {
                    return false;
                }

                // An explicit yield gives a queued peer a turn even when the
                // current task has not exhausted its slice. Keep the runtime
                // accounting above: yielding does not erase CPU time used.
                matches!(flags, UpdateFlags::Yield | UpdateFlags::Wait)
                    || rt.period_delta > self.time_slice(weight)
                    || vruntime > self.min_vruntime + self.vtime_slice()
            }
            UpdateFlags::Exit => !self.is_empty(),
        }
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;
    use crate::{sched::SchedPolicy, thread::kernel_thread::ThreadOptions};

    // Regression for the measured ~12 ms same-CPU voluntary-yield round trip.
    // Use supplied runtime values: correctness must not depend on host speed.
    #[ktest]
    fn fair_yield_handoff() {
        let mut rq = FairClassRq::new(CpuId::bsp());
        let attr = SchedAttr::new(SchedPolicy::Fair(Nice::default()), Nice::default());
        let runtime = CurrentRuntime {
            start: 0,
            delta: 17,
            period_delta: 17,
        };

        // A lone task accounts its execution without requesting a replacement.
        assert!(!rq.update_current(&runtime, &attr, UpdateFlags::Yield));
        assert_eq!(attr.fair.vruntime(), 17);
        assert_eq!(rq.min_vruntime, 17);

        let peer = ThreadOptions::new(|| {}).build();
        rq.enqueue(peer.clone(), None);
        // An unexpired tick must retain its previous scheduling behavior.
        assert!(!rq.update_current(&runtime, &attr, UpdateFlags::Tick));
        assert_eq!(attr.fair.vruntime(), 34);

        // Voluntary yield must not wait for either slice-expiration condition.
        assert!(rq.update_current(&runtime, &attr, UpdateFlags::Yield));
        assert_eq!(attr.fair.vruntime(), 51);
        assert!(Arc::ptr_eq(&rq.pick_next().unwrap(), &peer));
        assert!(rq.is_empty());
        assert_eq!(rq.total_weight, 0);

        rq.enqueue(peer, None);
        let expired = CurrentRuntime {
            start: 0,
            delta: 1,
            period_delta: rq.time_slice(WEIGHT_0) + 1,
        };
        assert!(rq.update_current(&expired, &attr, UpdateFlags::Tick));
        assert!(rq.update_current(&runtime, &attr, UpdateFlags::Wait));

        // Yield must still apply pending nice changes before charging runtime.
        for nice in [Nice::MIN, Nice::MAX] {
            let attr = SchedAttr::new(SchedPolicy::Fair(Nice::default()), Nice::default());
            attr.fair.update(nice);
            assert!(rq.update_current(&runtime, &attr, UpdateFlags::Yield));
            assert_eq!(
                attr.fair.vruntime(),
                runtime.delta * WEIGHT_0 / nice_to_weight(nice)
            );
        }
    }
}

// SPDX-License-Identifier: MPL-2.0

use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec::Vec,
};

use ostd::{
    arch::read_cycle as sched_clock,
    cpu::CpuId,
    task::{
        Task,
        scheduler::{EnqueueFlags, UpdateFlags},
    },
};

use super::{CurrentRuntime, FairClassRq, SchedClassRq, base_slice_clocks};
use crate::{
    fs::cgroupfs::CpuGroup,
    process::posix_thread::AsPosixThread,
    thread::{AsThread, Thread},
};

type GroupId = usize;
const ROOT: GroupId = 0;
const DEFAULT_GROUP_WEIGHT: u64 = 100;

struct GroupQueue {
    policy: Option<CpuGroup>,
    parent: GroupId,
    tasks: FairClassRq,
    // An active child occupies one scheduling position, regardless of how
    // many threads it contains. Nice is accounted for within that child.
    ready_children: BTreeSet<(u64, GroupId)>,
    child_count: usize,
    vruntime: u64,
    minimum: u64,
    blocked_until: Option<u64>,
}

impl GroupQueue {
    fn new(cpu: CpuId, policy: Option<CpuGroup>, parent: GroupId, vruntime: u64) -> Self {
        Self {
            policy,
            parent,
            tasks: FairClassRq::new(cpu),
            ready_children: BTreeSet::new(),
            child_count: 0,
            vruntime,
            minimum: 0,
            blocked_until: None,
        }
    }

    fn has_ready(&self) -> bool {
        self.blocked_until.is_none() && (!self.tasks.is_empty() || !self.ready_children.is_empty())
    }

    fn task_key(&self) -> Option<u64> {
        self.tasks.entities.peek().map(|item| item.0.key())
    }

    fn first_key(&self) -> Option<u64> {
        self.task_key()
            .into_iter()
            .chain(self.ready_children.first().map(|&(key, _)| key))
            .min()
    }

    fn advance_minimum(&mut self, running: u64) {
        let minimum = self
            .first_key()
            .map_or(running, |queued| running.min(queued));
        self.minimum = self.minimum.max(minimum);
    }
}

/// One CPU's hierarchy of fair queues. The group bandwidth budget itself is
/// shared across CPUs. Queue locks may nest bandwidth locks, never vice versa.
pub(in crate::sched::sched_class) struct FairGroupRq {
    cpu: CpuId,
    groups: BTreeMap<GroupId, GroupQueue>,
    throttled: BTreeSet<(u64, GroupId)>,
    queued: usize,
    generation: u64,
}

impl FairGroupRq {
    pub(in crate::sched::sched_class) fn new(cpu: CpuId) -> Self {
        Self {
            cpu,
            groups: BTreeMap::from([(ROOT, GroupQueue::new(cpu, None, ROOT, 0))]),
            throttled: BTreeSet::new(),
            queued: 0,
            generation: CpuGroup::bandwidth_generation(),
        }
    }

    fn policy(thread: &Thread) -> Option<CpuGroup> {
        let process = thread.as_posix_thread()?.weak_process().upgrade()?;
        CpuGroup::of(&process)
    }

    fn group_id(policy: &Option<CpuGroup>) -> GroupId {
        policy.as_ref().map_or(ROOT, CpuGroup::id)
    }

    fn ensure_group(&mut self, policy: Option<CpuGroup>) -> GroupId {
        let Some(policy) = policy else {
            return ROOT;
        };
        let id = policy.id();
        if self.groups.contains_key(&id) {
            return id;
        }

        let mut new_groups = Vec::new();
        let mut next = Some(policy);
        let mut parent = loop {
            let Some(policy) = next else {
                break ROOT;
            };
            if self.groups.contains_key(&policy.id()) {
                break policy.id();
            }
            next = policy.parent();
            new_groups.push(policy);
        };
        for policy in new_groups.into_iter().rev() {
            let parent_queue = self.groups.get_mut(&parent).unwrap();
            parent_queue.child_count += 1;
            let vruntime = parent_queue.minimum;
            let child = policy.id();
            self.groups.insert(
                child,
                GroupQueue::new(self.cpu, Some(policy), parent, vruntime),
            );
            parent = child;
        }
        id
    }

    fn update_parent(&mut self, mut id: GroupId) {
        while id != ROOT {
            let group = &self.groups[&id];
            let key = (group.vruntime, id);
            let ready = group.has_ready();
            id = group.parent;
            let parent = self.groups.get_mut(&id).unwrap();
            let changed = if ready {
                parent.ready_children.insert(key)
            } else {
                parent.ready_children.remove(&key)
            };
            if !changed {
                break;
            }
        }
    }

    pub(in crate::sched::sched_class) fn enqueue(
        &mut self,
        task: Arc<Task>,
        flags: Option<EnqueueFlags>,
    ) {
        let policy = Self::policy(task.as_thread().unwrap());
        self.enqueue_in(task, flags, policy);
    }

    fn enqueue_in(
        &mut self,
        task: Arc<Task>,
        flags: Option<EnqueueFlags>,
        policy: Option<CpuGroup>,
    ) {
        let id = self.ensure_group(policy);
        let group = self.groups.get_mut(&id).unwrap();
        group.tasks.min_vruntime = group.tasks.min_vruntime.max(group.minimum);
        task.as_thread().unwrap().sched_attr().fair.enter_queue(
            self.cpu,
            id,
            group.tasks.min_vruntime,
        );
        group.tasks.enqueue(task, flags);
        self.queued += 1;
        self.update_parent(id);
    }

    pub(in crate::sched::sched_class) fn has_entity_below(
        &self,
        id: GroupId,
        vruntime: u64,
    ) -> bool {
        self.groups
            .get(&id)
            .is_some_and(|g| g.tasks.has_entity_below(vruntime))
    }

    pub(in crate::sched::sched_class) fn len(&self) -> usize {
        self.queued
    }

    pub(in crate::sched::sched_class) fn is_empty(&self) -> bool {
        !self.groups[&ROOT].has_ready()
    }

    /// Saves the source clock while the task still owns its runqueue position.
    pub(in crate::sched::sched_class) fn leave_queue(&self, thread: &Thread, id: GroupId) {
        let group = &self.groups[&id];
        thread.sched_attr().fair.leave_queue(
            self.cpu,
            id,
            group.tasks.min_vruntime.max(group.minimum),
        );
    }

    fn throttle(&mut self, id: GroupId, deadline: u64) {
        let group = self.groups.get_mut(&id).unwrap();
        if let Some(previous) = group.blocked_until.replace(deadline) {
            self.throttled.remove(&(previous, id));
        }
        self.throttled.insert((deadline, id));
        self.update_parent(id);
    }

    pub(in crate::sched::sched_class) fn replenish(&mut self, now: u64) {
        let generation = CpuGroup::bandwidth_generation();
        let config_changed = core::mem::replace(&mut self.generation, generation) != generation;
        if config_changed {
            let blocked = core::mem::take(&mut self.throttled);
            for (_, id) in blocked {
                self.recheck_group(id, now);
            }
            return;
        }
        while let Some(&(deadline, id)) = self.throttled.first() {
            if deadline > now {
                break;
            }
            self.throttled.remove(&(deadline, id));
            self.recheck_group(id, now);
        }
    }

    fn recheck_group(&mut self, id: GroupId, now: u64) {
        let group = self.groups.get_mut(&id).unwrap();
        group.blocked_until = None;
        if let Some(deadline) = group.policy.as_ref().unwrap().throttled_until(now) {
            self.throttle(id, deadline);
        } else {
            self.update_parent(id);
        }
    }

    pub(in crate::sched::sched_class) fn pick_next(
        &mut self,
        current_group: Option<GroupId>,
    ) -> Option<(Arc<Task>, GroupId)> {
        let now = sched_clock();
        self.replenish(now);
        loop {
            let mut id = ROOT;
            loop {
                let group = &self.groups[&id];
                let Some(&(key, child)) = group.ready_children.first() else {
                    break;
                };
                if group.task_key().is_some_and(|task_key| task_key <= key) {
                    break;
                }
                id = child;
                if let Some(deadline) = self.groups[&id]
                    .policy
                    .as_ref()
                    .unwrap()
                    .throttled_until(now)
                {
                    self.throttle(id, deadline);
                    id = ROOT;
                }
            }
            let task = self.groups.get_mut(&id).unwrap().tasks.pick_next()?;
            self.queued -= 1;
            self.update_parent(id);
            let policy = Self::policy(task.as_thread().unwrap());
            if Self::group_id(&policy) == id {
                return Some((task, id));
            }
            // A runnable process can be moved while its thread is queued.
            self.leave_queue(task.as_thread().unwrap(), id);
            self.enqueue_in(task, None, policy);
            self.prune(id, current_group);
        }
    }

    pub(in crate::sched::sched_class) fn update_current(
        &mut self,
        thread: &Thread,
        id: GroupId,
        runtime: &CurrentRuntime,
        flags: UpdateFlags,
    ) -> bool {
        let group = self.groups.get_mut(&id).unwrap();
        let attr = thread.sched_attr();
        let mut preempt = group.tasks.update_current(runtime, attr, flags);
        group.advance_minimum(attr.fair.vruntime());
        let mut cursor = id;
        let mut throttled = false;
        while cursor != ROOT {
            let group = self.groups.get_mut(&cursor).unwrap();
            let policy = group.policy.as_ref().unwrap();
            let parent = group.parent;
            let old_key = (group.vruntime, cursor);
            let weight = policy.weight();
            group.vruntime = group
                .vruntime
                .saturating_add(runtime.delta.saturating_mul(DEFAULT_GROUP_WEIGHT) / weight);
            let vruntime = group.vruntime;
            let deadline =
                policy.charge(runtime.start.saturating_sub(runtime.delta), runtime.start);
            self.groups
                .get_mut(&parent)
                .unwrap()
                .ready_children
                .remove(&old_key);
            if let Some(deadline) = deadline {
                self.throttle(cursor, deadline);
                throttled = true;
            } else {
                self.update_parent(cursor);
            }
            let parent_queue = self.groups.get_mut(&parent).unwrap();
            parent_queue.advance_minimum(vruntime);
            let peer = parent_queue
                .task_key()
                .into_iter()
                .chain(
                    parent_queue
                        .ready_children
                        .iter()
                        .find_map(|&(key, sibling)| (sibling != cursor).then_some(key)),
                )
                .min();
            if let Some(peer) = peer {
                preempt |= matches!(
                    flags,
                    UpdateFlags::Yield | UpdateFlags::Wait | UpdateFlags::Exit
                ) || vruntime.saturating_sub(peer) > base_slice_clocks();
            }
            cursor = parent;
        }
        // Root tasks compete directly with root-level groups.
        if id == ROOT
            && let Some(&(peer, _)) = self.groups[&ROOT].ready_children.first()
        {
            preempt |= matches!(
                flags,
                UpdateFlags::Yield | UpdateFlags::Wait | UpdateFlags::Exit
            ) || attr.fair.vruntime().saturating_sub(peer) > base_slice_clocks();
        }
        preempt || throttled || Self::group_id(&Self::policy(thread)) != id
    }

    pub(in crate::sched::sched_class) fn prune(
        &mut self,
        mut id: GroupId,
        current_group: Option<GroupId>,
    ) {
        while id != ROOT && current_group != Some(id) {
            let group = &self.groups[&id];
            if !group.tasks.is_empty() || group.child_count != 0 {
                break;
            }
            let group = self.groups.remove(&id).unwrap();
            if let Some(deadline) = group.blocked_until {
                self.throttled.remove(&(deadline, id));
            }
            let parent = self.groups.get_mut(&group.parent).unwrap();
            parent.ready_children.remove(&(group.vruntime, id));
            parent.child_count -= 1;
            id = group.parent;
        }
    }
}

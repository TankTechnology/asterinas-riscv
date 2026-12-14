// SPDX-License-Identifier: MPL-2.0

//! Task-lifetime software counters, including fork-tree inheritance.
//!
//! A descriptor owns a counter; task contexts hold only weak references. A
//! counter retains clocks, never tasks or file tables. Exiting members are
//! folded into a total and removed, so short-lived children do not accumulate.
//! No counter bookkeeping is needed in the scheduler or timer hot paths.

use core::sync::atomic::{AtomicU64, Ordering};

use super::{CountingConfig, State, clock_value, wall_ns};
use crate::{prelude::*, time::clocks::ProfClock};

static NEXT_CONTEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Perf events attached to a task, serialized against attach, clone and exit.
pub(crate) struct TaskCounters {
    id: u64,
    inner: Mutex<TaskState>,
}

#[derive(Default)]
struct TaskState {
    exited: bool,
    counters: Vec<Weak<Counter>>,
}

impl TaskCounters {
    pub(crate) fn new() -> Self {
        Self {
            id: NEXT_CONTEXT_ID.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(TaskState::default()),
        }
    }

    #[cfg(ktest)]
    fn attach(
        &self,
        config: CountingConfig,
        clock: Arc<ProfClock>,
        disabled: bool,
    ) -> Result<Arc<Counter>> {
        self.attach_event(config, clock, disabled, None, || Ok(None))
    }

    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn attach_event(
        &self,
        config: CountingConfig,
        clock: Arc<ProfClock>,
        disabled: bool,
        group: Option<super::group::Membership>,
        register: impl FnOnce() -> Result<Option<Arc<super::sampling::Sampler>>>,
    ) -> Result<Arc<Counter>> {
        let mut task = self.inner.lock();
        if task.exited {
            return Err(errno!(ESRCH, "the perf target has exited"));
        }
        task.counters.retain(|counter| counter.strong_count() != 0);
        // Serialize registration with successful exec and task exit. A sampler
        // registered before the exit check could be left in the live registry.
        let counter = Arc::new(Counter {
            sampler: register()?,
            config,
            inner: SpinLock::new(CounterState {
                members: BTreeMap::from([(
                    self.id,
                    Member::new(
                        clock,
                        config,
                        disabled || group.is_some(),
                        config.enable_on_exec,
                    ),
                )]),
                value: 0,
                time: 0,
            }),
            group,
        });
        if let Some(group) = &counter.group {
            group.join(&counter, disabled);
        }
        task.counters.push(Arc::downgrade(&counter));
        Ok(counter)
    }

    /// Inherits only events present on the creating task before publication.
    pub(crate) fn inherit_from(&self, parent: &Self, clock: &Arc<ProfClock>, same_process: bool) {
        // Lock order: parent context -> unpublished child context -> counter
        // -> profiling clock. No counter method acquires a task context.
        let mut parent_task = parent.inner.lock();
        let mut task = self.inner.lock();
        parent_task
            .counters
            .retain(|counter| counter.strong_count() != 0);
        for counter in parent_task.counters.iter().filter_map(Weak::upgrade) {
            if !counter.config.inherit || counter.config.inherit_thread && !same_process {
                continue;
            }
            let mut state = counter.inner.lock();
            let Some(member) = state.members.get(&parent.id) else {
                continue;
            };
            let child = Member::new(
                clock.clone(),
                counter.config,
                !member.state.enabled,
                member.enable_on_exec,
            );
            state.members.insert(self.id, child);
            task.counters.push(Arc::downgrade(&counter));
        }
    }

    /// prctl changes only the calling task, including its inherited members.
    pub(crate) fn set_task_enabled(&self, enabled: bool) {
        let mut task = self.inner.lock();
        task.counters.retain(|counter| counter.strong_count() != 0);
        for counter in task.counters.iter().filter_map(Weak::upgrade) {
            if let Some(group) = &counter.group {
                group.set_enabled(&counter, enabled, super::group::Scope::Task);
                continue;
            }
            let mut state = counter.inner.lock();
            if let Some(member) = state.members.get_mut(&self.id) {
                member.set_enabled(counter.config, enabled, wall_ns());
            }
        }
    }

    /// Starts armed events after a successful exec, independently per task.
    pub(crate) fn on_exec(&self) {
        let mut task = self.inner.lock();
        task.counters.retain(|counter| counter.strong_count() != 0);
        for counter in task.counters.iter().filter_map(Weak::upgrade) {
            let mut state = counter.inner.lock();
            if let Some(member) = state.members.get_mut(&self.id)
                && member.enable_on_exec
            {
                member.enable_on_exec = false;
                if let Some(group) = &counter.group {
                    drop(state);
                    group.set_enabled(&counter, true, super::group::Scope::Event);
                } else {
                    member.state.enable(member.raw(counter.config), wall_ns());
                    if let Some(sampler) = &counter.sampler {
                        sampler.set_enabled(true);
                    }
                }
            }
        }
    }

    /// Settles the final count once, before exit is visible to waiters.
    pub(crate) fn on_exit(&self) {
        let mut task = self.inner.lock();
        Self::exit_state(self.id, &mut task);
    }

    fn exit_state(id: u64, task: &mut TaskState) {
        if task.exited {
            return;
        }
        task.exited = true;
        for counter in task
            .counters
            .drain(..)
            .filter_map(|counter| counter.upgrade())
        {
            let mut state = counter.inner.lock();
            if let Some(member) = state.members.remove(&id) {
                let raw = member.raw(counter.config);
                state.value = state.value.saturating_add(member.state.value(raw));
                state.time = state
                    .time
                    .saturating_add(member.state.enabled_time(wall_ns()));
            }
        }
    }
}

impl Drop for TaskCounters {
    fn drop(&mut self) {
        // Also covers a clone that fails after its unpublished task was built.
        Self::exit_state(self.id, self.inner.get_mut());
    }
}

pub(super) struct Counter {
    pub(super) sampler: Option<Arc<super::sampling::Sampler>>,
    pub(super) group: Option<super::group::Membership>,
    config: CountingConfig,
    inner: SpinLock<CounterState>,
}

struct CounterState {
    members: BTreeMap<u64, Member>,
    value: u64,
    time: u64,
}

struct Member {
    clock: Arc<ProfClock>,
    state: State,
    enable_on_exec: bool,
}

impl Member {
    fn new(
        clock: Arc<ProfClock>,
        config: CountingConfig,
        disabled: bool,
        enable_on_exec: bool,
    ) -> Self {
        let raw = clock_value(&clock, config.count_user, config.count_kernel);
        Self {
            clock,
            state: State::new(disabled, raw, wall_ns()),
            enable_on_exec,
        }
    }

    fn set_enabled(&mut self, config: CountingConfig, enabled: bool, wall: u64) {
        let raw = self.raw(config);
        if enabled {
            self.state.enable(raw, wall);
        } else {
            self.state.disable(raw, wall);
        }
    }

    fn raw(&self, config: CountingConfig) -> u64 {
        clock_value(&self.clock, config.count_user, config.count_kernel)
    }
}

impl Counter {
    pub(super) fn set_enabled(&self, enabled: bool) {
        let mut state = self.inner.lock();
        let wall = wall_ns();
        for member in state.members.values_mut() {
            member.set_enabled(self.config, enabled, wall);
        }
    }

    pub(super) fn reset(&self) {
        let mut state = self.inner.lock();
        // RESET clears counts, not TOTAL_TIME_ENABLED/RUNNING (Linux ABI).
        state.value = 0;
        for member in state.members.values_mut() {
            let raw = member.raw(self.config);
            member.state.reset(raw);
        }
    }

    pub(super) fn read_value(&self) -> (u64, u64) {
        let state = self.inner.lock();
        let wall = wall_ns();
        state
            .members
            .values()
            .fold((state.value, state.time), |(value, time), member| {
                (
                    value.saturating_add(member.state.value(member.raw(self.config))),
                    time.saturating_add(member.state.enabled_time(wall)),
                )
            })
    }

    pub(super) fn is_enabled(&self) -> bool {
        self.inner
            .lock()
            .members
            .values()
            .any(|member| member.state.enabled)
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    fn config() -> CountingConfig {
        CountingConfig {
            inherit: true,
            inherit_thread: false,
            enable_on_exec: false,
            count_user: true,
            count_kernel: true,
        }
    }

    #[ktest]
    fn inherited_counters_settle_each_task_once() {
        let parent = TaskCounters::new();
        let parent_clock = ProfClock::new();
        let counter = parent
            .attach(config(), parent_clock.clone(), false)
            .unwrap();
        let child = TaskCounters::new();
        let child_clock = ProfClock::new();
        child.inherit_from(&parent, &child_clock, false);
        let grandchild = TaskCounters::new();
        let grandchild_clock = ProfClock::new();
        grandchild.inherit_from(&child, &grandchild_clock, false);
        parent_clock.user_clock().add_jiffies(2);
        child_clock.kernel_clock().add_jiffies(3);
        grandchild_clock.user_clock().add_jiffies(4);
        let expected = clock_value(&parent_clock, true, true)
            + clock_value(&child_clock, true, true)
            + clock_value(&grandchild_clock, true, true);
        assert_eq!(counter.read_value().0, expected);
        child.on_exit();
        child.on_exit();
        grandchild.on_exit();
        parent.on_exit();
        child_clock.user_clock().add_jiffies(100);
        assert_eq!(counter.read_value().0, expected);
        assert!(counter.inner.lock().members.is_empty());
        assert!(parent.attach(config(), parent_clock, false).is_err());
    }

    #[ktest]
    fn exec_arms_only_the_executing_inherited_member() {
        let parent = TaskCounters::new();
        let parent_clock = ProfClock::new();
        let mut options = config();
        options.enable_on_exec = true;
        let counter = parent.attach(options, parent_clock.clone(), true).unwrap();
        let child = TaskCounters::new();
        let child_clock = ProfClock::new();
        child.inherit_from(&parent, &child_clock, false);
        parent_clock.user_clock().add_jiffies(20);
        child_clock.user_clock().add_jiffies(30);
        assert_eq!(counter.read_value(), (0, 0));
        child.on_exec();
        child_clock.user_clock().add_jiffies(3);
        let expected = ostd::timer::Jiffies::new(3).as_duration().as_nanos() as u64;
        assert_eq!(counter.read_value().0, expected);
        counter.set_enabled(false);
        child.on_exec();
        child_clock.user_clock().add_jiffies(40);
        assert_eq!(counter.read_value().0, expected);
    }

    #[ktest]
    fn thread_only_inheritance_excludes_fork() {
        let parent = TaskCounters::new();
        let mut options = config();
        options.inherit_thread = true;
        let counter = parent.attach(options, ProfClock::new(), false).unwrap();
        let child = TaskCounters::new();
        child.inherit_from(&parent, &ProfClock::new(), false);
        let thread = TaskCounters::new();
        thread.inherit_from(&parent, &ProfClock::new(), true);
        assert_eq!(counter.inner.lock().members.len(), 2);
        drop(thread);
        assert_eq!(counter.inner.lock().members.len(), 1);
        drop(counter);
        assert_eq!(parent.inner.lock().counters[0].strong_count(), 0);
    }
}

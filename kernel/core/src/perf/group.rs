// SPDX-License-Identifier: MPL-2.0

//! Non-inherited task clock groups. A leader gates its siblings without
//! overwriting their individual enable bits. No member owns a sibling's fd.

use super::counting::Counter;
use crate::prelude::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Event,
    Group,
    Task,
}

struct Entry {
    id: u64,
    requested: bool,
    counter: Weak<Counter>,
}

pub(super) struct Membership {
    id: u64,
    group: Arc<Group>,
}

struct Group {
    target: u64,
    leader: u64,
    entries: Mutex<Vec<Entry>>,
}

impl Membership {
    pub(super) fn new(id: u64, target: u64, leader: Option<&Self>) -> Result<Self> {
        let group = if let Some(leader) = leader {
            if leader.group.target != target || leader.id != leader.group.leader {
                return Err(errno!(EINVAL, "invalid perf group leader or target"));
            }
            leader.group.clone()
        } else {
            Arc::new(Group {
                target,
                leader: id,
                entries: Mutex::new(Vec::new()),
            })
        };
        Ok(Self { id, group })
    }

    // Lock order: task context -> group -> counter -> profiling clock.
    pub(super) fn join(&self, counter: &Arc<Counter>, disabled: bool) {
        let mut entries = self.group.entries.lock();
        let active = entries.first().is_none_or(|leader| leader.requested);
        entries.push(Entry {
            id: self.id,
            requested: !disabled,
            counter: Arc::downgrade(counter),
        });
        if active && !disabled {
            counter.set_enabled(true);
        }
    }

    pub(super) fn leave(&self) {
        let mut entries = self.group.entries.lock();
        if self.id == self.group.leader {
            // Closing the leader leaves independent descriptors.
            for entry in entries.drain(..).skip(1) {
                if let Some(counter) = entry.counter.upgrade() {
                    counter.set_enabled(entry.requested);
                }
            }
        } else {
            entries.retain(|entry| entry.id != self.id);
        }
    }

    pub(super) fn set_enabled(&self, counter: &Counter, enabled: bool, scope: Scope) {
        let mut entries = self.group.entries.lock();
        let Some(leader) = entries.first() else {
            counter.set_enabled(enabled);
            return;
        };
        let is_leader = self.id == leader.id;
        if scope == Scope::Task && !is_leader {
            return;
        }
        let all = scope == Scope::Group;
        let active = if is_leader || all {
            enabled
        } else {
            leader.requested
        };
        for entry in entries.iter_mut() {
            if entry.id == self.id || all {
                entry.requested = enabled;
            } else if !is_leader {
                continue;
            }
            if let Some(member) = entry.counter.upgrade() {
                member.set_enabled(active && entry.requested);
            }
        }
    }

    pub(super) fn reset(&self, counter: &Counter) {
        let entries = self.group.entries.lock();
        if entries.is_empty() {
            counter.reset();
        }
        for member in entries.iter().filter_map(|entry| entry.counter.upgrade()) {
            member.reset();
        }
    }

    /// Return leader time and (value, id) pairs in creation order.
    pub(super) fn read(&self, counter: &Counter) -> (u64, Vec<(u64, u64)>) {
        let entries = self.group.entries.lock();
        if entries.is_empty() {
            let (value, time) = counter.read_value();
            return (time, vec![(value, self.id)]);
        }
        let mut time = 0;
        let mut values = Vec::with_capacity(entries.len());
        for entry in entries.iter() {
            if let Some(member) = entry.counter.upgrade() {
                let (value, enabled) = member.read_value();
                if entry.id == self.group.leader {
                    time = enabled;
                }
                values.push((value, entry.id));
            }
        }
        (time, values)
    }
}

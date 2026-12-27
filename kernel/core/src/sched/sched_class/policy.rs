// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

use atomic_integer_wrapper::define_atomic_version_of_integer_like_type;
use int_to_c_enum::TryFromInt;
use ostd::sync::SpinLock;

pub(crate) use super::real_time::{RealTimePolicy, RealTimePriority};
use crate::sched::nice::Nice;

/// The User-chosen scheduling policy.
///
/// The scheduling policies are specified by the user, usually through its priority.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum SchedPolicy {
    #[expect(dead_code)]
    Stop,
    RealTime {
        rt_prio: RealTimePriority,
        rt_policy: RealTimePolicy,
    },
    Fair(Nice),
    Batch(Nice),
    Deadline(DeadlineParams),
    Idle,
}

/// User-specified parameters for `SCHED_DEADLINE`.
///
/// Parameter validation and get/set round-trips are supported at the UAPI
/// boundary; dispatch currently runs on the fair scheduling class (`kind`).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct DeadlineParams {
    pub(crate) runtime: u64,
    pub(crate) period: u64,
    pub(crate) deadline: u64,
}

impl Default for SchedPolicy {
    fn default() -> Self {
        Self::Fair(Nice::default())
    }
}

/// The Linux scheduling policy code.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.17.7/source/include/uapi/linux/sched.h#L112>.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, TryFromInt)]
pub(crate) enum LinuxSchedPolicy {
    Normal = 0,
    Fifo = 1,
    RoundRobin = 2,
    Batch = 3,
    Iso = 4, // Reserved but not implemented yet on Linux.
    Idle = 5,
    Deadline = 6, // Not supported.
    Ext = 7,      // Not supported.
}

/// Projects internal scheduling policies onto Linux's user-visible policy codes.
///
/// This projection is many-to-one: `Stop` is reported as `Fifo`, and the
/// kernel-only `Idle` policy is reported as `Normal`.
impl From<SchedPolicy> for LinuxSchedPolicy {
    fn from(policy: SchedPolicy) -> Self {
        match policy {
            SchedPolicy::Stop => LinuxSchedPolicy::Fifo,
            SchedPolicy::RealTime {
                rt_policy: RealTimePolicy::Fifo,
                ..
            } => LinuxSchedPolicy::Fifo,
            SchedPolicy::RealTime {
                rt_policy: RealTimePolicy::RoundRobin { .. },
                ..
            } => LinuxSchedPolicy::RoundRobin,
            SchedPolicy::Batch(_) => LinuxSchedPolicy::Batch,
            SchedPolicy::Deadline(_) => LinuxSchedPolicy::Deadline,
            SchedPolicy::Fair(_) | SchedPolicy::Idle => LinuxSchedPolicy::Normal,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, TryFromInt)]
pub(super) enum SchedPolicyKind {
    Stop = 0,
    RealTime = 1,
    Fair = 2,
    Idle = 3,
}

impl SchedPolicy {
    pub(super) fn kind(&self) -> SchedPolicyKind {
        match self {
            SchedPolicy::Stop => SchedPolicyKind::Stop,
            SchedPolicy::RealTime { .. } => SchedPolicyKind::RealTime,
            SchedPolicy::Fair(_) | SchedPolicy::Batch(_) | SchedPolicy::Deadline(_) => {
                SchedPolicyKind::Fair
            }
            SchedPolicy::Idle => SchedPolicyKind::Idle,
        }
    }
}

define_atomic_version_of_integer_like_type!(SchedPolicyKind, try_from = true, {
    #[derive(Debug)]
    pub(crate) struct AtomicSchedPolicyKind(AtomicU8);
});

impl From<SchedPolicyKind> for u8 {
    fn from(value: SchedPolicyKind) -> Self {
        value as _
    }
}

#[derive(Debug)]
pub(super) struct SchedPolicyState {
    kind: AtomicSchedPolicyKind,
    settings: SpinLock<PolicySettings>,
}

// A fork or permission check must see the reset flag and policy together.
#[derive(Clone, Copy, Debug)]
struct PolicySettings {
    policy: SchedPolicy,
    reset_on_fork: bool,
}

impl SchedPolicyState {
    pub(crate) fn new(policy: SchedPolicy) -> Self {
        Self {
            kind: AtomicSchedPolicyKind::new(policy.kind()),
            settings: SpinLock::new(PolicySettings {
                policy,
                reset_on_fork: false,
            }),
        }
    }

    pub(crate) fn kind(&self) -> SchedPolicyKind {
        self.kind.load(Relaxed)
    }

    pub(super) fn read<R>(&self, f: impl FnOnce(SchedPolicy, bool) -> R) -> R {
        let settings = self.settings.disable_irq().lock();
        f(settings.policy, settings.reset_on_fork)
    }

    pub(crate) fn update<E>(
        &self,
        change: impl FnOnce(&mut SchedPolicy, &mut bool) -> Result<(), E>,
        update: impl FnOnce(SchedPolicy),
    ) -> Result<(), E> {
        let mut this = self.settings.disable_irq().lock();
        let PolicySettings {
            mut policy,
            mut reset_on_fork,
        } = *this;
        change(&mut policy, &mut reset_on_fork)?;

        // Keep the old base slice factor if the new policy doesn't specify one.
        if let (
            SchedPolicy::RealTime {
                rt_policy:
                    RealTimePolicy::RoundRobin {
                        base_slice_factor: slot,
                    },
                ..
            },
            SchedPolicy::RealTime {
                rt_policy: RealTimePolicy::RoundRobin { base_slice_factor },
                ..
            },
        ) = (this.policy, &mut policy)
        {
            *base_slice_factor = slot.or(*base_slice_factor);
        }

        update(policy);
        self.kind.store(policy.kind(), Relaxed);
        *this = PolicySettings {
            policy,
            reset_on_fork,
        };
        Ok(())
    }
}

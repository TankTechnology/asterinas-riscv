// SPDX-License-Identifier: MPL-2.0

pub(crate) mod fault;
pub(crate) mod kernel;
pub(crate) mod raw;
pub(crate) mod timer;
pub(crate) mod user;

use core::{any::Any, fmt::Debug};

use super::{c_types::siginfo_t, sig_num::SigNum};

pub(crate) trait Signal: Send + Sync + Debug + Any {
    /// Returns the signal number.
    fn num(&self) -> SigNum;
    /// Projects kernel-generated sender information into the target's PID namespace.
    fn set_sender_for(
        &mut self,
        _sender: &crate::process::Process,
        _receiver: &crate::process::Process,
    ) {
    }
    /// Allows synchronous faults, kernel teardown, and ancestor-forced signals to
    /// take their default action in a non-initial namespace's init process.
    fn forces_namespace_init(&self) -> bool {
        false
    }
    /// Returns the siginfo_t that gives more details about a signal.
    fn to_info(&self) -> siginfo_t;
}

/// Only an ancestor namespace can force a user-sent SIGKILL or SIGSTOP on a child init.
fn ancestor_forces_init(
    num: SigNum,
    sender: &crate::process::Process,
    receiver: &crate::process::Process,
) -> bool {
    use super::constants::{SIGKILL, SIGSTOP};
    matches!(num, SIGKILL | SIGSTOP)
        && receiver
            .pid_ns()
            .parent_ns()
            .is_some_and(|parent| parent.is_same_or_descendant_of(sender.pid_ns()))
}

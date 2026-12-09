// SPDX-License-Identifier: MPL-2.0

pub mod fault;
pub mod kernel;
pub mod raw;
pub mod timer;
pub mod user;

use core::{any::Any, fmt::Debug};

use super::{c_types::siginfo_t, sig_num::SigNum};

pub trait Signal: Send + Sync + Debug + Any {
    /// Returns the number of the signal.
    fn num(&self) -> SigNum;
    /// Sets the sender identity as seen from the receiving namespace.
    fn set_sender_for(
        &mut self,
        _sender: &crate::process::Process,
        _receiver: &crate::process::Process,
    ) {
    }

    /// Allows a default disposition to be applied to a nested namespace init.
    fn forces_namespace_init(&self) -> bool {
        false
    }

    /// Returns the siginfo_t that gives more details about a signal.
    fn to_info(&self) -> siginfo_t;
}

pub(in crate::process) fn ancestor_forces_init(
    number: SigNum,
    sender: &crate::process::Process,
    receiver: &crate::process::Process,
) -> bool {
    use super::constants::{SIGKILL, SIGSTOP};
    matches!(number, SIGKILL | SIGSTOP)
        && receiver
            .pid_ns()
            .parent_ns()
            .is_some_and(|parent| parent.is_same_or_descendant_of(sender.pid_ns()))
}

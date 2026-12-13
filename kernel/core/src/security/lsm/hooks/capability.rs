// SPDX-License-Identifier: MPL-2.0

use super::super::modules;
use crate::{
    prelude::*,
    process::{UserNamespace, credentials::capabilities::CapSet, posix_thread::PosixThread},
};

/// Runs capability hooks in module order.
pub fn on_capable(context: CapableContext) -> Result<()> {
    for module in modules::active_modules() {
        if let Err(error) = module.on_capable(&context) {
            let event = &crate::trace::events::security::CAPABILITY_DENIED;
            if event.enabled() {
                let thread = context.posix_thread();
                let pid = thread.weak_process().upgrade().map_or(0, |p| p.pid());
                if crate::trace::records_pid(pid) {
                    let cap = context.required_cap().bits();
                    let tid = thread.tid();
                    event.trace(
                        pid,
                        tid,
                        [cap, pid as u64, tid as u64],
                        format_args!("cap={cap:#x} pid={pid} tid={tid}"),
                    );
                }
            }
            return Err(error);
        }
    }

    Ok(())
}

/// Checks a capability over a resource shared by the entire system.
pub(crate) fn check_global_capability(thread: &PosixThread, cap: CapSet) -> Result<()> {
    on_capable(CapableContext::new(
        UserNamespace::get_init_singleton(),
        thread,
        cap,
    ))
}

/// The inputs for checking whether a thread has a capability.
pub struct CapableContext<'a> {
    target_user_ns: &'a UserNamespace,
    posix_thread: &'a PosixThread,
    required_cap: CapSet,
}

impl<'a> CapableContext<'a> {
    /// Creates a capability check context.
    pub const fn new(
        target_user_ns: &'a UserNamespace,
        posix_thread: &'a PosixThread,
        required_cap: CapSet,
    ) -> Self {
        Self {
            target_user_ns,
            posix_thread,
            required_cap,
        }
    }

    /// Returns the user namespace against which the capability is checked.
    pub(crate) const fn target_user_ns(&self) -> &UserNamespace {
        self.target_user_ns
    }

    /// Returns the thread whose credentials are checked.
    pub(crate) const fn posix_thread(&self) -> &PosixThread {
        self.posix_thread
    }

    /// Returns the required capability.
    pub(crate) const fn required_cap(&self) -> CapSet {
        self.required_cap
    }
}

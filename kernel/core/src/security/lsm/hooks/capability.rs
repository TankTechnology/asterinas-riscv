// SPDX-License-Identifier: MPL-2.0

use super::super::modules;
use crate::{
    prelude::*,
    process::{Uid, UserNamespace, credentials::capabilities::CapSet, posix_thread::PosixThread},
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

/// Credentials relevant to a capability check. An open file can retain these
/// without retaining the opener's thread or mutable credentials.
#[derive(Clone)]
pub(crate) struct CapabilitySubject {
    pub(in crate::security::lsm) user_ns: Arc<UserNamespace>,
    pub(in crate::security::lsm) euid: Uid,
    pub(in crate::security::lsm) effective: CapSet,
}

impl CapabilitySubject {
    /// Use the real user's capabilities for access(2) without changing the
    /// calling thread's credentials, even during a concurrent path walk.
    pub(crate) fn for_access(thread: &PosixThread) -> Self {
        use crate::process::credentials::SecureBits;

        let creds = thread.credentials();
        let mut subject = Self::capture(thread);
        subject.euid = creds.ruid();
        if !creds.securebits().contains(SecureBits::NO_SETUID_FIXUP) {
            subject.effective = if subject.euid.is_root() {
                creds.permitted_capset()
            } else {
                CapSet::empty()
            };
        }
        subject
    }

    pub(crate) fn capture(thread: &PosixThread) -> Self {
        let credentials = thread.credentials();
        Self {
            user_ns: thread.process().user_ns().lock().clone(),
            euid: credentials.euid(),
            effective: credentials.effective_capset(),
        }
    }
}

/// The inputs for checking whether a thread has a capability.
pub struct CapableContext<'a> {
    target_user_ns: &'a UserNamespace,
    posix_thread: &'a PosixThread,
    required_cap: CapSet,
    opener: Option<&'a CapabilitySubject>,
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
            opener: None,
        }
    }

    /// Use the opener's credentials while attributing the operation to the
    /// calling thread for tracing.
    pub(crate) fn with_opener(mut self, opener: &'a CapabilitySubject) -> Self {
        self.opener = Some(opener);
        self
    }

    pub(in crate::security::lsm) fn subject(&self) -> CapabilitySubject {
        self.opener
            .cloned()
            .unwrap_or_else(|| CapabilitySubject::capture(self.posix_thread))
    }

    /// Returns the user namespace against which the capability is checked.
    pub(crate) const fn target_user_ns(&self) -> &UserNamespace {
        self.target_user_ns
    }

    /// Returns the thread performing the operation.
    pub(crate) const fn posix_thread(&self) -> &PosixThread {
        self.posix_thread
    }

    /// Returns the required capability.
    pub(crate) const fn required_cap(&self) -> CapSet {
        self.required_cap
    }
}

// SPDX-License-Identifier: MPL-2.0

use core::fmt::Debug;

use crate::process::signal::{c_types::siginfo_t, sig_num::SigNum, signals::Signal};

/// A signal that carries raw [`siginfo_t`] information.
#[derive(Clone, Copy)]
pub(crate) struct RawSignal {
    info: siginfo_t,
    forced: bool,
    generated_sender: Option<crate::process::Uid>,
}

impl Debug for RawSignal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RawSignal")
            .field("signo", &self.info.si_signo)
            .field("errno", &self.info.si_errno)
            .field("code", &self.info.si_code)
            .finish_non_exhaustive()
    }
}

impl RawSignal {
    /// Creates a signal that carries raw [`siginfo_t`] information.
    ///
    /// The caller must ensure that the `info.si_signo` is a valid signal number.
    pub(crate) fn new(info: siginfo_t) -> Self {
        Self {
            info,
            forced: false,
            generated_sender: None,
        }
    }

    pub(crate) fn generated(info: siginfo_t, uid: crate::process::Uid) -> Self {
        Self {
            info,
            forced: false,
            generated_sender: Some(uid),
        }
    }
}

impl Signal for RawSignal {
    fn num(&self) -> SigNum {
        SigNum::from_u8(self.info.si_signo as u8)
    }

    fn set_sender_for(
        &mut self,
        sender: &crate::process::Process,
        receiver: &crate::process::Process,
    ) {
        self.forced = super::ancestor_forces_init(self.num(), sender, receiver);
        if let Some(uid) = self.generated_sender {
            self.info
                .set_pid_uid(sender.pid_in(receiver.pid_ns()).unwrap_or(0), uid);
        }
    }

    fn forces_namespace_init(&self) -> bool {
        self.forced
    }

    fn to_info(&self) -> siginfo_t {
        self.info
    }
}

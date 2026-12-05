// SPDX-License-Identifier: MPL-2.0

use super::Signal;
use crate::process::signal::{c_types::siginfo_t, constants::SI_KERNEL, sig_num::SigNum};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KernelSignal {
    num: SigNum,
    forced: bool,
}

impl KernelSignal {
    pub const fn new(num: SigNum) -> Self {
        Self { num, forced: false }
    }

    /// Creates a signal for internal teardown.
    pub fn forced(num: SigNum) -> Self {
        use crate::process::signal::constants::{SIGKILL, SIGSTOP};
        debug_assert!(matches!(num, SIGKILL | SIGSTOP));
        Self { num, forced: true }
    }
}

impl Signal for KernelSignal {
    fn num(&self) -> SigNum {
        self.num
    }

    fn forces_namespace_init(&self) -> bool {
        self.forced
    }

    fn to_info(&self) -> siginfo_t {
        siginfo_t::new(self.num, SI_KERNEL)
    }
}

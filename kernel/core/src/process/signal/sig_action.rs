// SPDX-License-Identifier: MPL-2.0

use bitflags::bitflags;

use super::{
    c_types::sigaction_t,
    constants::*,
    sig_mask::{SigMask, SigSet},
    sig_num::SigNum,
};
use crate::prelude::*;

/// A signal disposition, including metadata retained for default/ignored handlers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SigAction {
    Dfl {
        flags: SigActionFlags,
        restorer_addr: usize,
        mask: SigMask,
    },
    Ign {
        flags: SigActionFlags,
        restorer_addr: usize,
        mask: SigMask,
    },
    User {
        handler_addr: usize,
        flags: SigActionFlags,
        restorer_addr: usize,
        mask: SigMask,
    },
}

impl Default for SigAction {
    fn default() -> Self {
        Self::from(sigaction_t::default())
    }
}

impl From<sigaction_t> for SigAction {
    fn from(input: sigaction_t) -> Self {
        let flags = SigActionFlags::from_bits_truncate(input.flags);
        let mask = SigSet::from(input.mask);
        let restorer_addr = input.restorer_ptr;
        match input.handler_ptr {
            SIG_DFL => Self::Dfl {
                flags,
                restorer_addr,
                mask,
            },
            SIG_IGN => Self::Ign {
                flags,
                restorer_addr,
                mask,
            },
            handler_addr => Self::User {
                handler_addr,
                flags,
                restorer_addr,
                mask,
            },
        }
    }
}

impl SigAction {
    /// An explicit SIGCHLD ignore or SA_NOCLDWAIT discards a child's exit status.
    pub(crate) fn auto_reaps_children(&self) -> bool {
        match self {
            Self::Ign { .. } => true,
            Self::Dfl { flags, .. } | Self::User { flags, .. } => {
                flags.contains(SigActionFlags::SA_NOCLDWAIT)
            }
        }
    }

    pub(crate) fn as_c_type(&self) -> sigaction_t {
        let handler_ptr = match self {
            Self::Dfl { .. } => SIG_DFL,
            Self::Ign { .. } => SIG_IGN,
            Self::User { handler_addr, .. } => *handler_addr,
        };
        let (Self::Dfl {
            flags,
            restorer_addr,
            mask,
        }
        | Self::Ign {
            flags,
            restorer_addr,
            mask,
        }
        | Self::User {
            flags,
            restorer_addr,
            mask,
            ..
        }) = self;
        sigaction_t {
            handler_ptr,
            flags: flags.as_u32(),
            restorer_ptr: *restorer_addr,
            mask: (*mask).into(),
            ..Default::default()
        }
    }

    /// Resets only the handler for SA_RESETHAND, retaining flags and the mask.
    ///
    /// Linux get_signal() changes sa_handler without replacing the sigaction.
    pub(crate) fn reset_handler(&mut self) {
        let mut action = self.as_c_type();
        action.handler_ptr = SIG_DFL;
        *self = Self::from(action);
    }

    pub(crate) fn will_ignore(&self, signum: SigNum) -> bool {
        match self {
            Self::Dfl { .. } => {
                matches!(SigDefaultAction::from_signum(signum), SigDefaultAction::Ign)
            }
            Self::Ign { .. } => true,
            Self::User { .. } => false,
        }
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct SigActionFlags: u32 {
        const SA_NOCLDSTOP = 0x00000001;
        const SA_NOCLDWAIT = 0x00000002;
        const SA_SIGINFO   = 0x00000004;
        const SA_ONSTACK   = 0x08000000;
        const SA_RESTART   = 0x10000000;
        const SA_NODEFER   = 0x40000000;
        const SA_RESETHAND = 0x80000000;
        const SA_RESTORER  = 0x04000000;
    }
}

impl TryFrom<u32> for SigActionFlags {
    type Error = Error;

    fn try_from(bits: u32) -> Result<Self> {
        let flags = SigActionFlags::from_bits(bits)
            .ok_or_else(|| errno!(EINVAL, "invalid sig action flag"))?;
        Ok(flags)
    }
}

impl SigActionFlags {
    pub(crate) fn as_u32(&self) -> u32 {
        self.bits()
    }

    pub(crate) fn contains_unsupported_flag(&self) -> bool {
        self.intersects(SigActionFlags::SA_NOCLDSTOP)
    }
}

/// The default action to signals
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SigDefaultAction {
    Term, // Default action is to terminate the process.
    Ign,  // Default action is to ignore the signal.
    Core, // Default action is to terminate the process and dump core (see core(5)).
    Stop, // Default action is to stop the process.
    Cont, // Default action is to continue the process if it is currently stopped.
}

impl SigDefaultAction {
    pub(crate) fn from_signum(num: SigNum) -> SigDefaultAction {
        match num {
            SIGABRT | // = SIGIOT
            SIGBUS  |
            SIGFPE  |
            SIGILL  |
            SIGQUIT |
            SIGSEGV |
            SIGSYS  | // = SIGUNUSED
            SIGTRAP |
            SIGXCPU |
            SIGXFSZ
                => SigDefaultAction::Core,
            SIGCHLD |
            SIGURG  |
            SIGWINCH
                => SigDefaultAction::Ign,
            SIGCONT
                => SigDefaultAction::Cont,
            SIGSTOP |
            SIGTSTP |
            SIGTTIN |
            SIGTTOU
                => SigDefaultAction::Stop,
            _
                => SigDefaultAction::Term,
        }
    }
}

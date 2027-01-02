// SPDX-License-Identifier: MPL-2.0

//! Placeholder ptrace register ABI for LoongArch64.

use ostd::arch::cpu::context::UserContext;

use crate::{prelude::*, process::posix_thread::ThreadLocal};

/// Unsupported register set identifier on LoongArch64.
#[derive(Clone, Copy)]
pub(crate) enum Regset {}

impl TryFrom<u32> for Regset {
    type Error = Error;

    fn try_from(_value: u32) -> Result<Self> {
        Err(errno!(EINVAL, "unsupported register set"))
    }
}

impl Regset {
    pub(crate) fn validate_and_truncate_len(self, _len: usize) -> Result<usize> {
        match self {}
    }
}

/// Placeholder saved ptrace register state on LoongArch64.
pub(crate) struct PtraceState;

impl PtraceState {
    pub(crate) fn new(_user_context: &UserContext, _thread_local: &ThreadLocal) -> Self {
        Self
    }

    pub(crate) fn restore(self, _user_context: &mut UserContext, _thread_local: &ThreadLocal) {}

    pub(crate) fn get_regset(&self, regset: Regset, _writer: &mut VmWriter) -> Result<()> {
        match regset {}
    }

    pub(crate) fn set_regset(&mut self, regset: Regset, _reader: &mut VmReader) -> Result<()> {
        match regset {}
    }
}

// SPDX-License-Identifier: MPL-2.0

#![expect(dead_code)]

use super::Signal;
use crate::{
    context::Context,
    process::{
        Pid, Uid,
        signal::{
            c_types::siginfo_t,
            constants::{SI_QUEUE, SI_TKILL, SI_USER},
            sig_num::SigNum,
        },
    },
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct UserSignal {
    num: SigNum,
    forced: bool,
    pid: Pid,
    uid: Uid,
    kind: UserSignalKind,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum UserSignalKind {
    Kill,
    Tkill,
    Sigqueue,
}

impl UserSignal {
    pub(crate) fn new(num: SigNum, kind: UserSignalKind, pid: Pid, uid: Uid) -> Self {
        Self {
            num,
            forced: false,
            pid,
            uid,
            kind,
        }
    }

    pub(crate) fn new_kill(num: SigNum, ctx: &Context) -> Self {
        Self {
            num,
            forced: false,
            pid: ctx.process.pid(),
            uid: ctx.posix_thread.credentials().ruid(),
            kind: UserSignalKind::Kill,
        }
    }

    pub(crate) fn pid(&self) -> Pid {
        self.pid
    }

    pub(crate) fn kind(&self) -> UserSignalKind {
        self.kind
    }
}

impl Signal for UserSignal {
    fn num(&self) -> SigNum {
        self.num
    }

    fn set_sender_for(
        &mut self,
        sender: &crate::process::Process,
        receiver: &crate::process::Process,
    ) {
        self.forced = super::ancestor_forces_init(self.num(), sender, receiver);
        self.pid = sender.pid_in(receiver.pid_ns()).unwrap_or(0);
    }

    fn forces_namespace_init(&self) -> bool {
        self.forced
    }

    fn to_info(&self) -> siginfo_t {
        let code = match self.kind {
            UserSignalKind::Kill => SI_USER,
            UserSignalKind::Tkill => SI_TKILL,
            UserSignalKind::Sigqueue => SI_QUEUE,
        };

        let mut info = siginfo_t::new(self.num, code);
        info.set_pid_uid(self.pid, self.uid);

        info
    }
}

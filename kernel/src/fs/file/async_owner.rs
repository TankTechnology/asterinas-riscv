// SPDX-License-Identifier: MPL-2.0

//! Signal ownership belongs to an open file description, including its duplicates.

use core::sync::atomic::{AtomicI32, AtomicU8, Ordering};

use spin::Once;

use super::{FileLike, StatusFlags, StatusFlagsUpdate};
use crate::{
    events::{IoEvents, Observer},
    prelude::*,
    process::{
        PidNamespace, Process, ProcessGroup, Uid, check_sigpending_limit, pid_table,
        posix_thread::AsPosixThread,
        signal::{
            PollAdaptor,
            c_types::siginfo_t,
            constants::{
                SI_SIGIO, SIGBUS, SIGCHLD, SIGFPE, SIGILL, SIGIO, SIGSEGV, SIGSYS, SIGTRAP,
            },
            sig_num::SigNum,
            signals::{kernel::KernelSignal, raw::RawSignal},
        },
    },
    thread::{Thread, work_queue},
};

#[repr(i32)]
#[derive(Clone, Copy, Debug, TryFromInt)]
pub(crate) enum FileOwnerKind {
    Thread = 0,
    Process = 1,
    Group = 2,
}

#[derive(Clone)]
enum Target {
    Thread(Weak<Thread>),
    Process(Weak<Process>),
    Group(Weak<ProcessGroup>),
}

impl Target {
    fn id_in(&self, namespace: &Arc<PidNamespace>) -> Option<u32> {
        match self {
            Self::Thread(thread) => {
                let thread = thread.upgrade()?;
                let thread = thread.as_posix_thread()?;
                let process = thread.weak_process().upgrade()?;
                thread.proc_tid_in(&process, namespace)
            }
            Self::Process(process) => process.upgrade()?.pid_in_ns(namespace),
            Self::Group(group) => {
                let group = group.upgrade()?;
                if namespace.is_init() {
                    return Some(group.pgid());
                }
                let leader = pid_table::pid_table_mut().get_process(group.pgid())?;
                leader.pid_in_ns(namespace)
            }
        }
    }
}

struct SignalSettings {
    signum: AtomicU8,
    fd: AtomicI32,
}

pub(crate) struct FileOwner {
    inner: Mutex<Owner>,
    settings: Once<Arc<SignalSettings>>,
}

struct Owner {
    kind: FileOwnerKind,
    target: Option<Target>,
    sender: Sender,
    poller: Option<PollAdaptor<OwnerObserver>>,
}

#[derive(Clone, Copy)]
struct Sender {
    uid: Uid,
    euid: Uid,
}

impl Sender {
    fn may_signal(&self, target: &crate::process::posix_thread::PosixThread) -> bool {
        let credentials = target.credentials();
        self.euid.is_root()
            || self.euid == credentials.ruid()
            || self.euid == credentials.suid()
            || self.uid == credentials.ruid()
            || self.uid == credentials.suid()
    }
}

impl FileOwner {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(Owner {
                kind: FileOwnerKind::Thread,
                target: None,
                sender: Sender {
                    uid: Uid::INVALID,
                    euid: Uid::INVALID,
                },
                poller: None,
            }),
            settings: Once::new(),
        }
    }

    pub(crate) fn get(&self) -> (FileOwnerKind, u32) {
        let (kind, target) = {
            let owner = self.inner.lock();
            (owner.kind, owner.target.clone())
        };
        let pid = target
            .and_then(|target| target.id_in(current!().pid_ns()))
            .unwrap_or(0);
        (kind, pid)
    }

    pub(crate) fn set(
        &self,
        file: &dyn FileLike,
        kind: FileOwnerKind,
        pid: u32,
        ctx: &Context,
    ) -> Result<()> {
        let target = if pid == 0 {
            None
        } else {
            let namespace = ctx.process.pid_ns();
            Some(match kind {
                FileOwnerKind::Thread => {
                    let thread = if namespace.is_init() {
                        pid_table::pid_table_mut().get_thread(pid)
                    } else if let Some(process) = namespace.process_of_vpid(pid) {
                        Some(process.main_thread())
                    } else {
                        let thread = pid_table::pid_table_mut().get_thread(pid);
                        thread.filter(|thread| {
                            let Some(thread) = thread.as_posix_thread() else {
                                return false;
                            };
                            thread.weak_process().upgrade().is_some_and(|process| {
                                thread.proc_tid_in(&process, namespace) == Some(pid)
                            })
                        })
                    }
                    .ok_or(Errno::ESRCH)?;
                    Target::Thread(Arc::downgrade(&thread))
                }
                FileOwnerKind::Process => {
                    let process = if namespace.is_init() {
                        pid_table::pid_table_mut().get_process(pid)
                    } else {
                        namespace.process_of_vpid(pid)
                    }
                    .ok_or(Errno::ESRCH)?;
                    Target::Process(Arc::downgrade(&process))
                }
                FileOwnerKind::Group => {
                    let pgid = if namespace.is_init() {
                        pid
                    } else {
                        namespace.process_of_vpid(pid).ok_or(Errno::ESRCH)?.pid()
                    };
                    let group = pid_table::pid_table_mut()
                        .get_process_group(&pgid)
                        .ok_or(Errno::ESRCH)?;
                    Target::Group(Arc::downgrade(&group))
                }
            })
        };
        let sender = Sender {
            uid: ctx.posix_thread.credentials().ruid(),
            euid: ctx.posix_thread.credentials().euid(),
        };
        let mut owner = self.inner.lock();
        owner.poller = None;
        owner.kind = kind;
        owner.target = target;
        owner.sender = sender;
        if file.status_flags().contains(StatusFlags::O_ASYNC) {
            owner.register(file, self.settings());
        }
        Ok(())
    }

    pub(super) fn update_flags(&self, file: &dyn FileLike, update: StatusFlagsUpdate) {
        let mut owner = self.inner.lock();
        if update.flags().contains(StatusFlags::O_ASYNC) {
            owner.register(file, self.settings());
        } else {
            owner.poller = None;
        }
        file.common().apply_status_flags(update);
    }

    // Most file descriptions never use asynchronous I/O. Allocate shared
    // observer settings only when an async operation actually needs them.
    fn settings(&self) -> &Arc<SignalSettings> {
        self.settings.call_once(|| {
            Arc::new(SignalSettings {
                signum: AtomicU8::new(0),
                fd: AtomicI32::new(0),
            })
        })
    }

    pub(crate) fn signal(&self) -> u8 {
        self.settings
            .get()
            .map_or(0, |settings| settings.signum.load(Ordering::Relaxed))
    }

    pub(crate) fn set_signal(&self, signum: u8) {
        self.settings().signum.store(signum, Ordering::Relaxed);
    }

    pub(crate) fn set_async_fd(&self, fd: i32) {
        self.settings().fd.store(fd, Ordering::Relaxed);
    }

    /// Installs the default process owner together with a new lease or directory watch.
    /// The registration lock is acquired inside this mutex. Signal delivery releases
    /// the registration lock before accessing the owner.
    pub(crate) fn install_with_default_owner(
        &self,
        file: &dyn FileLike,
        ctx: &Context,
        update: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let sender = Sender {
            uid: ctx.posix_thread.credentials().ruid(),
            euid: ctx.posix_thread.credentials().euid(),
        };
        let mut owner = self.inner.lock();
        update()?;
        if owner.target.is_none() {
            owner.kind = FileOwnerKind::Process;
            owner.target = Some(Target::Process(Arc::downgrade(&ctx.process)));
            owner.sender = sender;
            if file.status_flags().contains(StatusFlags::O_ASYNC) {
                owner.register(file, self.settings());
            }
        }
        Ok(())
    }

    pub(crate) fn notify_message(&self, fd: i32) {
        let (target, sender) = {
            let owner = self.inner.lock();
            (owner.target.clone(), owner.sender)
        };
        if let Some(target) = target {
            deliver(&target, sender, self.signal(), fd, AsyncIoReason::Message);
        }
    }
}

impl Owner {
    fn register(&mut self, file: &dyn FileLike, settings: &Arc<SignalSettings>) {
        if self.poller.is_some() {
            return;
        }
        let Some(target) = &self.target else {
            return;
        };
        let observer = OwnerObserver {
            target: target.clone(),
            sender: self.sender,
            settings: settings.clone(),
        };
        let mut poller = PollAdaptor::with_observer(observer);
        file.poll(
            IoEvents::IN | IoEvents::OUT | IoEvents::PRI,
            Some(poller.as_handle_mut()),
        );
        self.poller = Some(poller);
    }
}

struct OwnerObserver {
    target: Target,
    sender: Sender,
    settings: Arc<SignalSettings>,
}

impl Observer<IoEvents> for OwnerObserver {
    fn on_events(&self, events: &IoEvents) {
        // Pollee callbacks can hold IRQ-disabled locks. Credentials, process
        // groups and signal queues are examined only in the deferred work item.
        let target = self.target.clone();
        let sender = self.sender;
        let signum = self.settings.signum.load(Ordering::Relaxed);
        let fd = self.settings.fd.load(Ordering::Relaxed);
        let reason = AsyncIoReason::from_events(*events);
        work_queue::submit_work_func(
            move || deliver(&target, sender, signum, fd, reason),
            work_queue::WorkPriority::High,
        );
    }
}

#[derive(Clone, Copy)]
#[repr(i32)]
enum AsyncIoReason {
    Input = 1,
    Output = 2,
    Message = 3,
    Error = 4,
    Priority = 5,
    Hangup = 6,
}

impl AsyncIoReason {
    fn from_events(events: IoEvents) -> Self {
        if events.contains(IoEvents::IN) {
            Self::Input
        } else if events.contains(IoEvents::OUT) {
            Self::Output
        } else if events.contains(IoEvents::PRI) {
            Self::Priority
        } else if events.contains(IoEvents::HUP) {
            Self::Hangup
        } else {
            Self::Error
        }
    }

    /// Corresponding Linux poll bits, separate from the signal reason code.
    fn band(self) -> i64 {
        match self {
            Self::Input => 0x41,
            Self::Output => 0x304,
            Self::Message => 0x441,
            Self::Priority => 0x82,
            Self::Hangup => 0x18,
            Self::Error => 0x8,
        }
    }
}

fn poll_info(signum: u8, fd: i32, reason: AsyncIoReason) -> RawSignal {
    let signum = SigNum::from_u8(signum);
    let code = if [SIGILL, SIGFPE, SIGSEGV, SIGBUS, SIGTRAP, SIGCHLD, SIGSYS].contains(&signum) {
        SI_SIGIO
    } else {
        reason as i32
    };
    let mut info = siginfo_t::new(signum, code);
    info.set_poll_fields(reason.band(), fd);
    RawSignal::new(info)
}

fn deliver(target: &Target, sender: Sender, signum: u8, fd: i32, reason: AsyncIoReason) {
    match target {
        Target::Thread(thread) => {
            if let Some(thread) = thread.upgrade().filter(|t| !t.is_exited()) {
                let thread = thread.as_posix_thread().unwrap();
                if sender.may_signal(thread) {
                    deliver_thread(thread, signum, fd, reason);
                }
            }
        }
        Target::Process(process) => {
            if let Some(process) = process.upgrade() {
                deliver_process(&process, sender, signum, fd, reason);
            }
        }
        Target::Group(group) => {
            if let Some(group) = group.upgrade() {
                let processes: Vec<_> = group.lock().iter().collect();
                for process in processes {
                    deliver_process(&process, sender, signum, fd, reason);
                }
            }
        }
    }
}

fn deliver_thread(
    target: &crate::process::posix_thread::PosixThread,
    signum: u8,
    fd: i32,
    reason: AsyncIoReason,
) {
    if signum != 0 {
        let signal = poll_info(signum, fd, reason);
        if check_sigpending_limit(target, &signal).is_ok() {
            target.enqueue_signal(Box::new(signal));
            return;
        }
    }
    target.enqueue_signal(Box::new(KernelSignal::new(SIGIO)));
}

fn deliver_process(process: &Process, sender: Sender, signum: u8, fd: i32, reason: AsyncIoReason) {
    if process.status().is_zombie() {
        return;
    }
    let main = process.main_thread();
    let Some(thread) = main.as_posix_thread() else {
        return;
    };
    if !sender.may_signal(thread) {
        return;
    }
    if signum != 0 {
        let signal = poll_info(signum, fd, reason);
        if check_sigpending_limit(thread, &signal).is_ok() {
            process.enqueue_signal(Box::new(signal));
            return;
        }
    }
    process.enqueue_signal(Box::new(KernelSignal::new(SIGIO)));
}

// SPDX-License-Identifier: MPL-2.0

use alloc::format;
use core::fmt::Write;

use super::TidDirOps;
use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, PerOpenFileOps, StatusFlags, mkmod},
        procfs::template::{ProcFile, ProcFileOpsByHandle},
        vfs::inode::{FileOps, Inode},
    },
    prelude::*,
    process::{
        UserNamespace, VmarSnapshot,
        credentials::capabilities::CapSet,
        posix_thread::{AsPosixThread, SleepingState, alien_access::AlienAccessMode},
        signal::{PollHandle, Pollable},
    },
    security::lsm::hooks as lsm_hooks,
    syscall::{diagnostics, syscall_name},
    thread::Thread,
    trace::kallsyms,
};

/// All views are bound to a particular thread and executable.
pub(super) struct SyscallFileOps(TidDirOps, View<()>);

#[derive(Clone, Copy)]
enum View<T> {
    // JSON is immutable across reads and seeks. Live views refresh on pread.
    History(T),
    Registers,
    WaitChannel,
    Stack,
}

impl<T> View<T> {
    fn check_access(&self, thread: &Thread) -> Result<()> {
        let mode = match self {
            Self::WaitChannel => AlienAccessMode::READ_WITH_FS_CREDS,
            Self::Stack => {
                lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                    UserNamespace::get_init_singleton().as_ref(),
                    current_thread!().as_posix_thread().unwrap(),
                    CapSet::SYS_ADMIN,
                ))?;
                AlienAccessMode::ATTACH_WITH_FS_CREDS
            }
            Self::Registers | Self::History(_) => AlienAccessMode::ATTACH_WITH_FS_CREDS,
        };
        thread
            .as_posix_thread()
            .unwrap()
            .check_alien_access_from(current_thread!().as_posix_thread().unwrap(), mode)
            .map_err(|_| errno!(EACCES, "alien access is denied"))
    }
}

impl SyscallFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone(), View::History(())), parent, mkmod!(u+r))
    }

    pub(super) fn new_syscall_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone(), View::Registers), parent, mkmod!(u+r))
    }

    pub(super) fn new_stack_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone(), View::Stack), parent, mkmod!(u+r))
    }

    pub(super) fn new_wchan_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone(), View::WaitChannel), parent, mkmod!(a+r))
    }
}

impl ProcFileOpsByHandle for SyscallFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn open(
        &self,
        access_mode: AccessMode,
        _status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        if access_mode.is_writable() {
            return Err(errno!(EACCES, "the syscall snapshot is not writable"));
        }
        let Some((thread, process)) = self.0.thread_and_process() else {
            return Err(errno!(ESRCH, "the thread does not exist"));
        };
        // As with maps/mem, exec applies credentials under the VMAR lock.
        // Lock order: process VMAR -> diagnostic state. Formatting happens
        // after the diagnostic spinlock is released.
        let vmar_guard = process.lock_vmar();
        self.1.check_access(&thread)?;
        let vm = vmar_guard.snapshot();
        let posix_thread = thread.as_posix_thread().unwrap();
        if thread.is_exited() || vmar_guard.as_ref().is_none() {
            return Err(errno!(ESRCH, "the thread has exited"));
        }
        let snapshot = match self.1 {
            View::History(()) => {
                let pid = process.pid_in(&self.0.pid_ns).ok_or(Errno::ESRCH)?;
                let tid = posix_thread
                    .tid_in(&process, &self.0.pid_ns)
                    .ok_or(Errno::ESRCH)?;
                View::History(
                    posix_thread
                        .syscall_diagnostics()
                        .snapshot(&vm, pid, tid)
                        .to_string(),
                )
            }
            View::Registers => View::Registers,
            View::WaitChannel => View::WaitChannel,
            View::Stack => View::Stack,
        };

        Ok(Box::new(SyscallFileHandle {
            thread: Arc::downgrade(&thread),
            vm,
            snapshot,
        }))
    }
}

struct SyscallFileHandle {
    // Keep the original thread identity across exec's main-thread promotion.
    thread: Weak<Thread>,
    vm: VmarSnapshot,
    snapshot: View<String>,
}

impl FileOps for SyscallFileHandle {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let Some(thread) = self.thread.upgrade() else {
            return Ok(0);
        };
        let Some(process) = thread.as_posix_thread().unwrap().weak_process().upgrade() else {
            return Ok(0);
        };
        let vmar_guard = process.lock_vmar();
        if thread.is_exited() || !vmar_guard.is_same_as(&self.vm) {
            return Ok(0);
        }
        // Recheck on every read, including cached chunks and transferred FDs.
        // Holding the VMAR lock through the copy excludes exec credential races.
        self.snapshot.check_access(&thread)?;
        let task = thread.as_posix_thread().unwrap();
        let live;
        let text = match &self.snapshot {
            View::History(text) => text,
            View::Registers => {
                live = match task.syscall_diagnostics().current_call() {
                    Some(call) => {
                        let [a, b, c, d, e, f] = call.args;
                        format!(
                            "{} {a:#x} {b:#x} {c:#x} {d:#x} {e:#x} {f:#x} {:#x} {:#x}\n",
                            call.number as i64, call.sp, call.pc
                        )
                    }
                    None => "running\n".to_string(),
                };
                &live
            }
            View::Stack => {
                // Resolve symbols from a local copy, never under the thread lock.
                // Unknown frames must not leak addresses, even on unpatched images.
                let frames = task
                    .blocked_stack()
                    .ok_or_else(|| errno!(EOPNOTSUPP, "boot with asterinas.stack_capture=1"))?;
                let mut stack = String::new();
                for pc in frames.into_iter().take_while(|pc| *pc != 0) {
                    if let Some((name, offset)) = kallsyms::lookup_with_offset((pc - 1) as u64) {
                        let _ = writeln!(stack, "[<0>] {name}+{offset:#x}");
                    } else {
                        stack.push_str("[<0>] unknown\n");
                    }
                }
                live = stack;
                &live
            }
            View::WaitChannel => {
                // Report the blocking syscall instead of a kernel address.
                live = match task.sleeping_state() {
                    SleepingState::Interruptible | SleepingState::Uninterruptible => task
                        .syscall_diagnostics()
                        .current_call()
                        .map(|call| {
                            syscall_name(call.number)
                                .trim_start_matches("SYS_")
                                .to_ascii_lowercase()
                        })
                        .unwrap_or_else(|| "0".to_string()),
                    _ => "0".to_string(),
                };
                &live
            }
        };
        let bytes = diagnostics::snapshot_slice(text.as_bytes(), offset, writer.avail());
        let mut reader = VmReader::from(bytes);
        Ok(writer.write_fallible(&mut reader).map_err(|(err, _)| err)?)
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EPERM, "the syscall snapshot is not writable"))
    }
}

impl Pollable for SyscallFileHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        IoEvents::IN & mask
    }
}

impl PerOpenFileOps for SyscallFileHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

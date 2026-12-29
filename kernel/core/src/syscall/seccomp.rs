// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::{
        credentials::capabilities::CapSet,
        posix_thread::{AsPosixThread, SeccompFilter},
        signal::{c_types::siginfo_t, constants::SIGSYS, sig_num::SigNum, signals::Signal},
    },
    security::lsm::hooks as lsm_hooks,
};

/// Seccomp modes (values of the per-thread `seccomp_mode` field).
pub(super) const SECCOMP_MODE_DISABLED: u32 = 0;
const SECCOMP_MODE_STRICT: u32 = 1;
const SECCOMP_MODE_FILTER: u32 = 2;

// --- `seccomp(2)` operations (`linux/seccomp.h`) ---
pub(super) const SECCOMP_SET_MODE_STRICT: u32 = 0;
pub(super) const SECCOMP_SET_MODE_FILTER: u32 = 1;
const SECCOMP_GET_ACTION_AVAIL: u32 = 2;

/// Synchronize a newly installed filter to all threads in the process.
const SECCOMP_FILTER_FLAG_TSYNC: u32 = 1 << 0;
const SECCOMP_FILTER_FLAG_LOG: u32 = 1 << 1;
const SECCOMP_FILTER_FLAG_SPEC_ALLOW: u32 = 1 << 2;
const SECCOMP_FILTER_FLAG_TSYNC_ESRCH: u32 = 1 << 4;

/// `si_code` value for a seccomp-generated `SIGSYS` (`asm-generic/siginfo.h`).
const SYS_SECCOMP: i32 = 1;

/// Strict mode permits only the architecture's read, write, exit and signal return.
const STRICT_ALLOWED: &[u64] = &[
    super::arch::SYS_READ,
    super::arch::SYS_WRITE,
    super::arch::SYS_EXIT,
    super::arch::SYS_RT_SIGRETURN,
];

// --- seccomp filter return values (`linux/seccomp.h`) ---
const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_LOG: u32 = 0x7ffc_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ACTION_FULL: u32 = 0xffff_0000;
const SECCOMP_RET_DATA: u32 = 0x0000_ffff;

// ELF machine number with the 64-bit and little-endian audit bits.
#[cfg(target_arch = "riscv64")]
const AUDIT_ARCH: u32 = 0xc000_00f3;
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7;
#[cfg(target_arch = "loongarch64")]
const AUDIT_ARCH: u32 = 0xc000_0102;

/// The outcome of evaluating a thread's seccomp policy for a syscall.
#[derive(Debug, PartialEq)]
pub(super) enum SeccompDecision {
    /// The syscall is allowed to proceed.
    Allow,
    /// The syscall is blocked: terminate the thread group with `SIGSYS`.
    Kill,
    /// The syscall is blocked: terminate the calling thread with `SIGSYS`.
    KillThread,
    /// Strict mode rejects the syscall with `SIGKILL` to the calling thread.
    KillStrict,
    /// Deliver a synchronous SIGSYS to the caller.
    Trap(u16),
    /// The syscall is blocked: return the given `-errno` without a signal.
    Errno(i32),
}

/// A classic BPF instruction (`struct sock_filter` in `linux/filter.h`).
use crate::util::bpf::SockFilter;

/// Returns whether the calling thread's seccomp policy blocks `syscall_number`.
///
/// Strict mode rejects any syscall outside the strict allowlist. Filter mode
/// evaluates every program in the thread's filter chain against `seccomp_data`
/// and selects the highest-precedence action. A thread with no policy always
/// allows.
pub(super) fn check(
    ctx: &Context,
    syscall_number: u64,
    args: &[u64; 6],
    instruction_pointer: usize,
) -> SeccompDecision {
    match ctx.posix_thread.seccomp_mode() {
        SECCOMP_MODE_STRICT => {
            if STRICT_ALLOWED.contains(&syscall_number) {
                SeccompDecision::Allow
            } else {
                SeccompDecision::KillStrict
            }
        }
        SECCOMP_MODE_FILTER => {
            let Some(filter) = ctx.posix_thread.seccomp_filter() else {
                return SeccompDecision::Kill;
            };
            let data = build_seccomp_data(syscall_number, args, instruction_pointer);
            seccomp_action_to_decision(run_filter_chain(&filter, &data))
        }
        _ => SeccompDecision::Allow,
    }
}

/// Builds the `seccomp_data` structure (64 bytes on riscv64) that a filter's
/// `BPF_LD | BPF_W | BPF_ABS` instructions read from.
fn build_seccomp_data(
    syscall_number: u64,
    args: &[u64; 6],
    instruction_pointer: usize,
) -> [u8; 64] {
    let mut data = [0u8; 64];
    data[0..4].copy_from_slice(&(syscall_number as i32).to_ne_bytes());
    data[4..8].copy_from_slice(&AUDIT_ARCH.to_ne_bytes());
    data[8..16].copy_from_slice(&(instruction_pointer as u64).to_ne_bytes());
    for (i, arg) in args.iter().enumerate() {
        data[16 + 8 * i..24 + 8 * i].copy_from_slice(&arg.to_ne_bytes());
    }
    data
}

/// Maps a seccomp filter return value to a [`SeccompDecision`].
fn seccomp_action_to_decision(action: u32) -> SeccompDecision {
    match action & SECCOMP_RET_ACTION_FULL {
        SECCOMP_RET_KILL_THREAD => SeccompDecision::KillThread,
        SECCOMP_RET_KILL_PROCESS => SeccompDecision::Kill,
        SECCOMP_RET_ALLOW | SECCOMP_RET_LOG => SeccompDecision::Allow,
        SECCOMP_RET_ERRNO => SeccompDecision::Errno((action & SECCOMP_RET_DATA).min(4095) as i32),
        SECCOMP_RET_TRAP => SeccompDecision::Trap((action & SECCOMP_RET_DATA) as u16),
        // KILL (thread/process), TRACE and USER_NOTIF all block the syscall
        // and deliver `SIGSYS` (there is no ptrace/user-notification support, so
        // the signal path is the closest available behaviour).
        _ => SeccompDecision::Kill,
    }
}

/// Runs a classic-BPF program against `data` and returns the `RET` value.
///
/// The interpreter is shared with socket filters (`crate::util::bpf`);
/// `seccomp_data` is read in native byte order. Any malformed or
/// out-of-bounds instruction yields `SECCOMP_RET_KILL_THREAD` (fail secure).
fn run_filter(prog: &[SockFilter], data: &[u8; 64]) -> u32 {
    crate::util::bpf::run_filter(prog, data, false).unwrap_or(SECCOMP_RET_KILL_THREAD)
}

/// Runs newest-to-oldest and selects the action with the smallest signed
/// action-only value, as Linux's `seccomp_run_filters` does. Equal-precedence
/// actions retain the newest filter's data.
fn run_filter_chain(chain: &SeccompFilter, data: &[u8; 64]) -> u32 {
    let mut selected = SECCOMP_RET_ALLOW;
    let mut current = Some(chain);
    while let Some(filter) = current {
        let action = run_filter(filter.program(), data);
        if ((action & SECCOMP_RET_ACTION_FULL) as i32)
            < ((selected & SECCOMP_RET_ACTION_FULL) as i32)
        {
            selected = action;
        }
        current = filter.parent().map(Arc::as_ref);
    }
    selected
}

/// A SIGSYS signal raised by seccomp.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SigsysSignal {
    syscall: u32,
    instruction_pointer: Vaddr,
    data: u16,
}

impl SigsysSignal {
    pub(super) const fn new(syscall: u32, instruction_pointer: Vaddr, data: u16) -> Self {
        Self {
            syscall,
            instruction_pointer,
            data,
        }
    }
}

impl Signal for SigsysSignal {
    fn num(&self) -> SigNum {
        SIGSYS
    }

    fn to_info(&self) -> siginfo_t {
        let mut info = siginfo_t::new(SIGSYS, SYS_SECCOMP);
        info.si_errno = i32::from(self.data);
        info.set_seccomp_fields(self.instruction_pointer, self.syscall as i32, AUDIT_ARCH);
        info
    }
}

pub(super) fn sys_seccomp(
    operation: u32,
    flags: u32,
    args: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!(
        "seccomp operation = {}, flags = {:#x}, args = {:#x}",
        operation, flags, args
    );

    match operation {
        SECCOMP_SET_MODE_STRICT => {
            // Strict mode takes no flags and no args.
            if flags != 0 {
                return Err(errno!(EINVAL, "seccomp strict mode takes no flags"));
            }
            if args != 0 {
                return Err(errno!(EINVAL, "seccomp strict mode takes no args"));
            }
            // Serialize seccomp policy changes with TSYNC's preflight/commit.
            let tasks = ctx.process.tasks().lock();
            if ctx.posix_thread.seccomp_mode() != SECCOMP_MODE_DISABLED {
                return Err(errno!(
                    EINVAL,
                    "cannot replace an existing seccomp policy with strict mode"
                ));
            }
            ctx.posix_thread.set_seccomp_mode(SECCOMP_MODE_STRICT);
            drop(tasks);
            Ok(SyscallReturn::Return(0))
        }
        SECCOMP_SET_MODE_FILTER => {
            const SUPPORTED_FLAGS: u32 = SECCOMP_FILTER_FLAG_TSYNC
                | SECCOMP_FILTER_FLAG_LOG
                | SECCOMP_FILTER_FLAG_SPEC_ALLOW
                | SECCOMP_FILTER_FLAG_TSYNC_ESRCH;
            if flags & !SUPPORTED_FLAGS != 0 {
                return Err(errno!(EINVAL, "unsupported seccomp filter flags"));
            }
            if (flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH) != 0
                && (flags & SECCOMP_FILTER_FLAG_TSYNC) == 0
            {
                return Err(errno!(
                    EINVAL,
                    "SECCOMP_FILTER_FLAG_TSYNC_ESRCH requires SECCOMP_FILTER_FLAG_TSYNC"
                ));
            }
            if args == 0 {
                return Err(errno!(EFAULT, "null sock_fprog pointer"));
            }

            let filters = crate::util::bpf::read_prog_from_user(ctx, args)?;

            // Linux permits installing a filter only after privileges have
            // been made non-increasing, or with CAP_SYS_ADMIN in the caller's
            // current user namespace.  The seccomp ABI reports EACCES rather
            // than the capability hook's usual EPERM on failure.
            if !ctx.posix_thread.credentials().no_new_privs()
                && lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                    ctx.thread_local.borrow_user_ns().as_ref(),
                    ctx.posix_thread,
                    CapSet::SYS_ADMIN,
                ))
                .is_err()
            {
                return Err(errno!(
                    EACCES,
                    "seccomp filter requires no_new_privs or CAP_SYS_ADMIN"
                ));
            }

            let program: Arc<[SockFilter]> = Arc::from(filters.into_boxed_slice());
            let tasks = ctx.process.tasks().lock();
            let caller_no_new_privs = ctx.posix_thread.credentials().no_new_privs();
            let caller_filter = ctx.posix_thread.seccomp_filter();
            if ctx.posix_thread.seccomp_mode() == SECCOMP_MODE_STRICT {
                return Err(errno!(
                    EINVAL,
                    "cannot install a filter after strict seccomp mode"
                ));
            }
            let Some(filter) = SeccompFilter::try_new(program, caller_filter.clone()) else {
                return Err(errno!(
                    EINVAL,
                    "seccomp filter chain exceeds MAX_INSNS_PER_PATH"
                ));
            };

            if flags & SECCOMP_FILTER_FLAG_TSYNC != 0 {
                // A sibling can catch up if its current chain is an ancestor
                // of the caller's chain. Preflight all siblings before making
                // any changes so a divergent tree produces no partial update.
                if let Some(thread) = tasks
                    .as_slice()
                    .iter()
                    .map(|task| task.as_posix_thread().unwrap())
                    .filter(|thread| thread.tid() != ctx.posix_thread.tid())
                    .find(|thread| match thread.seccomp_mode() {
                        SECCOMP_MODE_DISABLED => false,
                        SECCOMP_MODE_FILTER => !SeccompFilter::is_ancestor(
                            thread.seccomp_filter().as_ref(),
                            caller_filter.as_ref(),
                        ),
                        _ => true,
                    })
                {
                    if flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH != 0 {
                        return Err(errno!(
                            ESRCH,
                            "cannot synchronize seccomp filter to sibling"
                        ));
                    }
                    return Ok(SyscallReturn::Return(thread.tid() as _));
                }

                // Holding the task-set lock prevents concurrent clone/exit
                // from changing the synchronization set between preflight and
                // commit.  Installing a filter cannot fail after this point.
                for thread in tasks
                    .as_slice()
                    .iter()
                    .map(|task| task.as_posix_thread().unwrap())
                {
                    if caller_no_new_privs {
                        thread.set_no_new_privs();
                    }
                    thread.set_seccomp_filter(filter.clone());
                    thread.set_seccomp_mode(SECCOMP_MODE_FILTER);
                }
            } else {
                ctx.posix_thread.set_seccomp_filter(filter);
                ctx.posix_thread.set_seccomp_mode(SECCOMP_MODE_FILTER);
            }
            drop(tasks);
            Ok(SyscallReturn::Return(0))
        }
        SECCOMP_GET_ACTION_AVAIL => {
            if flags != 0 {
                return Err(errno!(EINVAL, "action queries take no flags"));
            }
            // Match the entire action. In particular, LOG currently only falls
            // through to ALLOW and must not be advertised as implemented.
            match ctx.user_space().read_val::<u32>(args)? {
                SECCOMP_RET_KILL_THREAD
                | SECCOMP_RET_KILL_PROCESS
                | SECCOMP_RET_TRAP
                | SECCOMP_RET_ERRNO
                | SECCOMP_RET_LOG
                | SECCOMP_RET_ALLOW => Ok(SyscallReturn::Return(0)),
                _ => Err(errno!(EOPNOTSUPP, "unsupported seccomp action")),
            }
        }
        _ => return Err(errno!(EINVAL, "unknown seccomp operation")),
    }
}

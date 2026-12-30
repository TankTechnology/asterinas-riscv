// SPDX-License-Identifier: MPL-2.0

//! System call handlers.

#![cfg_attr(
    any(
        target_arch = "riscv64",
        target_arch = "loongarch64",
        target_arch = "aarch64"
    ),
    expect(dead_code)
)]

pub(crate) use clock_gettime::ClockId;
use ostd::arch::cpu::context::UserContext;
pub(crate) use timer_create::create_timer_for_clock;

use crate::{cpu::LinuxAbi, prelude::*};

#[cfg_attr(target_arch = "x86_64", path = "arch/x86.rs")]
#[cfg_attr(target_arch = "riscv64", path = "arch/riscv.rs")]
#[cfg_attr(target_arch = "loongarch64", path = "arch/loongarch.rs")]
#[cfg_attr(target_arch = "aarch64", path = "arch/arm.rs")]
mod arch;

pub(crate) mod restart_syscall;
pub(crate) use arch::{SYS_RESTART_SYSCALL, syscall_name};
mod accept;
mod access;
mod adjtimex;
mod alarm;
#[cfg(target_arch = "x86_64")]
mod arch_prctl;
mod bind;
mod bpf;
mod brk;
mod capget;
mod capset;
mod chdir;
mod chmod;
mod chown;
mod chroot;
mod clock_gettime;
mod clock_settime;
mod clone;
mod close;
mod connect;
mod constants;
mod copy_file_range;
pub(crate) mod diagnostics;
mod dup;
mod epoll;
mod eventfd;
mod execve;
mod exit;
mod exit_group;
mod fadvise64;
mod fallocate;
mod fanotify;
mod fcntl;
mod flock;
mod fork;
mod fsconfig;
mod fsmount;
mod fsopen;
mod fspick;
mod fsync;
mod futex;
mod get_ioprio;
mod get_priority;
mod get_robust_list;
mod getcpu;
mod getcwd;
mod getdents64;
mod getegid;
mod geteuid;
mod getgid;
mod getgroups;
mod getpeername;
mod getpgid;
mod getpgrp;
mod getpid;
mod getppid;
mod getrandom;
mod getresgid;
mod getresuid;
mod getrusage;
mod getsid;
mod getsockname;
mod getsockopt;
mod gettid;
mod gettimeofday;
mod getuid;
mod getxattr;
mod inotify;
mod io_uring;
mod ioctl;
mod kcmp;
mod keyctl;
mod kill;
mod landlock;
mod link;
mod listen;
mod listmount;
mod listxattr;
mod lseek;
mod madvise;
mod membarrier;
mod memfd_create;
mod mincore;
mod mkdir;
mod mknod;
mod mlock;
mod mmap;
mod mount;
mod mount_setattr;
mod move_mount;
mod mprotect;
mod mq;
mod mremap;
mod msg_queue;
mod msync;
mod munmap;
mod name_to_handle_at;
mod nanosleep;
mod open;
pub(crate) use open::create_core;
mod open_tree;
mod openat2;
mod pause;
mod perf_event_open;
mod personality;
mod pidfd_getfd;
mod pidfd_open;
mod pidfd_send_signal;
mod pipe;
mod pivot_root;
mod poll;
mod ppoll;
mod prctl;
mod pread64;
mod preadv;
mod prlimit64;
mod process_madvise;
mod process_vm;
mod pselect6;
mod ptrace;
mod pwrite64;
mod pwritev;
mod quotactl;
mod read;
mod readahead;
mod readlink;
mod reboot;
mod recvfrom;
mod recvmmsg;
mod recvmsg;
mod removexattr;
mod rename;
#[cfg(target_arch = "riscv64")]
mod riscv_flush_icache;
#[cfg(target_arch = "riscv64")]
mod riscv_hwprobe;
mod rmdir;
mod rseq;
mod rt_sigaction;
mod rt_sigpending;
mod rt_sigprocmask;
mod rt_sigreturn;
mod rt_sigsuspend;
mod rt_sigtimedwait;
mod sched_affinity;
mod sched_get_priority_max;
mod sched_get_priority_min;
mod sched_getattr;
mod sched_getparam;
mod sched_getscheduler;
mod sched_rr_get_interval;
mod sched_set;
mod sched_setattr;
mod sched_setparam;
mod sched_setscheduler;
mod sched_yield;
mod seccomp;
mod select;
mod semctl;
mod semget;
mod semop;
mod sendfile;
mod sendmmsg;
mod sendmsg;
mod sendto;
mod set_ioprio;
mod set_priority;
mod set_robust_list;
mod set_tid_address;
mod setdomainname;
mod setfsgid;
mod setfsuid;
mod setgid;
mod setgroups;
mod sethostname;
mod setitimer;
mod setns;
mod setpgid;
mod setregid;
mod setresgid;
mod setresuid;
mod setreuid;
mod setsid;
mod setsockopt;
mod settimeofday;
mod setuid;
mod setxattr;
mod shmat;
mod shmctl;
mod shmdt;
mod shmget;
mod shutdown;
mod sigaltstack;
mod signalfd;
mod sigqueueinfo;
mod socket;
mod socketpair;
mod splice;
mod stat;
mod statfs;
mod statmount;
mod statx;
mod symlink;
mod sync;
mod sync_file_range;
mod sysinfo;
mod syslog;
mod tgkill;
mod time;
mod timer_create;
mod timer_settime;
mod timerfd_create;
mod timerfd_gettime;
mod timerfd_settime;
mod times;
mod truncate;
mod umask;
mod umount;
mod uname;
mod unlink;
mod unshare;
mod utimens;
mod vhangup;
mod wait4;
mod waitid;
mod write;

/// This macro is used to define syscall handler.
/// The first param is the number of parameters,
/// The second param is the function name of syscall handler,
/// The third is optional, means the args(if parameter number > 0),
/// The fourth is optional, means if cpu ctx is required.
macro_rules! syscall_handler {
    (0, $fn_name: ident, $args: ident, $ctx: expr) => {
        $fn_name($ctx)
    };
    (0, $fn_name: ident, $args: ident, $ctx: expr, $user_ctx: expr) => {
        $fn_name($ctx, $user_ctx)
    };

    (1, $fn_name: ident, $args: ident, $ctx: expr) => {
        $fn_name($args[0] as _, $ctx)
    };
    (1, $fn_name: ident, $args: ident, $ctx: expr, $user_ctx: expr) => {
        $fn_name($args[0] as _, $ctx, $user_ctx)
    };

    (2, $fn_name: ident, $args: ident, $ctx: expr) => {
        $fn_name($args[0] as _, $args[1] as _, $ctx)
    };
    (2, $fn_name: ident, $args: ident, $ctx: expr, $user_ctx: expr) => {
        $fn_name($args[0] as _, $args[1] as _, $ctx, $user_ctx)
    };

    (3, $fn_name: ident, $args: ident, $ctx: expr) => {
        $fn_name($args[0] as _, $args[1] as _, $args[2] as _, $ctx)
    };
    (3, $fn_name: ident, $args: ident, $ctx: expr, $user_ctx: expr) => {
        $fn_name($args[0] as _, $args[1] as _, $args[2] as _, $ctx, $user_ctx)
    };

    (4, $fn_name: ident, $args: ident, $ctx: expr) => {
        $fn_name(
            $args[0] as _,
            $args[1] as _,
            $args[2] as _,
            $args[3] as _,
            $ctx,
        )
    };
    (4, $fn_name: ident, $args: ident, $ctx: expr, $user_ctx: expr) => {
        $fn_name(
            $args[0] as _,
            $args[1] as _,
            $args[2] as _,
            $args[3] as _,
            $ctx,
            $user_ctx,
        )
    };

    (5, $fn_name: ident, $args: ident, $ctx: expr) => {
        $fn_name(
            $args[0] as _,
            $args[1] as _,
            $args[2] as _,
            $args[3] as _,
            $args[4] as _,
            $ctx,
        )
    };
    (5, $fn_name: ident, $args: ident, $ctx: expr, $user_ctx: expr) => {
        $fn_name(
            $args[0] as _,
            $args[1] as _,
            $args[2] as _,
            $args[3] as _,
            $args[4] as _,
            $ctx,
            $user_ctx,
        )
    };

    (6, $fn_name: ident, $args: ident, $ctx: expr) => {
        $fn_name(
            $args[0] as _,
            $args[1] as _,
            $args[2] as _,
            $args[3] as _,
            $args[4] as _,
            $args[5] as _,
            $ctx,
        )
    };
    (6, $fn_name: ident, $args: ident, $ctx: expr, $user_ctx: expr) => {
        $fn_name(
            $args[0] as _,
            $args[1] as _,
            $args[2] as _,
            $args[3] as _,
            $args[4] as _,
            $args[5] as _,
            $ctx,
            $user_ctx,
        )
    };
}

macro_rules! dispatch_fn_inner {
    ( $args: ident, $ctx: ident, $user_ctx: ident, $handler: ident ( args[ .. $cnt: tt ] ) ) => {
        $crate::syscall::syscall_handler!($cnt, $handler, $args, $ctx)
    };
    ( $args: ident, $ctx: ident, $user_ctx: ident, $handler: ident ( args[ .. $cnt: tt ] , &user_ctx ) ) => {
        $crate::syscall::syscall_handler!($cnt, $handler, $args, $ctx, &$user_ctx)
    };
    ( $args: ident, $ctx: ident, $user_ctx: ident, $handler: ident ( args[ .. $cnt: tt ] , &mut user_ctx ) ) => {
        // `$user_ctx` is already of type `&mut ostd::cpu::UserContext`,
        // so no need to take `&mut` again
        $crate::syscall::syscall_handler!($cnt, $handler, $args, $ctx, $user_ctx)
    };
}

macro_rules! impl_syscall_nums_and_dispatch_fn {
    // $args, $user_ctx, and $dispatcher_name are needed since Rust macro is hygienic
    ( $( $name: ident = $num: literal => $handler: ident $args: tt );* $(;)? ) => {
        // First, define the syscall numbers
        $(
            pub(crate) const $name: u64 = $num;
        )*

        pub(crate) fn syscall_name(number: u64) -> &'static str {
            match number {
                $( $num => stringify!($name), )*
                _ => "SYS_UNKNOWN",
            }
        }

        // Then, define the dispatcher function
        pub(crate) fn syscall_dispatch(
            syscall_number: u64,
            args: [u64; 6],
            ctx: &crate::context::Context,
            user_ctx: &mut ostd::arch::cpu::context::UserContext,
        ) -> $crate::prelude::Result<$crate::syscall::SyscallReturn> {
            match syscall_number {
                $(
                    $num => {
                        $crate::syscall::log_syscall_entry!($name);
                        $crate::syscall::dispatch_fn_inner!(args, ctx, user_ctx, $handler $args)
                    }
                )*
                _ => {
                    ostd::debug!("Unimplemented syscall number: {}", syscall_number);
                    Err($crate::errno!(
                        ENOSYS,
                        "syscall was unimplemented"
                    ))
                }
            }
        }
    }
}

// Export macros to sub-modules
use dispatch_fn_inner;
use impl_syscall_nums_and_dispatch_fn;
use syscall_handler;

struct SyscallArgument {
    syscall_number: u64,
    args: [u64; 6],
}

/// Syscall return
#[derive(Clone, Copy, Debug)]
enum SyscallReturn {
    /// return isize, this value will be used to set rax
    Return(isize),
    /// does not need to set rax
    NoReturn,
}

impl SyscallArgument {
    fn new_from_context(user_ctx: &UserContext) -> Self {
        let syscall_number = user_ctx.syscall_num() as u64;
        let args = user_ctx.syscall_args().map(|x| x as u64);
        Self {
            syscall_number,
            args,
        }
    }
}

#[inline(always)]
pub(crate) fn handle_syscall(ctx: &Context, user_ctx: &mut UserContext) {
    use crate::trace::{
        events::{
            ftrace::FUNCTION,
            syscall::{SYS_ENTER, SYS_EXIT},
        },
        records_pid,
    };

    let nr = user_ctx.syscall_num() as u64;
    if nr != SYS_RESTART_SYSCALL {
        ctx.thread_local.restart_block().take();
    }

    // Fast path: no seccomp, no diagnostics, no syscall/function tracepoints.
    if ctx.posix_thread.seccomp_mode() == seccomp::SECCOMP_MODE_DISABLED
        && !diagnostics::is_enabled()
        && !SYS_ENTER.enabled()
        && !SYS_EXIT.enabled()
        && !FUNCTION.enabled()
    {
        let args = user_ctx.syscall_args().map(|x| x as u64);
        match arch::syscall_dispatch(nr, args, ctx, user_ctx) {
            Ok(SyscallReturn::Return(return_value)) => {
                user_ctx.set_syscall_ret(return_value as usize);
            }
            Ok(SyscallReturn::NoReturn) => {
                ctx.thread_local.set_orig_syscall_ret(None);
            }
            Err(err) => {
                debug!("syscall return error: {:?}", err);
                let errno = err.error() as i32;
                user_ctx.set_syscall_ret((-errno) as usize);
            }
        }
        return;
    }

    crate::trace::function_entry("handle_syscall");
    let syscall_frame = SyscallArgument::new_from_context(user_ctx);
    diagnostics::enter(ctx, nr, syscall_frame.args, user_ctx);
    if ctx.posix_thread.seccomp_mode() != seccomp::SECCOMP_MODE_DISABLED {
        use ostd::user::UserContextApi;

        use crate::process::{
            TermStatus,
            posix_thread::{do_exit, do_exit_group},
            signal::{
                constants::{SIGKILL, SIGSYS},
                signals::Signal,
            },
        };
        let ip = user_ctx.instruction_pointer();
        match seccomp::check(ctx, nr, &syscall_frame.args, ip) {
            seccomp::SeccompDecision::Allow => {}
            seccomp::SeccompDecision::Kill => {
                do_exit_group(TermStatus::Killed(SIGSYS), ctx, user_ctx);
                return;
            }
            seccomp::SeccompDecision::KillThread => {
                do_exit(TermStatus::Killed(SIGSYS), ctx, user_ctx);
                return;
            }
            seccomp::SeccompDecision::KillStrict => {
                do_exit(TermStatus::Killed(SIGKILL), ctx, user_ctx);
                return;
            }
            seccomp::SeccompDecision::Trap(data) => {
                diagnostics::complete(ctx, diagnostics::Outcome::NoReturn);
                let signal = seccomp::SigsysSignal::new(nr as u32, ip, data);
                crate::process::signal::deliver_seccomp_trap(ctx, user_ctx, signal.to_info());
                return;
            }
            seccomp::SeccompDecision::Errno(errno) => {
                diagnostics::complete(ctx, diagnostics::Outcome::Error(-errno as isize));
                user_ctx.set_syscall_ret((-errno) as usize);
                return;
            }
        }
    }
    if SYS_ENTER.enabled() && records_pid(ctx.process.pid()) {
        SYS_ENTER.trace(
            ctx.process.pid(),
            ctx.posix_thread.tid(),
            [nr, 0, 0],
            format_args!("nr={}", nr),
        );
    }
    let syscall_return = arch::syscall_dispatch(
        syscall_frame.syscall_number,
        syscall_frame.args,
        ctx,
        user_ctx,
    );

    match syscall_return {
        Ok(return_value) => {
            if let SyscallReturn::Return(return_value) = return_value {
                diagnostics::complete(ctx, diagnostics::Outcome::Return(return_value));
                user_ctx.set_syscall_ret(return_value as usize);
            } else {
                diagnostics::complete(ctx, diagnostics::Outcome::NoReturn);
                // A restored user register (e.g. after rt_sigreturn) may
                // numerically resemble an internal restart code.
                ctx.thread_local.set_orig_syscall_ret(None);
            }
        }
        Err(err) => {
            debug!("syscall return error: {:?}", err);
            let errno = err.error() as i32;
            diagnostics::complete(ctx, diagnostics::Outcome::Error(-errno as isize));
            user_ctx.set_syscall_ret((-errno) as usize)
        }
    }
    if SYS_EXIT.enabled() && records_pid(ctx.process.pid()) {
        let ret = user_ctx.syscall_ret() as isize;
        SYS_EXIT.trace(
            ctx.process.pid(),
            ctx.posix_thread.tid(),
            [nr, ret as u64, 0],
            format_args!("nr={} ret={}", nr, ret),
        );
    }
}

macro_rules! log_syscall_entry {
    ($syscall_name: tt) => {
        if ostd::log_enabled!(ostd::log::Level::Debug) {
            let syscall_name_str = stringify!($syscall_name);
            let pid = $crate::current!().pid();
            let tid = {
                use $crate::process::posix_thread::AsPosixThread;
                $crate::context::current_thread!()
                    .as_posix_thread()
                    .unwrap()
                    .tid()
            };
            ostd::debug!(
                "[pid={}][tid={}][id={}][{}]",
                pid,
                tid,
                $syscall_name,
                syscall_name_str
            );
        }
    };
}

use log_syscall_entry;

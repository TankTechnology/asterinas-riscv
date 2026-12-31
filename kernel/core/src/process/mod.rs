// SPDX-License-Identifier: MPL-2.0

mod clone;
pub mod credentials;
mod execve;
mod exit;
mod io_accounting;
mod kill;
mod namespace;
mod pid_file;
pub(crate) mod pid_table;
pub mod posix_thread;
#[expect(clippy::module_inception)]
mod process;
mod process_filter;
mod process_vm;
mod program_loader;
pub(crate) mod rlimit;
pub mod signal;
mod stats;
mod status;
pub(crate) mod sync;
pub(crate) mod task_set;
mod term_status;
mod wait;

pub(crate) use clone::{CloneArgs, CloneFlags, clone_child};
pub(crate) use credentials::{Credentials, Gid, Uid};
pub(crate) use execve::do_execve;
pub(crate) use io_accounting::{IoCounts, block_io_kib};
pub(crate) use kill::{kill, kill_all, kill_group, kill_group_members, kill_process, tgkill};
pub use namespace::user_ns::UserNamespace;
pub(crate) use namespace::{
    nsproxy::{ContextSetNsAdminApi, NsProxy, NsProxyBuilder, check_unsupported_ns_flags},
    pid_ns::{PidNamespace, SavedPid},
    unshare::ContextUnshareAdminApi,
    user_ns::{IdMap, IdMapExtent},
};
pub(crate) use pid_file::PidFile;
pub use process::Process;
pub(crate) use process::{
    ExitCode, INIT_PROCESS_PID, JobControl, Pgid, Pid, ProcessGroup, ReapedChildrenStats, Session,
    Sid, Terminal, broadcast_signal_async, enqueue_signal_async, enqueue_signal_async_if,
    spawn_init_process, vm_checkpoint,
};
pub(crate) use process_filter::ProcessFilter;
pub(crate) use process_vm::{INIT_STACK_SIZE, LockedHeap, ProcessVm, VmarSnapshot};
pub(crate) use program_loader::{ShebangScriptPath, UndetectedExecutable};
pub(crate) use rlimit::ResourceType;
pub(crate) use stats::{UsageCounts, collect_process_creation_count, page_fault_counts};
pub(crate) use term_status::TermStatus;
pub(crate) use wait::{WaitOptions, WaitStatus, do_wait, family_usage_counts};

pub(super) fn init() {
    posix_thread::futex::init();
    stats::init();
}

pub(super) fn init_on_each_cpu() {
    process::init_on_each_cpu();
}

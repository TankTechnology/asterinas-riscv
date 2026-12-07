// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicU32, AtomicU64};

#[cfg(target_arch = "x86_64")]
use ostd::arch::cpu::context::{FsBase, GsBase};
use ostd::{
    arch::cpu::context::{FpuContext, UserContext},
    cpu::CpuSet,
    sync::RwArc,
    task::Task,
};
use spin::Once;

use super::{IoContext, PosixThread, SeccompFilter, ThreadLocal};
use crate::{
    fs::{file::file_table::FileTable, thread_info::ThreadFsInfo},
    ipc::semaphore::system_v::undo::SemUndo,
    prelude::*,
    process::{
        Credentials, NsProxy, Process, UserNamespace,
        posix_thread::{name::ThreadName, thread_local::SuppUserContext},
        process::timer_manager::CpuTimeAccounting,
        signal::{sig_mask::AtomicSigMask, sig_queues::SigQueues},
    },
    sched::{Nice, SchedAttr, SchedPolicy},
    thread::{Thread, Tid, task},
    time::{TimerManager, clocks::ProfClock},
    vm::vmar::VmarHandle,
};

/// The builder to build a POSIX thread
pub struct PosixThreadBuilder {
    // The essential part
    tid: Tid,
    thread_name: ThreadName,
    user_ctx: Box<UserContext>,
    process: Weak<Process>,
    credentials: Credentials,
    vmar: VmarHandle,

    // Optional part
    set_child_tid: Vaddr,
    clear_child_tid: Vaddr,
    file_table: Option<RwArc<FileTable>>,
    fs: Option<Arc<ThreadFsInfo>>,
    sig_mask: AtomicSigMask,
    sig_queues: SigQueues,
    cpu_affinity: CpuSet,
    sched_policy: SchedPolicy,
    inherited_nice: Option<Nice>,
    supp_user_context: SuppUserContext,
    user_ns: Option<Arc<UserNamespace>>,
    ns_proxy: Option<Arc<NsProxy>>,
    personality: u32,
    sem_undo: SemUndo,
    io_context: IoContext,
    default_timer_slack_ns: u64,
    seccomp_mode: u32,
    seccomp_filter: Option<Arc<SeccompFilter>>,
}

impl PosixThreadBuilder {
    pub fn new(
        tid: Tid,
        thread_name: ThreadName,
        user_ctx: Box<UserContext>,
        credentials: Credentials,
        vmar: VmarHandle,
    ) -> Self {
        Self {
            tid,
            thread_name,
            user_ctx,
            process: Weak::new(),
            credentials,
            vmar,
            set_child_tid: 0,
            clear_child_tid: 0,
            file_table: None,
            fs: None,
            sig_mask: AtomicSigMask::new_empty(),
            sig_queues: SigQueues::new(),
            cpu_affinity: CpuSet::new_full(),
            sched_policy: SchedPolicy::Fair(Nice::default()),
            inherited_nice: None,
            supp_user_context: SuppUserContext::new(),
            user_ns: None,
            ns_proxy: None,
            personality: 0,
            sem_undo: SemUndo::default(),
            io_context: IoContext::default(),
            default_timer_slack_ns: 50_000, // 50 usec default slack
            seccomp_mode: 0,
            seccomp_filter: None,
        }
    }

    pub fn process(mut self, process: Weak<Process>) -> Self {
        self.process = process;
        self
    }

    pub(crate) fn io_context(mut self, io_context: IoContext) -> Self {
        self.io_context = io_context;
        self
    }

    pub fn set_child_tid(mut self, set_child_tid: Vaddr) -> Self {
        self.set_child_tid = set_child_tid;
        self
    }

    pub fn clear_child_tid(mut self, clear_child_tid: Vaddr) -> Self {
        self.clear_child_tid = clear_child_tid;
        self
    }

    pub fn file_table(mut self, file_table: RwArc<FileTable>) -> Self {
        self.file_table = Some(file_table);
        self
    }

    pub fn fs(mut self, fs: Arc<ThreadFsInfo>) -> Self {
        self.fs = Some(fs);
        self
    }

    pub fn sig_mask(mut self, sig_mask: AtomicSigMask) -> Self {
        self.sig_mask = sig_mask;
        self
    }

    pub fn cpu_affinity(mut self, cpu_affinity: CpuSet) -> Self {
        self.cpu_affinity = cpu_affinity;
        self
    }

    pub fn fpu_context(self, fpu_context: FpuContext) -> Self {
        Self {
            supp_user_context: self.supp_user_context.with_fpu_context(fpu_context),
            ..self
        }
    }

    #[cfg(target_arch = "x86_64")]
    pub fn fs_base(self, fs_base: FsBase) -> Self {
        Self {
            supp_user_context: self.supp_user_context.with_fs_base(fs_base),
            ..self
        }
    }

    #[cfg(target_arch = "x86_64")]
    pub fn gs_base(self, gs_base: GsBase) -> Self {
        Self {
            supp_user_context: self.supp_user_context.with_gs_base(gs_base),
            ..self
        }
    }

    pub fn user_ns(mut self, user_ns: Arc<UserNamespace>) -> Self {
        self.user_ns = Some(user_ns);
        self
    }

    pub fn ns_proxy(mut self, ns_proxy: Arc<NsProxy>) -> Self {
        self.ns_proxy = Some(ns_proxy);
        self
    }

    pub(crate) fn personality(mut self, personality: u32) -> Self {
        self.personality = personality;
        self
    }

    pub(crate) fn sem_undo(mut self, sem_undo: SemUndo) -> Self {
        self.sem_undo = sem_undo;
        self
    }

    pub fn default_timer_slack_ns(mut self, slack_ns: u64) -> Self {
        self.default_timer_slack_ns = slack_ns;
        self
    }

    pub fn seccomp_mode(mut self, seccomp_mode: u32) -> Self {
        self.seccomp_mode = seccomp_mode;
        self
    }

    pub fn seccomp_filter(mut self, seccomp_filter: Option<Arc<SeccompFilter>>) -> Self {
        self.seccomp_filter = seccomp_filter;
        self
    }

    pub fn inherit_scheduling(mut self, parent: &SchedAttr) -> Self {
        let (policy, nice) = parent.fork_child_policy();
        self.sched_policy = policy;
        self.inherited_nice = Some(nice);
        self
    }

    pub fn build(self) -> Arc<Task> {
        let Self {
            tid,
            user_ctx,
            process,
            credentials,
            vmar,
            thread_name,
            set_child_tid,
            clear_child_tid,
            file_table,
            fs,
            sig_mask,
            sig_queues,
            cpu_affinity,
            sched_policy,
            inherited_nice,
            supp_user_context,
            user_ns,
            ns_proxy,
            personality,
            sem_undo,
            io_context,
            default_timer_slack_ns,
            seccomp_mode,
            seccomp_filter,
        } = self;

        let file_table = file_table.unwrap_or_else(FileTable::new);

        assert_eq!(user_ns.is_none(), ns_proxy.is_none());
        let user_ns = user_ns.unwrap_or_else(|| UserNamespace::get_init_singleton().clone());
        let ns_proxy = ns_proxy.unwrap_or_else(|| NsProxy::get_init_singleton().clone());

        let fs = fs
            .unwrap_or_else(|| Arc::new(ThreadFsInfo::new(ns_proxy.mnt_ns().new_path_resolver())));

        Arc::new_cyclic(|weak_task| {
            let posix_thread = {
                let prof_clock = ProfClock::new();
                let virtual_timer_manager = TimerManager::new(prof_clock.user_clock().clone());
                let prof_timer_manager = TimerManager::new(prof_clock.clone());

                PosixThread {
                    process,
                    task: weak_task.clone(),
                    tid: AtomicU32::new(tid),
                    name: Mutex::new(thread_name),
                    credentials,
                    fs: RwMutex::new(fs.clone()),
                    file_table: Mutex::new(Some(file_table.clone_ro())),
                    sig_mask,
                    sig_queues,
                    selected_stop: Mutex::new(Default::default()),
                    group_stop_participant: Mutex::new(Default::default()),
                    signalled_waker: SpinLock::new(None),
                    prof_clock,
                    process_cpu_clocks: Once::new(),
                    cpu_time_mode: core::sync::atomic::AtomicU8::new(
                        crate::process::CpuTimeMode::Kernel as u8,
                    ),
                    cpu_time_accounting: SpinLock::new(CpuTimeAccounting::new()),
                    syscall_diagnostics: Default::default(),
                    virtual_timer_manager,
                    prof_timer_manager,
                    io_context,
                    ns_proxy: Mutex::new(Some(ns_proxy.clone())),
                    timer_slack_ns: AtomicU64::new(default_timer_slack_ns),
                    default_timer_slack_ns: AtomicU64::new(default_timer_slack_ns),
                    tracee_status: Once::new(),
                    tracees: Once::new(),
                    exit_code: AtomicU32::new(0),
                    personality: AtomicU32::new(personality),
                    sem_undo,
                    seccomp_mode: AtomicU32::new(seccomp_mode),
                    seccomp_filter: Mutex::new(seccomp_filter),
                }
            };

            let thread = Arc::new(Thread::new(
                weak_task.clone(),
                posix_thread,
                cpu_affinity,
                sched_policy,
            ));

            if let Some(nice) = inherited_nice {
                thread
                    .sched_attr()
                    .set_nice(nice, |_| Ok::<_, core::convert::Infallible>(()))
                    .unwrap();
            }
            let thread_local = ThreadLocal::new(
                set_child_tid,
                clear_child_tid,
                vmar,
                file_table,
                fs,
                supp_user_context,
                user_ns,
                ns_proxy,
            );

            task::create_new_user_task(user_ctx, thread, thread_local)
        })
    }
}

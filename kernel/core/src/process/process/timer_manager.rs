// SPDX-License-Identifier: MPL-2.0

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};

use id_alloc::IdAlloc;
use ostd::{cpu::PrivilegeLevel, irq::InterruptLevel, sync::Mutex, timer};
use spin::Once;

use super::Process;
use crate::{
    fs::cgroupfs::{CpuStatKind, charge_cpu_time},
    process::{
        posix_thread::AsPosixThread,
        signal::{
            constants::{SIGALRM, SIGPROF, SIGVTALRM},
            sig_num::SigNum,
            signals::kernel::KernelSignal,
        },
    },
    thread::{
        Thread,
        work_queue::{submit_work_item, work_item::WorkItem},
    },
    time::{
        Timer, TimerManager,
        clocks::{ProfClock, RealTimeClock},
        timer::{TimerFn, TimerGuard},
        timer_t,
    },
};

/// Updates the CPU time recorded in the CPU clocks of current Process.
///
/// This function will be invoked at the system timer interrupt, and
/// invoke the callbacks of expired timers which are based on the updated
/// CPU clock.
fn update_cpu_time() {
    // Retrieve some info about the timer interrupt
    let is_kernel_interrupted = {
        let interrupt_level = InterruptLevel::current();
        let InterruptLevel::L1(cpu_priv_at_irq) = interrupt_level else {
            // We are at the interrupt level 2.
            // This means that bottom half of IRQ handling is interrupted.
            // We should not count this time slice on the head of the current task.
            return;
        };
        cpu_priv_at_irq == PrivilegeLevel::Kernel
    };

    // Retrieve some info about the current task
    let Some(current_thread) = Thread::current() else {
        return;
    };
    let Some(posix_thread) = current_thread.as_posix_thread() else {
        return;
    };
    let Some(process) = posix_thread.weak_process().upgrade() else {
        // FIXME: A POSIX thread should have a process but we can have a
        // `None` here.
        return;
    };

    let timer_manager = process.timer_manager();
    posix_thread
        .cpu_time
        .flush(&ostd::irq::disable_local(), posix_thread);

    check_cpu_limit(&process);

    // Cgroup statistics still count periodic samples. Both user and kernel
    // intervals may have accumulated since the last tick.
    if is_kernel_interrupted {
        charge_cpu_time(&process, CpuStatKind::System);
    } else {
        charge_cpu_time(&process, CpuStatKind::User);
    }
    timer_manager.process_expired_timers();
    posix_thread.process_expired_timers();
}

// Queue at most one notification per consumed CPU second across all CPUs.
// Signal delivery itself must run outside interrupt context.
fn check_cpu_limit(process: &Arc<Process>) {
    use core::sync::atomic::Ordering;

    use crate::{
        process::{
            ResourceType,
            signal::constants::{SIGKILL, SIGXCPU},
        },
        time::Clock,
    };
    let limit = process
        .resource_limits()
        .get_rlimit(ResourceType::RLIMIT_CPU);
    if limit.get_cur() == u64::MAX {
        return;
    }
    let Some(limits) = limit.try_snapshot() else {
        return;
    };
    let secs = process.prof_clock().read_time().as_secs();
    if secs < limits.cur.max(1) {
        return;
    }
    let hard = secs >= limits.max;
    let next = if hard { u64::MAX } else { secs };
    if process.cpu_signal_second.fetch_max(next, Ordering::Relaxed) < next {
        super::enqueue_signal_async(
            Arc::downgrade(process),
            if hard { SIGKILL } else { SIGXCPU },
        );
    }
}

/// Registers a function to update the CPU clock in processes and
/// threads during the system timer interrupt.
pub(super) fn init_on_each_cpu() {
    timer::register_callback_on_cpu(update_cpu_time);
}

/// Represents timer resources and utilities for a POSIX process.
pub(crate) struct PosixTimerManager {
    prof_clock: Arc<ProfClock>,
    process_ref: Weak<Process>,
    /// A real-time countdown timer, measuring in wall clock time.
    alarm_timer: Once<Arc<Timer>>,
    /// A timer based on user CPU clock.
    virtual_timer: Once<Arc<Timer>>,
    /// A timer based on the profiling clock.
    prof_timer: Once<Arc<Timer>>,
    /// An ID allocator to allocate unique timer IDs.
    id_allocator: Once<Mutex<IdAlloc>>,
    /// A container managing all POSIX timers created by `timer_create()` syscall
    /// within the process context.
    posix_timers: Mutex<Vec<Option<Arc<Timer>>>>,
}

fn create_process_timer_callback(
    process_ref: &Weak<Process>,
    signum: SigNum,
) -> impl Fn(TimerGuard) + 'static {
    let current_process = process_ref.clone();
    let sent_signal = move || {
        let signal = KernelSignal::new(signum);
        if let Some(process) = current_process.upgrade() {
            process.enqueue_signal(Box::new(signal));
        }
    };

    let work_func = Box::new(sent_signal);
    let work_item = WorkItem::new(work_func);

    move |_guard: TimerGuard| {
        submit_work_item(
            work_item.clone(),
            crate::thread::work_queue::WorkPriority::High,
        );
    }
}

impl PosixTimerManager {
    const MAX_NUM_OF_POSIX_TIMERS: usize = 10000;

    pub(super) fn new(prof_clock: &Arc<ProfClock>, process_ref: &Weak<Process>) -> Self {
        const { assert!(Self::MAX_NUM_OF_POSIX_TIMERS <= timer_t::MAX as usize) };

        Self {
            prof_clock: prof_clock.clone(),
            process_ref: process_ref.clone(),
            alarm_timer: Once::new(),
            virtual_timer: Once::new(),
            prof_timer: Once::new(),
            id_allocator: Once::new(),
            posix_timers: Mutex::new(Vec::new()),
        }
    }

    /// Processes expired virtual and profiling timers if either has been created.
    fn process_expired_timers(&self) {
        if let Some(virtual_timer) = self.virtual_timer.get() {
            virtual_timer.timer_manager().process_expired_timers();
        }
        if let Some(prof_timer) = self.prof_timer.get() {
            prof_timer.timer_manager().process_expired_timers();
        }
    }

    /// Gets the alarm timer of the corresponding process.
    pub(crate) fn alarm_timer(&self) -> &Arc<Timer> {
        self.alarm_timer.call_once(|| {
            RealTimeClock::timer_manager()
                .create_timer(create_process_timer_callback(&self.process_ref, SIGALRM))
        })
    }

    /// Gets the virtual timer of the corresponding process.
    pub(crate) fn virtual_timer(&self) -> &Arc<Timer> {
        self.virtual_timer.call_once(|| {
            TimerManager::new(self.prof_clock.user_clock().clone())
                .create_timer(create_process_timer_callback(&self.process_ref, SIGVTALRM))
        })
    }

    /// Gets the profiling timer of the corresponding process.
    pub(crate) fn prof_timer(&self) -> &Arc<Timer> {
        self.prof_timer.call_once(|| {
            TimerManager::new(self.prof_clock.clone())
                .create_timer(create_process_timer_callback(&self.process_ref, SIGPROF))
        })
    }

    /// Creates a timer based on the profiling CPU clock of the current process.
    pub(crate) fn create_prof_timer<F: TimerFn>(&self, func: F) -> Arc<Timer<F>> {
        self.prof_timer().timer_manager().create_timer(func)
    }

    /// Creates a timer based on the user CPU clock of the current process.
    pub(crate) fn create_virtual_timer<F: TimerFn>(&self, func: F) -> Arc<Timer<F>> {
        self.virtual_timer().timer_manager().create_timer(func)
    }

    fn id_allocator(&self) -> &Mutex<IdAlloc> {
        self.id_allocator
            .call_once(|| Mutex::new(IdAlloc::with_capacity(Self::MAX_NUM_OF_POSIX_TIMERS)))
    }

    /// Adds a POSIX timer to the managed `posix_timers`, and allocate a timer ID for this timer.
    /// Returns the timer ID, or `None` if allocation failed.
    pub(crate) fn add_posix_timer(&self, posix_timer: Arc<Timer>) -> Option<timer_t> {
        let mut timers = self.posix_timers.lock();
        // Holding the lock of `posix_timers` is required to operate the `id_allocator`.
        let timer_id = self.id_allocator().lock().alloc()?;
        if timers.len() <= timer_id {
            timers.resize(timer_id + 1, None);
        }
        // The ID allocated is not used by any other timers so this index in `timers`
        // must be `None`.
        timers[timer_id] = Some(posix_timer);
        Some(timer_id as timer_t)
    }

    /// Finds a POSIX timer by the input `timer_id`.
    pub(crate) fn find_posix_timer(&self, timer_id: timer_t) -> Option<Arc<Timer>> {
        let timer_id = timer_id as usize;
        let timers = self.posix_timers.lock();
        if timer_id >= timers.len() {
            return None;
        }

        timers[timer_id].clone()
    }

    /// Removes the POSIX timer with the ID `timer_id`.
    pub(crate) fn remove_posix_timer(&self, timer_id: timer_t) -> Option<Arc<Timer>> {
        let timer_id = timer_id as usize;
        let mut timers = self.posix_timers.lock();
        if timer_id >= timers.len() {
            return None;
        }

        let timer = timers[timer_id].take();
        if timer.is_some() {
            // Holding the lock of `posix_timers` is required to operate the `id_allocator`.
            self.id_allocator().lock().free(timer_id);
        }
        timer
    }
}

// SPDX-License-Identifier: MPL-2.0

//! The timer support.

mod jiffies;

use alloc::{boxed::Box, vec::Vec};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

pub use jiffies::Jiffies;

use crate::{
    arch::trap::TrapFrame,
    cpu::{CpuId, PinCurrentCpu},
    cpu_local, irq,
    util::id_set::Id,
};

const MAX_SAMPLED_CPUS: usize = 8;
static LAST_TIMER_PC: [AtomicUsize; MAX_SAMPLED_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_SAMPLED_CPUS];
static LAST_TIMER_RA: [AtomicUsize; MAX_SAMPLED_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_SAMPLED_CPUS];
static LAST_TIMER_TICKS: [AtomicU64; MAX_SAMPLED_CPUS] =
    [const { AtomicU64::new(0) }; MAX_SAMPLED_CPUS];
static LAST_IRQ_IN_FLIGHT: [AtomicU32; MAX_SAMPLED_CPUS] =
    [const { AtomicU32::new(0) }; MAX_SAMPLED_CPUS];

#[cfg(target_arch = "riscv64")]
pub(crate) fn record_irq_in_flight(cpu: usize, tag: u32) {
    if cpu < MAX_SAMPLED_CPUS {
        LAST_IRQ_IN_FLIGHT[cpu].store(tag, Ordering::Relaxed);
    }
}

/// Returns `(pc, ra, timer_ticks)` observed on the most recent periodic timer
/// interrupt on `cpu` (used for IRQ-context watchdog stall diagnostics).
pub fn last_timer_irq_sample(cpu: usize) -> (usize, usize, u64) {
    if cpu >= MAX_SAMPLED_CPUS {
        return (0, 0, 0);
    }
    (
        LAST_TIMER_PC[cpu].load(Ordering::Relaxed),
        LAST_TIMER_RA[cpu].load(Ordering::Relaxed),
        LAST_TIMER_TICKS[cpu].load(Ordering::Relaxed),
    )
}

/// Returns `(irq_in_flight_tag, ipi_pending)` for `cpu` (used for IRQ-context
/// watchdog stall diagnostics).
pub fn last_cpu_irq_diag(cpu: usize) -> (u32, bool) {
    if cpu >= MAX_SAMPLED_CPUS {
        return (0, false);
    }
    let tag = LAST_IRQ_IN_FLIGHT[cpu].load(Ordering::Relaxed);
    let ipi_pending = crate::smp::has_pending_ipis_for_cpu(cpu);
    (tag, ipi_pending)
}

/// The timer frequency in Hz.
///
/// 250 Hz is enough for scheduler preemption and keeps the per-CPU periodic
/// interrupt cost low: at 1000 Hz an idle four-hart board took ~4,000 timer
/// interrupts and about a tenth of one core in system time every second.
/// Sub-tick wakeups still use the RISC-V one-shot deadline
/// (`request_interrupt_after`), so timer precision is unchanged.
pub const TIMER_FREQ: u64 = 250;

type InterruptCallback = Box<dyn Fn() + Sync + Send>;

cpu_local! {
    static INTERRUPT_CALLBACKS: RefCell<Vec<InterruptCallback>> = RefCell::new(Vec::new());
}

#[cfg(target_arch = "riscv64")]
cpu_local! {
    static HIGH_RESOLUTION_CALLBACKS: RefCell<Vec<InterruptCallback>> = RefCell::new(Vec::new());
}

/// Registers a function that will be executed during the timer interrupt on the current CPU.
pub fn register_callback_on_cpu<F>(func: F)
where
    F: Fn() + Sync + Send + 'static,
{
    let irq_guard = irq::disable_local();
    INTERRUPT_CALLBACKS
        .get_with(&irq_guard)
        .borrow_mut()
        .push(Box::new(func));
}

/// Registers a function that will run when a one-shot timer expires on the current RISC-V CPU.
///
/// Unlike [`register_callback_on_cpu`], the callback also runs for one-shot interrupts that
/// happen before the next periodic timer tick.
#[cfg(target_arch = "riscv64")]
pub fn register_high_resolution_callback_on_cpu<F>(func: F)
where
    F: Fn() + Sync + Send + 'static,
{
    let irq_guard = irq::disable_local();
    HIGH_RESOLUTION_CALLBACKS
        .get_with(&irq_guard)
        .borrow_mut()
        .push(Box::new(func));
}

/// Requests a timer interrupt after at most the given duration.
///
/// RISC-V uses the hardware timer as a one-shot deadline source. Other architectures retain
/// their periodic-tick behavior until they provide an equivalent one-shot implementation.
pub fn request_interrupt_after(duration: Duration) {
    crate::arch::request_timer_interrupt_after(duration);
}

pub(crate) fn call_timer_callback_functions(tf: &TrapFrame) {
    let irq_guard = irq::disable_local();

    let cpu = irq_guard.current_cpu().as_usize();
    if cpu < MAX_SAMPLED_CPUS {
        #[cfg(target_arch = "riscv64")]
        {
            LAST_TIMER_PC[cpu].store(tf.sepc, Ordering::Relaxed);
            LAST_TIMER_RA[cpu].store(tf.general.ra, Ordering::Relaxed);
        }
        #[cfg(not(target_arch = "riscv64"))]
        let _ = tf;
        LAST_TIMER_TICKS[cpu].fetch_add(1, Ordering::Relaxed);
    }

    if irq_guard.current_cpu() == CpuId::bsp() {
        jiffies::ELAPSED.fetch_add(1, Ordering::Relaxed);
    }

    let callbacks_guard = INTERRUPT_CALLBACKS.get_with(&irq_guard);
    for callback in callbacks_guard.borrow().iter() {
        (callback)();
    }
    drop(callbacks_guard);
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn call_high_resolution_callback_functions() {
    let irq_guard = irq::disable_local();
    let callbacks_guard = HIGH_RESOLUTION_CALLBACKS.get_with(&irq_guard);
    for callback in callbacks_guard.borrow().iter() {
        (callback)();
    }
    drop(callbacks_guard);
}

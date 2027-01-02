// SPDX-License-Identifier: MPL-2.0

//! Keep the EIC7700 watchdog alive after U-Boot hands control to Asterinas.
//!
//! U-Boot arms this watchdog before a physical boot so that a kernel which
//! never reaches its timer path still recovers. The DesignWare block cannot be
//! stopped after it is enabled, so a successful boot must take over the
//! heartbeat. This module is opt-in and fail-closed: it only maps the fixed
//! watchdog window after the command line request and device-tree compatible
//! have both been checked.

use alloc::{boxed::Box, string::String, sync::Arc};
use core::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

use aster_cmdline::define_kv_param;
use aster_time::read_monotonic_time;
use ostd::{
    arch::boot::DEVICE_TREE,
    io::IoMem,
    mm::io::VmIoOnce,
    power::{self, ExitCode},
    timer,
    util::id_set::Id,
};
use spin::Once;

use crate::thread::work_queue::{self, WorkPriority, work_item::WorkItem};

const WATCHDOG_BASE: usize = 0x5080_0000;
const WATCHDOG_LIMIT: usize = 0x100;
const CONTROL_OFFSET: usize = 0x00;
const COUNTER_RESTART_OFFSET: usize = 0x0c;
const COMPONENT_TYPE_OFFSET: usize = 0xfc;
const CONTROL_ENABLE: u32 = 1;
const COUNTER_RESTART_VALUE: u32 = 0x76;
const COMPONENT_TYPE: u32 = 0x4457_0120;
const KICK_PERIOD: Duration = Duration::from_secs(1);

/// Interval between scheduler liveness work-item probes (milliseconds).
const SCHED_PROBE_INTERVAL_MS: u64 = 2_000;
/// Maximum allowed delay without scheduler/workqueue progress before declaring a stall.
const SCHED_STALL_TIMEOUT_MS: u64 = 15_000;

static REQUESTED: Once<String> = Once::new();
define_kv_param!("asterinas.hardware_watchdog_handoff", REQUESTED);

static LIVENESS_ACTIVE: AtomicBool = AtomicBool::new(false);
static WORK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static STALLED: AtomicBool = AtomicBool::new(false);
static LAST_SCHED_MS: AtomicU64 = AtomicU64::new(0);
static LAST_SUBMIT_MS: AtomicU64 = AtomicU64::new(0);
static HEARTBEAT_WORK: Once<Arc<WorkItem>> = Once::new();

fn requested() -> bool {
    REQUESTED
        .get()
        .is_some_and(|value| value == "1" || value == "on" || value == "true")
}

fn has_designware_watchdog() -> bool {
    DEVICE_TREE.get().is_some_and(|tree| {
        tree.all_nodes().any(|node| {
            node.compatible()
                .is_some_and(|compatible| compatible.all().any(|item| item == "snps,dw-wdt"))
        })
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WatchdogAction {
    /// Stop petting WDT0 (emergency reboot or stall already in progress).
    StopPetting,
    /// Scheduler liveness timed out: declare stall, stop petting, trigger emergency restart.
    DeclareStall { stalled_ms: u64 },
    /// Pet WDT0 only (no new scheduler probe needed yet).
    Pet,
    /// Pet WDT0 and submit a new scheduler liveness probe work item.
    PetAndSubmitProbe,
}

fn liveness_decision(
    emergency_triggered: bool,
    already_stalled: bool,
    liveness_active: bool,
    now_ms: u64,
    last_sched_ms: u64,
    last_submit_ms: u64,
    work_in_flight: bool,
) -> WatchdogAction {
    if emergency_triggered || already_stalled {
        return WatchdogAction::StopPetting;
    }
    if !liveness_active {
        return WatchdogAction::Pet;
    }
    let stalled_ms = now_ms.saturating_sub(last_sched_ms);
    if stalled_ms > SCHED_STALL_TIMEOUT_MS {
        return WatchdogAction::DeclareStall { stalled_ms };
    }
    if !work_in_flight && now_ms.saturating_sub(last_submit_ms) >= SCHED_PROBE_INTERVAL_MS {
        WatchdogAction::PetAndSubmitProbe
    } else {
        WatchdogAction::Pet
    }
}

/// Adopt a watchdog already armed by U-Boot, if the selected physical boot
/// explicitly requested the handoff. QEMU and ordinary boots are no-ops.
pub(super) fn handoff_if_requested() {
    if !requested() {
        return;
    }
    if !has_designware_watchdog() {
        ostd::early_println!(
            "ASTERINAS_HARDWARE_WATCHDOG_HANDOFF status=skip reason=missing-dw-wdt"
        );
        return;
    }

    let Ok(registers) = IoMem::acquire(WATCHDOG_BASE..WATCHDOG_BASE + WATCHDOG_LIMIT) else {
        ostd::early_println!(
            "ASTERINAS_HARDWARE_WATCHDOG_HANDOFF status=fail reason=mmio-unavailable"
        );
        return;
    };
    let Ok(component) = registers.read_once::<u32>(COMPONENT_TYPE_OFFSET) else {
        ostd::early_println!(
            "ASTERINAS_HARDWARE_WATCHDOG_HANDOFF status=fail reason=component-read"
        );
        return;
    };
    let Ok(control) = registers.read_once::<u32>(CONTROL_OFFSET) else {
        ostd::early_println!("ASTERINAS_HARDWARE_WATCHDOG_HANDOFF status=fail reason=control-read");
        return;
    };
    if component != COMPONENT_TYPE {
        ostd::early_println!(
            "ASTERINAS_HARDWARE_WATCHDOG_HANDOFF status=fail reason=component-mismatch"
        );
        return;
    }
    if control & CONTROL_ENABLE == 0 {
        ostd::early_println!("ASTERINAS_HARDWARE_WATCHDOG_HANDOFF status=fail reason=not-armed");
        return;
    }

    let heartbeat = move || {
        let now_ms = read_monotonic_time().as_millis() as u64;
        let action = liveness_decision(
            crate::boot_reboot::emergency_triggered(),
            STALLED.load(Ordering::Acquire),
            LIVENESS_ACTIVE.load(Ordering::Acquire),
            now_ms,
            LAST_SCHED_MS.load(Ordering::Acquire),
            LAST_SUBMIT_MS.load(Ordering::Acquire),
            WORK_IN_FLIGHT.load(Ordering::Acquire),
        );
        match action {
            WatchdogAction::StopPetting => return,
            WatchdogAction::DeclareStall { stalled_ms } => {
                STALLED.store(true, Ordering::Release);
                let (rq_lens, idle_mask, ncpus) = crate::sched::watchdog_sched_snapshot();
                let (wq_pending, wq_workers, wq_hb) = work_queue::watchdog_high_pri_snapshot();
                let cpu = ostd::cpu::CpuId::current_racy().as_usize();
                let last_sched = LAST_SCHED_MS.load(Ordering::Acquire);
                let last_submit = LAST_SUBMIT_MS.load(Ordering::Acquire);
                let in_flight = WORK_IN_FLIGHT.load(Ordering::Acquire);
                let hb_pending = HEARTBEAT_WORK.get().is_some_and(|w| w.is_pending());
                ostd::early_println!(
                    "ASTERINAS_HARDWARE_WATCHDOG_STALL stalled_ms={} threshold_ms={} cpu={} now_ms={} last_sched_ms={} last_submit_ms={} in_flight={} hb_pending={} ncpus={} idle_mask={:#x} rq_lens={:?} wq_pending={:?} wq_workers={:?} wq_hb={:?}",
                    stalled_ms,
                    SCHED_STALL_TIMEOUT_MS,
                    cpu,
                    now_ms,
                    last_sched,
                    last_submit,
                    in_flight,
                    hb_pending,
                    ncpus,
                    idle_mask,
                    &rq_lens[..ncpus],
                    wq_pending,
                    &wq_workers[..ncpus],
                    &wq_hb[..ncpus],
                );
                for c in 0..ncpus {
                    let (pc, ra, ticks) = timer::last_timer_irq_sample(c);
                    let (irq_tag, ipi_pending) = timer::last_cpu_irq_diag(c);
                    ostd::early_println!(
                        "ASTERINAS_WATCHDOG_CPU cpu={} pc={:#x} ra={:#x} ticks={} irq_tag={:#x} ipi={}",
                        c,
                        pc,
                        ra,
                        ticks,
                        irq_tag,
                        ipi_pending,
                    );
                }
                power::emergency_restart(ExitCode::Failure);
            }
            WatchdogAction::PetAndSubmitProbe => {
                if WORK_IN_FLIGHT
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    LAST_SUBMIT_MS.store(now_ms, Ordering::Release);
                    if let Some(work) = HEARTBEAT_WORK.get()
                        && !work_queue::submit_work_item(work.clone(), WorkPriority::High)
                    {
                        WORK_IN_FLIGHT.store(false, Ordering::Release);
                    }
                }
            }
            WatchdogAction::Pet => {}
        }

        let _ = registers.write_once(COUNTER_RESTART_OFFSET, &COUNTER_RESTART_VALUE);
        timer::request_interrupt_after(KICK_PERIOD);
    };
    timer::register_high_resolution_callback_on_cpu(heartbeat);
    timer::request_interrupt_after(KICK_PERIOD);
    ostd::early_println!("ASTERINAS_HARDWARE_WATCHDOG_HANDOFF status=active period_seconds=1");
}

/// Enables scheduler/workqueue liveness monitoring once the kernel scheduler and
/// workqueue are online. Without this, timer-IRQ-only petting can mask softlocks.
pub(super) fn enable_liveness_monitor() {
    if !requested() {
        return;
    }
    let now_ms = read_monotonic_time().as_millis() as u64;
    LAST_SCHED_MS.store(now_ms, Ordering::Release);
    LAST_SUBMIT_MS.store(now_ms, Ordering::Release);
    HEARTBEAT_WORK.call_once(|| {
        WorkItem::new(Box::new(|| {
            let now = read_monotonic_time().as_millis() as u64;
            LAST_SCHED_MS.store(now, Ordering::Release);
            WORK_IN_FLIGHT.store(false, Ordering::Release);
        }))
    });
    LIVENESS_ACTIVE.store(true, Ordering::Release);
    ostd::early_println!(
        "ASTERINAS_HARDWARE_WATCHDOG_LIVENESS status=active timeout_ms={}",
        SCHED_STALL_TIMEOUT_MS
    );
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn watchdog_liveness_state_machine() {
        // Early boot (before liveness monitor enabled): always pet.
        assert_eq!(
            liveness_decision(false, false, false, 100_000, 0, 0, false),
            WatchdogAction::Pet
        );
        // Active, within probe interval: pet only.
        assert_eq!(
            liveness_decision(false, false, true, 5_000, 4_000, 4_000, false),
            WatchdogAction::Pet
        );
        // Active, probe interval elapsed and no work in flight: pet and submit probe.
        assert_eq!(
            liveness_decision(false, false, true, 6_500, 4_000, 4_000, false),
            WatchdogAction::PetAndSubmitProbe
        );
        // Active, probe already in flight: pet without double-submitting.
        assert_eq!(
            liveness_decision(false, false, true, 8_000, 4_000, 4_000, true),
            WatchdogAction::Pet
        );
        // Scheduler stalled beyond threshold: declare stall and stop petting.
        assert_eq!(
            liveness_decision(false, false, true, 20_000, 4_000, 4_000, true),
            WatchdogAction::DeclareStall { stalled_ms: 16_000 }
        );
        // Once stalled or emergency reboot triggered: stop petting WDT0.
        assert_eq!(
            liveness_decision(false, true, true, 21_000, 4_000, 4_000, true),
            WatchdogAction::StopPetting
        );
        assert_eq!(
            liveness_decision(true, false, true, 5_000, 4_000, 4_000, false),
            WatchdogAction::StopPetting
        );
    }
}

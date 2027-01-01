// SPDX-License-Identifier: MPL-2.0

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use aster_systree::{Error, MAX_ATTR_SIZE, Result, SysAttrSetBuilder, SysPerms, SysStr};
use aster_util::{per_cpu_counter::PerCpuCounter, printer::VmPrinter};
use ostd::{
    cpu::CpuId,
    mm::{VmReader, VmWriter},
    sync::{LocalIrqDisabled, SpinLock},
    task::atomic_mode::AsAtomicModeGuard,
    timer::Jiffies,
};

use crate::{
    fs::cgroupfs::systree_node::{CgroupSysNode, CgroupSystem},
    process::Process,
    util::ReadCString,
};

/// A sub-controller responsible for CPU resource management in the cgroup subsystem.
///
/// This controller always exists so that `cpu.stat` remains readable even before `+cpu`
/// is enabled. When inactive, only the base usage fields are exposed and the non-root
/// CPU control files are hidden.
pub(crate) struct CpuController {
    /// Persistent CPU usage accounting for this cgroup.
    stats: CpuStats,
    /// Optional CPU resource control attributes exposed only when `+cpu` is active.
    control: Option<CpuControl>,
}

/// CPU usage accounting that survives CPU controller toggles.
struct CpuStats {
    /// A counter accumulates CPU time spent executing user-space code.
    ///
    /// The counter is in units of one [`Jiffies`] per increment.
    user: PerCpuCounter,
    /// A counter accumulates CPU time spent executing kernel code on behalf of tasks.
    ///
    /// The counter is in units of one [`Jiffies`] per increment.
    system: PerCpuCounter,
}

/// CPU resource controls that are reset whenever `+cpu` is re-enabled.
struct CpuControl {
    /// A value stores the configured relative CPU share for scheduler integration.
    weight: AtomicU32,
    /// A value stores the configured CPU bandwidth limit for scheduler integration.
    limited: AtomicBool,
    max: SpinLock<CpuBandwidth, LocalIrqDisabled>,
}

/// A CPU bandwidth limit.
#[derive(Clone, Copy)]
struct CpuMax {
    /// The configured CPU runtime budget for bandwidth enforcement.
    quota_usec: u64,
    /// The window over which the CPU runtime budget is intended to apply.
    period_usec: u64,
}

/// All CPUs charge the same window. Times in the scheduler are TSC clocks.
struct CpuBandwidth {
    config: CpuMax,
    quota: u64,
    period: u64,
    remaining: u64,
    overrun: u64,
    deadline: u64,
    throttle_start: Option<u64>,
    nr_periods: u64,
    nr_throttled: u64,
    throttled: u64,
}

static BANDWIDTH_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Returns a globally synchronized monotonic timestamp in nanoseconds for
/// cross-CPU cgroup bandwidth accounting (uses `read_tsc`/`rdtime`, which is
/// synchronized across all SMP cores and never pauses in `wfi`).
pub(crate) fn bandwidth_clock_ns() -> u64 {
    let freq = ostd::arch::tsc_freq().max(1);
    u64::try_from(u128::from(ostd::arch::read_tsc()) * 1_000_000_000 / u128::from(freq))
        .unwrap_or(u64::MAX)
}

fn usec_to_ns(usec: u64) -> u64 {
    usec.saturating_mul(1_000)
}

fn ns_to_usec(ns: u64) -> u64 {
    ns / 1_000
}

fn clocks_to_ns(clocks: u64) -> u64 {
    u64::try_from(u128::from(clocks) * 1_000_000_000 / u128::from(ostd::arch::cycle_freq().max(1)))
        .unwrap_or(u64::MAX)
}

impl CpuBandwidth {
    fn finish_throttle(&mut self, now: u64) {
        if let Some(start) = self.throttle_start.take() {
            self.throttled = self.throttled.saturating_add(now.saturating_sub(start));
        }
    }

    fn refresh(&mut self, now: u64) {
        if now < self.deadline {
            return;
        }
        self.finish_throttle(self.deadline);
        let start = if self.deadline == 0 {
            now
        } else {
            // Keep consecutive windows aligned even when the first
            // scheduler tick after a boundary arrives a little late.
            let elapsed = now - self.deadline;
            let skipped = elapsed / self.period;
            self.overrun = self
                .overrun
                .saturating_sub(self.quota.saturating_mul(skipped));
            now - elapsed % self.period
        };
        self.deadline = start.saturating_add(self.period);
        self.remaining = self.quota.saturating_sub(self.overrun);
        self.overrun = self.overrun.saturating_sub(self.quota);
        self.nr_periods = self.nr_periods.saturating_add(1);
    }

    fn consume(&mut self, runtime: u64) {
        // A CPU already running at exhaustion may finish its accounting
        // interval. Carry that overrun into the next window so it does
        // not grant extra CPU time on every period.
        self.overrun = self
            .overrun
            .saturating_add(runtime.saturating_sub(self.remaining));
        self.remaining = self.remaining.saturating_sub(runtime);
    }

    fn eligibility(&mut self, now: u64) -> Option<u64> {
        self.refresh(now);
        if self.remaining != 0 {
            return None;
        }
        if self.throttle_start.is_none() {
            self.throttle_start = Some(now);
            self.nr_throttled = self.nr_throttled.saturating_add(1);
        }
        Some(self.deadline)
    }
}

/// A reference to the active CPU policy of a non-root cgroup.
#[derive(Clone)]
pub(crate) struct CpuGroup(Arc<super::SubController<CpuController>>);

impl CpuGroup {
    pub(crate) fn of(process: &Process) -> Option<Self> {
        let membership = process.cgroup();
        let group = membership.get()?;
        let sub = group.controller().cpu.read_with(&membership);
        Self::first_active(&sub)
    }

    fn first_active(mut node: &Arc<super::SubController<CpuController>>) -> Option<Self> {
        // The root queue is represented directly by the scheduler.
        while let Some(parent) = &node.parent {
            if node.inner.as_ref().unwrap().control.is_some() {
                return Some(Self(node.clone()));
            }
            node = parent;
        }
        None
    }

    pub(crate) fn parent(&self) -> Option<Self> {
        Self::first_active(self.0.parent.as_ref()?)
    }

    pub(crate) fn id(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    fn control(&self) -> &CpuControl {
        self.0.inner.as_ref().unwrap().control.as_ref().unwrap()
    }

    pub(crate) fn weight(&self) -> u64 {
        u64::from(self.control().weight.load(Ordering::Relaxed))
    }

    pub(crate) fn bandwidth_generation() -> u64 {
        BANDWIDTH_GENERATION.load(Ordering::Acquire)
    }

    pub(crate) fn bandwidth_clock_ns() -> u64 {
        bandwidth_clock_ns()
    }

    pub(crate) fn charge(&self, runtime_clocks: u64) -> Option<u64> {
        let control = self.control();
        if !control.limited.load(Ordering::Acquire) {
            return None;
        }
        let mut bandwidth = control.max.lock();
        if bandwidth.config.quota_usec == u64::MAX {
            return None;
        }
        let end = bandwidth_clock_ns();
        let delta_ns = clocks_to_ns(runtime_clocks);
        let start = end.saturating_sub(delta_ns);
        // Attribute runtime on both sides of a period boundary to the
        // corresponding windows. Other CPUs may already have advanced it.
        bandwidth.refresh(start);
        let previous = bandwidth.deadline.min(end).saturating_sub(start);
        bandwidth.consume(previous);
        if end >= bandwidth.deadline {
            let remainder = end.saturating_sub(start.max(bandwidth.deadline));
            bandwidth.refresh(end);
            bandwidth.consume(remainder);
        }
        bandwidth.eligibility(end)
    }

    pub(crate) fn throttled_until(&self, now_ns: u64) -> Option<u64> {
        let control = self.control();
        if !control.limited.load(Ordering::Acquire) {
            return None;
        }
        let mut bandwidth = control.max.lock();
        (bandwidth.config.quota_usec != u64::MAX)
            .then(|| bandwidth.eligibility(now_ns))
            .flatten()
    }
}

/// Specifies the cgroup CPU sub-controller receives one [`Jiffies`] of charge.
#[derive(Clone, Copy)]
pub(crate) enum CpuStatKind {
    /// Charges one [`Jiffies`] to `user_usec`.
    User,
    /// Charges one [`Jiffies`] to `system_usec`.
    System,
}

impl CpuController {
    pub(super) fn init_attr_set(builder: &mut SysAttrSetBuilder, is_root: bool) {
        builder.add(SysStr::from("cpu.stat"), SysPerms::DEFAULT_RO_ATTR_PERMS);

        if !is_root {
            builder.add(SysStr::from("cpu.weight"), SysPerms::DEFAULT_RW_ATTR_PERMS);
            builder.add(SysStr::from("cpu.max"), SysPerms::DEFAULT_RW_ATTR_PERMS);
        }
    }

    fn new(is_active: bool) -> Self {
        Self {
            stats: CpuStats::new(),
            control: is_active.then(CpuControl::new),
        }
    }

    /// Initializes CPU usage statistics from the previous sub-controller.
    ///
    /// Toggling `+cpu` must reset some controller attributes such as `cpu.weight`
    /// and `cpu.max`, but `cpu.stat` remains visible and continues to report the
    /// accumulated CPU usage.
    pub(super) fn init_stats(&mut self, previous: &Self) {
        // No one cares which CPU the count is on. Therefore, choose the BSP for simplicity.
        self.stats.user.add_on_cpu(
            CpuId::bsp(),
            isize::try_from(previous.stats.user.sum_all_cpus()).unwrap_or(isize::MAX),
        );
        self.stats.system.add_on_cpu(
            CpuId::bsp(),
            isize::try_from(previous.stats.system.sum_all_cpus()).unwrap_or(isize::MAX),
        );
    }

    fn control(&self) -> Result<&CpuControl> {
        self.control.as_ref().ok_or(Error::AttributeError)
    }

    fn read_cpu_stat(&self, printer: &mut VmPrinter) -> Result<usize> {
        /// Converts a per-CPU counter expressed in jiffies to microseconds.
        fn counter_usec(counter: &PerCpuCounter) -> u64 {
            let jiffies = u64::try_from(counter.sum_all_cpus()).unwrap_or(u64::MAX);
            u64::try_from(Jiffies::new(jiffies).as_duration().as_micros()).unwrap_or(u64::MAX)
        }

        let user_usec = counter_usec(&self.stats.user);
        let system_usec = counter_usec(&self.stats.system);
        writeln!(
            printer,
            "usage_usec {}",
            user_usec.saturating_add(system_usec)
        )?;
        writeln!(printer, "user_usec {}", user_usec)?;
        writeln!(printer, "system_usec {}", system_usec)?;

        if let Some(control) = &self.control {
            let (periods, throttled_count, throttled) = {
                let bandwidth = control.max.lock();
                let in_progress = bandwidth.throttle_start.map_or(0, |start| {
                    bandwidth
                        .deadline
                        .min(bandwidth_clock_ns())
                        .saturating_sub(start)
                });
                (
                    bandwidth.nr_periods,
                    bandwidth.nr_throttled,
                    bandwidth.throttled.saturating_add(in_progress),
                )
            };
            writeln!(printer, "nr_periods {}", periods)?;
            writeln!(printer, "nr_throttled {}", throttled_count)?;
            writeln!(printer, "throttled_usec {}", ns_to_usec(throttled))?;
            writeln!(printer, "nr_bursts 0")?;
            writeln!(printer, "burst_usec 0")?;
        }

        Ok(printer.bytes_written())
    }

    /// Accounts one [`Jiffies`] of CPU time on `cpu`.
    fn account(&self, cpu: CpuId, stat_kind: CpuStatKind) {
        match stat_kind {
            CpuStatKind::User => self.stats.user.add_on_cpu(cpu, 1),
            CpuStatKind::System => self.stats.system.add_on_cpu(cpu, 1),
        }
    }
}

impl CpuControl {
    fn new() -> Self {
        // The default CPU weight is 100 and the default CPU bandwidth limit is
        // unlimited quota with a 100ms period.
        //
        // Reference: <https://docs.kernel.org/admin-guide/cgroup-v2.html#cpu-interface-files>
        const DEFAULT_WEIGHT: u32 = 100;
        const DEFAULT_QUOTA_USEC: u64 = u64::MAX;
        const DEFAULT_PERIOD_USEC: u64 = 100_000;

        Self {
            weight: AtomicU32::new(DEFAULT_WEIGHT),
            limited: AtomicBool::new(false),
            max: SpinLock::new(CpuBandwidth {
                config: CpuMax {
                    quota_usec: DEFAULT_QUOTA_USEC,
                    period_usec: DEFAULT_PERIOD_USEC,
                },
                quota: 0,
                period: 0,
                remaining: 0,
                overrun: 0,
                deadline: 0,
                throttle_start: None,
                nr_periods: 0,
                nr_throttled: 0,
                throttled: 0,
            }),
        }
    }
}

impl CpuStats {
    fn new() -> Self {
        Self {
            user: PerCpuCounter::new(),
            system: PerCpuCounter::new(),
        }
    }
}

impl super::SubControl for CpuController {
    fn is_attr_absent(&self, name: &str) -> bool {
        matches!(name, "cpu.weight" | "cpu.max") && self.control.is_none()
    }

    fn read_attr_at(&self, name: &str, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);

        match name {
            "cpu.stat" => return self.read_cpu_stat(&mut printer),
            "cpu.weight" => {
                let weight = self.control()?.weight.load(Ordering::Relaxed);
                writeln!(printer, "{}", weight)?;
            }
            "cpu.max" => {
                let max = self.control()?.max.lock().config;
                if max.quota_usec == u64::MAX {
                    writeln!(printer, "max {}", max.period_usec)?;
                } else {
                    writeln!(printer, "{} {}", max.quota_usec, max.period_usec)?;
                }
            }
            _ => return Err(Error::AttributeError),
        }

        Ok(printer.bytes_written())
    }

    fn write_attr(&self, name: &str, reader: &mut VmReader) -> Result<usize> {
        match name {
            "cpu.weight" => {
                let control = self.control()?;

                // The cgroup v2 CPU weight is a scheduling weight in the range 1..=10000.
                //
                // Reference: <https://docs.kernel.org/admin-guide/cgroup-v2.html#cpu-interface-files>
                const MIN_WEIGHT: u32 = 1;
                const MAX_WEIGHT: u32 = 10_000;

                let (content, len) = reader
                    .read_cstring_until_end(MAX_ATTR_SIZE)
                    .map_err(|_| Error::PageFault)?;
                let weight = content
                    .to_str()
                    .map_err(|_| Error::InvalidOperation)?
                    .trim()
                    .parse::<u32>()
                    .map_err(|_| Error::InvalidOperation)?;
                if !(MIN_WEIGHT..=MAX_WEIGHT).contains(&weight) {
                    return Err(Error::InvalidOperation);
                }

                control.weight.store(weight, Ordering::Relaxed);

                Ok(len)
            }
            "cpu.max" => {
                let control = self.control()?;

                // The cgroup v2 CPU bandwidth limit is `$MAX $PERIOD`, where `$MAX` is
                // either `max` or at least 1ms and `$PERIOD` is in the range 1ms..=1s.
                //
                // Reference: <https://docs.kernel.org/admin-guide/cgroup-v2.html#cpu-interface-files>
                const MIN_QUOTA_USEC: u64 = 1_000;
                const MIN_PERIOD_USEC: u64 = 1_000;
                const MAX_PERIOD_USEC: u64 = 1_000_000;

                let (content, len) = reader
                    .read_cstring_until_end(MAX_ATTR_SIZE)
                    .map_err(|_| Error::PageFault)?;
                let content = content
                    .to_str()
                    .map_err(|_| Error::InvalidOperation)?
                    .trim();
                let mut tokens = content.split_whitespace();

                let Some(quota_token) = tokens.next() else {
                    return Err(Error::InvalidOperation);
                };
                let period_token = tokens.next();
                if tokens.next().is_some() {
                    return Err(Error::InvalidOperation);
                }

                // Check whether `quota_usec` is valid.
                let quota_usec = if quota_token == "max" {
                    u64::MAX
                } else if let Ok(quota_usec) = quota_token.parse::<u64>() {
                    if !(MIN_QUOTA_USEC..u64::MAX).contains(&quota_usec) {
                        return Err(Error::InvalidOperation);
                    }
                    quota_usec
                } else {
                    return Err(Error::InvalidOperation);
                };

                // Check whether `period_usec` is valid.
                let period_usec = if let Some(period_token) = period_token {
                    let period_usec = period_token
                        .parse::<u64>()
                        .map_err(|_| Error::InvalidOperation)?;
                    if !(MIN_PERIOD_USEC..=MAX_PERIOD_USEC).contains(&period_usec) {
                        return Err(Error::InvalidOperation);
                    }
                    Some(period_usec)
                } else {
                    None
                };

                let mut max = control.max.lock();
                let period_usec = period_usec.unwrap_or(max.config.period_usec);
                if max.config.quota_usec != quota_usec || max.config.period_usec != period_usec {
                    let now = bandwidth_clock_ns();
                    let throttle_end = now.min(max.deadline);
                    max.finish_throttle(throttle_end);
                    max.config = CpuMax {
                        quota_usec,
                        period_usec,
                    };
                    max.quota = usec_to_ns(quota_usec);
                    max.period = usec_to_ns(period_usec);
                    max.deadline = 0;
                    max.overrun = 0;
                    control
                        .limited
                        .store(quota_usec != u64::MAX, Ordering::Release);
                    BANDWIDTH_GENERATION.fetch_add(1, Ordering::Release);
                }

                Ok(len)
            }
            _ => Err(Error::AttributeError),
        }
    }
}

impl super::SubControlStatic for CpuController {
    fn new(is_root: bool, is_active: bool) -> Self {
        Self::new(is_root || is_active)
    }

    fn type_() -> super::SubCtrlType {
        super::SubCtrlType::Cpu
    }

    fn read_from(controller: &super::Controller) -> Arc<super::SubController<Self>> {
        controller.cpu.read().get().clone()
    }
}

impl super::SubController<CpuController> {
    /// Accounts one [`Jiffies`] of CPU time for this cgroup and all of its ancestors.
    fn account_hierarchy(&self, stat_kind: CpuStatKind) {
        // This is race-free because `charge_cpu_time` holds `cgroup_guard` when
        // invoking this method.
        let cpu = CpuId::current_racy();

        let mut current = Some(self);
        while let Some(node) = current {
            node.inner.as_ref().unwrap().account(cpu, stat_kind);
            current = node.parent.as_deref();
        }
    }
}

impl super::Controller {
    /// Charges one [`Jiffies`] in the CPU sub-controller hierarchy.
    fn charge_cpu_time<G: AsAtomicModeGuard + ?Sized>(&self, guard: &G, stat_kind: CpuStatKind) {
        self.cpu.read_with(guard).account_hierarchy(stat_kind);
    }
}

/// Charges one [`Jiffies`] of CPU time to `process`'s cgroup hierarchy.
///
/// If `process` is not attached to a non-root cgroup, the charge is applied to the root cgroup.
pub(crate) fn charge_cpu_time(process: &Process, stat_kind: CpuStatKind) {
    let cgroup_guard = process.cgroup();

    if let Some(cgroup) = cgroup_guard.get() {
        cgroup
            .controller()
            .charge_cpu_time(&cgroup_guard, stat_kind);
    } else {
        CgroupSystem::singleton()
            .controller()
            .charge_cpu_time(&cgroup_guard, stat_kind);
    }
}

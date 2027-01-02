// SPDX-License-Identifier: MPL-2.0

//! Hardware-agnostic heterogeneous accelerator (XPU) registry and live
//! scheduling telemetry (`/proc/asterinas_xpu`).
//!
//! Layer 2 hardware drivers (`aster-gpu-powervr`, `aster-vpu-hantro`,
//! `aster-dsp-eic7700`, `aster-npu-eic7700`, `aster-display-eic7700`, etc.)
//! register their execution engines here during initialization and record job
//! lifecycle transitions via lock-free atomic counters ([`XpuEngineHandle`] and
//! [`XpuJobGuard`]). Userspace heterogeneous schedulers (`aster-xpu`) consume
//! `/proc/asterinas_xpu` alongside `/proc/asterinas_dma` and `/sys/class/hwmon`
//! to make capability-, locality-, load-, and power-aware dispatch decisions.

use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::{
    fmt::Write as _,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
    time::Duration,
};

use bitflags::bitflags;
use ostd::sync::Mutex;

/// Coarse functional class of a registered heterogeneous engine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum XpuEngineKind {
    Gpu,
    Vpu,
    Dsp,
    Npu,
    Display,
}

impl XpuEngineKind {
    /// Returns the lowercase machine-readable name exported in `/proc/asterinas_xpu`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::Vpu => "vpu",
            Self::Dsp => "dsp",
            Self::Npu => "npu",
            Self::Display => "display",
        }
    }
}

bitflags! {
    /// Capability bitmask advertised by an XPU engine to the heterogeneous scheduler.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct XpuCapabilityFlags: u32 {
        /// Hardware video decoding (e.g., H.264 / HEVC).
        const VIDEO_DECODE     = 1 << 0;
        /// Programmable vector / DSP kernel execution.
        const VECTOR_OPS       = 1 << 1;
        /// Matrix / tensor ML inference acceleration.
        const MATRIX_ML        = 1 << 2;
        /// General-purpose compute shader execution (e.g., Vulkan Compute).
        const COMPUTE_SHADER   = 1 << 3;
        /// 2D/3D graphics rendering or hardware scanout composition.
        const GRAPHICS_2D_3D   = 1 << 4;
        /// Zero-copy DMA-BUF (`aster-dmabuf`) buffer import/export.
        const DMABUF_ZERO_COPY = 1 << 5;
        /// Isolated behind a hardware IOMMU / MMU (`aster-iommu::DmaDomain`).
        const IOMMU_ISOLATED   = 1 << 6;
        /// Supports asynchronous `DmaFence` / `sync_file` synchronization.
        const SYNC_FENCE       = 1 << 7;
    }
}

/// Static registration descriptor for one heterogeneous hardware execution engine.
#[derive(Clone, Copy, Debug)]
pub struct XpuEngineDescriptor {
    /// Unique stable engine identifier (e.g., `"gpu0"`, `"vpu0"`, `"dsp0"`).
    pub id: &'static str,
    /// Engine functional class.
    pub kind: XpuEngineKind,
    /// Primary userspace device node path (e.g., `"/dev/es-dsp0"`).
    pub device_path: &'static str,
    /// Associated `aster-iommu::DmaDomain` name for address-space visibility.
    pub domain_name: &'static str,
    /// Supported capability bitmask.
    pub capabilities: XpuCapabilityFlags,
    /// Maximum concurrent in-flight jobs supported by the hardware queue.
    pub max_concurrent_jobs: u32,
}

/// Point-in-time atomic telemetry snapshot for one engine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct XpuEngineSnapshot {
    pub in_flight: u32,
    pub jobs_submitted: u64,
    pub jobs_completed: u64,
    pub jobs_failed: u64,
    pub busy_ns: u64,
    pub last_job_ns: u64,
    pub bytes_processed: u64,
}

#[derive(Debug)]
struct XpuEngineSlot {
    desc: XpuEngineDescriptor,
    in_flight: AtomicU32,
    jobs_submitted: AtomicU64,
    jobs_completed: AtomicU64,
    jobs_failed: AtomicU64,
    busy_ns: AtomicU64,
    last_job_ns: AtomicU64,
    bytes_processed: AtomicU64,
}

impl XpuEngineSlot {
    fn new(desc: XpuEngineDescriptor) -> Self {
        Self {
            desc,
            in_flight: AtomicU32::new(0),
            jobs_submitted: AtomicU64::new(0),
            jobs_completed: AtomicU64::new(0),
            jobs_failed: AtomicU64::new(0),
            busy_ns: AtomicU64::new(0),
            last_job_ns: AtomicU64::new(0),
            bytes_processed: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> XpuEngineSnapshot {
        XpuEngineSnapshot {
            in_flight: self.in_flight.load(Ordering::Relaxed),
            jobs_submitted: self.jobs_submitted.load(Ordering::Relaxed),
            jobs_completed: self.jobs_completed.load(Ordering::Relaxed),
            jobs_failed: self.jobs_failed.load(Ordering::Relaxed),
            busy_ns: self.busy_ns.load(Ordering::Relaxed),
            last_job_ns: self.last_job_ns.load(Ordering::Relaxed),
            bytes_processed: self.bytes_processed.load(Ordering::Relaxed),
        }
    }
}

/// Lock-free telemetry handle returned to a Layer 2 driver upon registration.
#[derive(Clone, Debug)]
pub struct XpuEngineHandle {
    slot: Arc<XpuEngineSlot>,
}

impl XpuEngineHandle {
    /// Begins tracking one synchronous or awaited hardware job.
    ///
    /// Call [`XpuJobGuard::complete`] on success; dropping the guard without
    /// calling `complete()` records the job as failed.
    pub fn begin_job(&self, bytes: u64) -> XpuJobGuard<'_> {
        self.slot.in_flight.fetch_add(1, Ordering::Relaxed);
        self.slot.jobs_submitted.fetch_add(1, Ordering::Relaxed);
        XpuJobGuard {
            slot: &self.slot,
            started: aster_time::read_monotonic_time(),
            bytes,
            succeeded: false,
        }
    }

    /// Records a single hardware kick or frame submission whose duration was
    /// already measured (or which executes asynchronously in hardware firmware).
    pub fn record_completed_job(&self, duration: Duration, bytes: u64) {
        let elapsed_ns = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        self.slot.jobs_submitted.fetch_add(1, Ordering::Relaxed);
        self.slot.jobs_completed.fetch_add(1, Ordering::Relaxed);
        self.slot.busy_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
        self.slot.last_job_ns.store(elapsed_ns, Ordering::Relaxed);
        self.slot
            .bytes_processed
            .fetch_add(bytes, Ordering::Relaxed);
    }

    /// Records a failed submission without a [`XpuJobGuard`].
    pub fn record_failed_job(&self) {
        self.slot.jobs_submitted.fetch_add(1, Ordering::Relaxed);
        self.slot.jobs_failed.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns a point-in-time snapshot of this engine's counters.
    pub fn snapshot(&self) -> XpuEngineSnapshot {
        self.slot.snapshot()
    }
}

/// RAII guard for an in-flight XPU job started via [`XpuEngineHandle::begin_job`].
pub struct XpuJobGuard<'a> {
    slot: &'a XpuEngineSlot,
    started: Duration,
    bytes: u64,
    succeeded: bool,
}

impl XpuJobGuard<'_> {
    /// Marks the job as successfully completed and consumes the guard.
    pub fn complete(mut self) {
        self.succeeded = true;
    }

    /// Updates the processed byte count before completion.
    pub fn set_bytes(&mut self, bytes: u64) {
        self.bytes = bytes;
    }
}

impl Drop for XpuJobGuard<'_> {
    fn drop(&mut self) {
        let elapsed_ns = u64::try_from(
            aster_time::read_monotonic_time()
                .saturating_sub(self.started)
                .as_nanos(),
        )
        .unwrap_or(u64::MAX);
        self.slot.in_flight.fetch_sub(1, Ordering::Relaxed);
        self.slot.busy_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
        self.slot.last_job_ns.store(elapsed_ns, Ordering::Relaxed);
        if self.succeeded {
            self.slot.jobs_completed.fetch_add(1, Ordering::Relaxed);
            self.slot
                .bytes_processed
                .fetch_add(self.bytes, Ordering::Relaxed);
        } else {
            self.slot.jobs_failed.fetch_add(1, Ordering::Relaxed);
        }
    }
}

static XPU_REGISTRY: Mutex<Vec<Arc<XpuEngineSlot>>> = Mutex::new(Vec::new());

/// Registers a heterogeneous accelerator engine in the global XPU registry.
///
/// If an engine with the same `desc.id` was already registered, returns a
/// handle to the existing slot so repeated initialization paths stay idempotent.
pub fn register_xpu_engine(desc: XpuEngineDescriptor) -> XpuEngineHandle {
    let mut reg = XPU_REGISTRY.lock();
    if let Some(existing) = reg.iter().find(|slot| slot.desc.id == desc.id) {
        return XpuEngineHandle {
            slot: Arc::clone(existing),
        };
    }
    let slot = Arc::new(XpuEngineSlot::new(desc));
    reg.push(Arc::clone(&slot));
    XpuEngineHandle { slot }
}

/// Formats the live XPU topology, per-engine load/latency counters, and
/// thermal/power telemetry for `/proc/asterinas_xpu`.
pub(crate) fn xpu_snapshot_text() -> String {
    let slots: Vec<Arc<XpuEngineSlot>> = XPU_REGISTRY.lock().clone();

    let mut total_in_flight = 0u64;
    let mut total_submitted = 0u64;
    let mut total_completed = 0u64;
    let mut total_failed = 0u64;

    let snapshots: Vec<(&XpuEngineDescriptor, XpuEngineSnapshot)> = slots
        .iter()
        .map(|slot| {
            let snap = slot.snapshot();
            total_in_flight += u64::from(snap.in_flight);
            total_submitted += snap.jobs_submitted;
            total_completed += snap.jobs_completed;
            total_failed += snap.jobs_failed;
            (&slot.desc, snap)
        })
        .collect();

    let mut out = format!(
        "summary engines={} total_in_flight={} total_submitted={} total_completed={} total_failed={}",
        snapshots.len(),
        total_in_flight,
        total_submitted,
        total_completed,
        total_failed,
    );

    if let Some(opp) = aster_thermal::opp_controllers().first()
        && let Some(khz) = opp.cur_freq_khz()
    {
        let _ = write!(out, " cpu_khz={khz}");
    }

    for zone in aster_thermal::thermal_zones() {
        if let Ok(temp_mc) = zone.sensor().read_temp_mc() {
            let _ = write!(out, " temp:{}={}mC", zone.sensor_type(), temp_mc);
        }
    }

    for sensor in aster_thermal::power_sensors() {
        if let (Ok(pw), Ok(mv), Ok(ma)) = (
            sensor.read_power_uw(),
            sensor.read_bus_mv(),
            sensor.read_current_ma(),
        ) {
            let _ = write!(out, " power:{}={}uW/{}mV/{}mA", sensor.label(), pw, mv, ma);
        }
    }
    out.push('\n');

    for (desc, snap) in snapshots {
        let _ = writeln!(
            out,
            "engine={} kind={} dev={} domain={} caps={:#x} max_jobs={} in_flight={} submitted={} completed={} failed={} busy_us={} last_us={} bytes={}",
            desc.id,
            desc.kind.as_str(),
            desc.device_path,
            desc.domain_name,
            desc.capabilities.bits(),
            desc.max_concurrent_jobs,
            snap.in_flight,
            snap.jobs_submitted,
            snap.jobs_completed,
            snap.jobs_failed,
            snap.busy_ns / 1_000,
            snap.last_job_ns / 1_000,
            snap.bytes_processed,
        );
    }

    out
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn xpu_registry_and_job_guard_accounting() {
        let handle = register_xpu_engine(XpuEngineDescriptor {
            id: "ktest-dsp0",
            kind: XpuEngineKind::Dsp,
            device_path: "/dev/es-dsp0",
            domain_name: "ktest-smmu0-sid18",
            capabilities: XpuCapabilityFlags::VECTOR_OPS
                | XpuCapabilityFlags::DMABUF_ZERO_COPY
                | XpuCapabilityFlags::IOMMU_ISOLATED
                | XpuCapabilityFlags::SYNC_FENCE,
            max_concurrent_jobs: 4,
        });

        let before = handle.snapshot();
        {
            let guard = handle.begin_job(4096);
            assert_eq!(handle.snapshot().in_flight, before.in_flight + 1);
            guard.complete();
        }
        let after_ok = handle.snapshot();
        assert_eq!(after_ok.in_flight, before.in_flight);
        assert_eq!(after_ok.jobs_submitted, before.jobs_submitted + 1);
        assert_eq!(after_ok.jobs_completed, before.jobs_completed + 1);
        assert_eq!(after_ok.jobs_failed, before.jobs_failed);
        assert_eq!(after_ok.bytes_processed, before.bytes_processed + 4096);

        // Dropping a guard without calling `complete()` records a failure.
        {
            let _guard = handle.begin_job(1024);
            assert_eq!(handle.snapshot().in_flight, before.in_flight + 1);
        }
        let after_fail = handle.snapshot();
        assert_eq!(after_fail.in_flight, before.in_flight);
        assert_eq!(after_fail.jobs_submitted, before.jobs_submitted + 2);
        assert_eq!(after_fail.jobs_completed, before.jobs_completed + 1);
        assert_eq!(after_fail.jobs_failed, before.jobs_failed + 1);
        assert_eq!(after_fail.bytes_processed, before.bytes_processed + 4096);

        let text = xpu_snapshot_text();
        assert!(text.contains("summary engines="));
        assert!(
            text.contains("engine=ktest-dsp0 kind=dsp dev=/dev/es-dsp0 domain=ktest-smmu0-sid18")
        );
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Ownership-driven non-coherent DMA cache state machine ([`CoherencyTracker`]).
//!
//! Tracks which execution domain (CPU cacheable, non-coherent accelerator
//! domains, or exclusive uncached alias) currently owns coherent data for a
//! [`crate::DmaBuf`]. This provides two guarantees on non-coherent SoCs such
//! as EIC7700X:
//!
//! 1. **Strict alias exclusivity (F3)**: prevents a buffer backed by an
//!    exclusive uncached hardware alias (`CachePolicy::Uncached`) from being
//!    mapped cacheably on the CPU at the same time (and vice versa).
//! 2. **Zero redundant flushes across device-to-device zero-copy hops (F4)**:
//!    transitions such as `VPU (Write) -> GPU (Read) -> Display (Read)` or
//!    `NPU (Write) -> DSP (Read/Write)` stay in device-owned state and require
//!    only fence synchronization with zero CPU L3 cache flushes.

use core::sync::atomic::{AtomicU64, Ordering};

use ostd::sync::Mutex;

use crate::{CachePolicy, DmaBufError, DmaDirection};

static GLOBAL_BUFFERS_CREATED: AtomicU64 = AtomicU64::new(0);
static GLOBAL_UNCACHED_BUFFERS_CREATED: AtomicU64 = AtomicU64::new(0);
static GLOBAL_FLUSHES_EXECUTED: AtomicU64 = AtomicU64::new(0);
static GLOBAL_FLUSHES_ELIDED: AtomicU64 = AtomicU64::new(0);
static GLOBAL_ALIAS_REJECTIONS: AtomicU64 = AtomicU64::new(0);

/// System-wide coherency telemetry across all live and historical [`crate::DmaBuf`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlobalCoherencySnapshot {
    pub buffers_created: u64,
    pub uncached_buffers_created: u64,
    pub flushes_executed: u64,
    pub flushes_elided: u64,
    pub alias_rejections: u64,
}

/// Returns a snapshot of global DMA-BUF coherency counters.
pub fn global_coherency_snapshot() -> GlobalCoherencySnapshot {
    GlobalCoherencySnapshot {
        buffers_created: GLOBAL_BUFFERS_CREATED.load(Ordering::Relaxed),
        uncached_buffers_created: GLOBAL_UNCACHED_BUFFERS_CREATED.load(Ordering::Relaxed),
        flushes_executed: GLOBAL_FLUSHES_EXECUTED.load(Ordering::Relaxed),
        flushes_elided: GLOBAL_FLUSHES_ELIDED.load(Ordering::Relaxed),
        alias_rejections: GLOBAL_ALIAS_REJECTIONS.load(Ordering::Relaxed),
    }
}

/// Access mode requested by the CPU or a device domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DmaAccess {
    /// Read-only access.
    Read,
    /// Write-only access (overwrites data).
    Write,
    /// Both read and write access.
    ReadWrite,
}

impl DmaAccess {
    /// Returns `true` if this access reads existing buffer contents.
    pub const fn has_read(self) -> bool {
        matches!(self, Self::Read | Self::ReadWrite)
    }

    /// Returns `true` if this access modifies buffer contents.
    pub const fn has_write(self) -> bool {
        matches!(self, Self::Write | Self::ReadWrite)
    }

    /// Converts this access mode into the corresponding [`DmaDirection`].
    pub const fn to_direction(self) -> DmaDirection {
        match self {
            Self::Read => DmaDirection::FromDevice,
            Self::Write => DmaDirection::ToDevice,
            Self::ReadWrite => DmaDirection::Bidirectional,
        }
    }
}

/// Current cache ownership state of a [`crate::DmaBuf`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoherencyState {
    /// Buffer is exclusively accessed via an uncached mapping/alias.
    UncachedExclusive,
    /// CPU caches and backing DRAM are in sync; CPU has not dirtied lines.
    CpuClean,
    /// CPU has dirtied cacheable lines not yet cleaned to DRAM.
    CpuDirty,
    /// Non-coherent devices have read-only access; DRAM matches CPU cache.
    DeviceClean,
    /// One or more non-coherent device domains (tracked by bitmask) have
    /// written directly to DRAM; CPU caches may hold stale lines.
    DeviceDirty(u64),
}

/// Cache maintenance action emitted by a [`CoherencyTracker`] transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoherencyAction {
    /// No CPU cache maintenance is needed.
    None,
    /// Clean dirty CPU cache lines to DRAM for non-coherent device visibility.
    SyncToDevice,
    /// Invalidate stale CPU cache lines before CPU reads device writes.
    SyncToCpu,
    /// Clean and invalidate CPU cache lines.
    SyncBidirectional,
}

/// Observable coherency telemetry for profiling and verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoherencyStats {
    pub state: CoherencyState,
    pub flushes_executed: u64,
    pub flushes_elided: u64,
    pub alias_rejections: u64,
}

#[derive(Debug)]
struct TrackerInner {
    state: CoherencyState,
    flushes_executed: u64,
    flushes_elided: u64,
    alias_rejections: u64,
}

/// Per-buffer cache ownership tracker embedded inside [`crate::DmaBuf`].
#[derive(Debug)]
pub struct CoherencyTracker {
    inner: Mutex<TrackerInner>,
}

impl CoherencyTracker {
    /// Creates a new tracker initialized from the backing's [`CachePolicy`].
    pub fn new(policy: CachePolicy) -> Self {
        GLOBAL_BUFFERS_CREATED.fetch_add(1, Ordering::Relaxed);
        let initial = match policy {
            CachePolicy::Uncached => {
                GLOBAL_UNCACHED_BUFFERS_CREATED.fetch_add(1, Ordering::Relaxed);
                CoherencyState::UncachedExclusive
            }
            CachePolicy::Cached | CachePolicy::WriteCombine => CoherencyState::CpuClean,
        };
        Self {
            inner: Mutex::new(TrackerInner {
                state: initial,
                flushes_executed: 0,
                flushes_elided: 0,
                alias_rejections: 0,
            }),
        }
    }

    /// Marks a cacheable buffer as potentially dirtied through a userspace CPU
    /// `mmap` so the next non-coherent device attach cleans it once even if
    /// userspace omits `DMA_BUF_IOCTL_SYNC`.
    pub fn mark_cpu_mapped_dirty(&self) {
        let mut inner = self.inner.lock();
        if matches!(
            inner.state,
            CoherencyState::CpuClean | CoherencyState::DeviceClean
        ) {
            inner.state = CoherencyState::CpuDirty;
        }
    }

    /// Returns a snapshot of the current coherency state and flush counters.
    pub fn stats(&self) -> CoherencyStats {
        let inner = self.inner.lock();
        CoherencyStats {
            state: inner.state,
            flushes_executed: inner.flushes_executed,
            flushes_elided: inner.flushes_elided,
            alias_rejections: inner.alias_rejections,
        }
    }

    /// Enforces strict cacheability alias exclusivity (F3) before creating a
    /// CPU mapping (`mmap` or kernel uncached alias).
    pub fn check_cpu_mapping_policy(&self, mapping_is_uncached: bool) -> Result<(), DmaBufError> {
        let mut inner = self.inner.lock();
        let is_uncached_exclusive = inner.state == CoherencyState::UncachedExclusive;
        if is_uncached_exclusive != mapping_is_uncached {
            inner.alias_rejections = inner.alias_rejections.saturating_add(1);
            GLOBAL_ALIAS_REJECTIONS.fetch_add(1, Ordering::Relaxed);
            return Err(DmaBufError::AliasConflict);
        }
        Ok(())
    }

    /// Transitions ownership to the CPU before CPU reads/writes.
    pub fn begin_cpu_access(&self, access: DmaAccess) -> CoherencyAction {
        let mut inner = self.inner.lock();
        match inner.state {
            CoherencyState::UncachedExclusive => {
                inner.flushes_elided = inner.flushes_elided.saturating_add(1);
                GLOBAL_FLUSHES_ELIDED.fetch_add(1, Ordering::Relaxed);
                CoherencyAction::None
            }
            CoherencyState::DeviceDirty(_) => {
                inner.flushes_executed = inner.flushes_executed.saturating_add(1);
                GLOBAL_FLUSHES_EXECUTED.fetch_add(1, Ordering::Relaxed);
                if access.has_write() {
                    inner.state = CoherencyState::CpuDirty;
                    CoherencyAction::SyncBidirectional
                } else {
                    inner.state = CoherencyState::CpuClean;
                    CoherencyAction::SyncToCpu
                }
            }
            CoherencyState::CpuClean | CoherencyState::DeviceClean => {
                if access.has_write() {
                    inner.state = CoherencyState::CpuDirty;
                } else {
                    inner.state = CoherencyState::CpuClean;
                }
                inner.flushes_elided = inner.flushes_elided.saturating_add(1);
                GLOBAL_FLUSHES_ELIDED.fetch_add(1, Ordering::Relaxed);
                CoherencyAction::None
            }
            CoherencyState::CpuDirty => {
                inner.flushes_elided = inner.flushes_elided.saturating_add(1);
                GLOBAL_FLUSHES_ELIDED.fetch_add(1, Ordering::Relaxed);
                CoherencyAction::None
            }
        }
    }

    /// Completes an explicit CPU access bracket (e.g. `DMA_BUF_SYNC_END`).
    ///
    /// When `eager_clean` is `true` and the CPU dirtied the buffer, emits a
    /// [`CoherencyAction::SyncToDevice`] immediately and returns to
    /// [`CoherencyState::CpuClean`]; otherwise keeps [`CoherencyState::CpuDirty`]
    /// so cleaning is deferred until a non-coherent device actually attaches.
    pub fn end_cpu_access(&self, access: DmaAccess, eager_clean: bool) -> CoherencyAction {
        let mut inner = self.inner.lock();
        match inner.state {
            CoherencyState::UncachedExclusive => {
                inner.flushes_elided = inner.flushes_elided.saturating_add(1);
                GLOBAL_FLUSHES_ELIDED.fetch_add(1, Ordering::Relaxed);
                CoherencyAction::None
            }
            CoherencyState::CpuDirty if eager_clean && access.has_write() => {
                inner.state = CoherencyState::CpuClean;
                inner.flushes_executed = inner.flushes_executed.saturating_add(1);
                GLOBAL_FLUSHES_EXECUTED.fetch_add(1, Ordering::Relaxed);
                CoherencyAction::SyncToDevice
            }
            _ => {
                inner.flushes_elided = inner.flushes_elided.saturating_add(1);
                GLOBAL_FLUSHES_ELIDED.fetch_add(1, Ordering::Relaxed);
                CoherencyAction::None
            }
        }
    }

    /// Transitions ownership to a device domain before submitting hardware DMA.
    ///
    /// - Coherent domains (e.g. `x86_64`) and `UncachedExclusive` buffers never
    ///   require explicit CPU cache flushes.
    /// - Pure device-to-device zero-copy handoffs (`DeviceDirty -> DeviceDirty`
    ///   or `CpuClean -> DeviceClean/DeviceDirty`) elide CPU L3 flushes completely.
    pub fn prepare_for_device(
        &self,
        domain_id: u32,
        access: DmaAccess,
        is_domain_coherent: bool,
    ) -> CoherencyAction {
        let mut inner = self.inner.lock();
        let domain_bit = 1u64 << (domain_id & 63);

        if inner.state == CoherencyState::UncachedExclusive {
            inner.flushes_elided = inner.flushes_elided.saturating_add(1);
            GLOBAL_FLUSHES_ELIDED.fetch_add(1, Ordering::Relaxed);
            return CoherencyAction::None;
        }

        if is_domain_coherent {
            if access.has_write() {
                inner.state = CoherencyState::CpuClean;
            }
            inner.flushes_elided = inner.flushes_elided.saturating_add(1);
            GLOBAL_FLUSHES_ELIDED.fetch_add(1, Ordering::Relaxed);
            return CoherencyAction::None;
        }

        match inner.state {
            CoherencyState::CpuDirty => {
                inner.flushes_executed = inner.flushes_executed.saturating_add(1);
                GLOBAL_FLUSHES_EXECUTED.fetch_add(1, Ordering::Relaxed);
                inner.state = if access.has_write() {
                    CoherencyState::DeviceDirty(domain_bit)
                } else {
                    CoherencyState::DeviceClean
                };
                CoherencyAction::SyncToDevice
            }
            CoherencyState::CpuClean | CoherencyState::DeviceClean => {
                inner.flushes_elided = inner.flushes_elided.saturating_add(1);
                GLOBAL_FLUSHES_ELIDED.fetch_add(1, Ordering::Relaxed);
                inner.state = if access.has_write() {
                    CoherencyState::DeviceDirty(domain_bit)
                } else {
                    CoherencyState::DeviceClean
                };
                CoherencyAction::None
            }
            CoherencyState::DeviceDirty(mask) => {
                inner.flushes_elided = inner.flushes_elided.saturating_add(1);
                GLOBAL_FLUSHES_ELIDED.fetch_add(1, Ordering::Relaxed);
                if access.has_write() {
                    inner.state = CoherencyState::DeviceDirty(mask | domain_bit);
                }
                CoherencyAction::None
            }
            CoherencyState::UncachedExclusive => unreachable!(),
        }
    }
}

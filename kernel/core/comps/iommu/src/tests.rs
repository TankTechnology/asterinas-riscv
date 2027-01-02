// SPDX-License-Identifier: MPL-2.0

//! Fault-injection and multi-domain zero-copy pipeline `ktest` suite (F2–F5).

use alloc::{sync::Arc, vec::Vec};
use core::{
    any::Any,
    ops::Range,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use aster_dmabuf::{
    CachePolicy, CoherencyAction, CoherencyState, DmaAccess, DmaBuf, DmaBufBacking, DmaBufError,
    DmaBufMmapPlan, DmaDirection,
};
use aster_sync::FenceTimeline;
use ostd::{
    mm::{FrameAllocOptions, HasSize, PAGE_SIZE, UFrame, USegment},
    prelude::ktest,
    sync::Mutex,
};

use crate::{
    DeviceAddrRange, DmaDomain, DmaDomainError, DomainCapabilities, DomainId, DomainMapping,
    DomainMappingCache, IovaAllocator, WindowDomain,
};

#[derive(Debug)]
struct InstrumentedBacking {
    segment: USegment,
    policy: CachePolicy,
    sync_to_dev_calls: Arc<AtomicU64>,
    sync_to_cpu_calls: Arc<AtomicU64>,
    events: Arc<Mutex<Vec<&'static str>>>,
    force_frames_mmap: bool,
}

impl Drop for InstrumentedBacking {
    fn drop(&mut self) {
        self.events.lock().push("backing_dropped");
    }
}

impl DmaBufBacking for InstrumentedBacking {
    fn exporter_name(&self) -> &'static str {
        "ktest-instrumented"
    }

    fn size(&self) -> usize {
        self.segment.size()
    }

    fn cache_policy(&self) -> CachePolicy {
        self.policy
    }

    fn contiguous_segment(&self) -> Option<&USegment> {
        Some(&self.segment)
    }

    fn mmap_plan(&self, _offset: usize, _max_len: usize) -> Result<DmaBufMmapPlan, DmaBufError> {
        if self.force_frames_mmap {
            let (frames, _) = self.export_frames()?;
            return Ok(DmaBufMmapPlan::Frames(frames));
        }
        Ok(DmaBufMmapPlan::Delegated)
    }

    fn sync_for_device(&self, _dir: DmaDirection, _range: Option<Range<usize>>) {
        self.sync_to_dev_calls.fetch_add(1, Ordering::SeqCst);
        self.events.lock().push("sync_to_device");
    }

    fn sync_for_cpu(&self, _dir: DmaDirection, _range: Option<Range<usize>>) {
        self.sync_to_cpu_calls.fetch_add(1, Ordering::SeqCst);
        self.events.lock().push("sync_to_cpu");
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug)]
struct MockSmmuDomain {
    id: DomainId,
    name: &'static str,
    alloc: IovaAllocator,
    map_calls: AtomicU64,
    unmap_calls: AtomicU64,
    events: Arc<Mutex<Vec<&'static str>>>,
}

impl MockSmmuDomain {
    fn new(id: u32, name: &'static str, events: Arc<Mutex<Vec<&'static str>>>) -> Self {
        Self {
            id: DomainId(id),
            name,
            alloc: IovaAllocator::new(0x1000_0000, 0x2000_0000),
            map_calls: AtomicU64::new(0),
            unmap_calls: AtomicU64::new(0),
            events,
        }
    }
}

impl DmaDomain for MockSmmuDomain {
    fn id(&self) -> DomainId {
        self.id
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn capabilities(&self) -> DomainCapabilities {
        DomainCapabilities {
            requires_contiguous: false,
            min_device_addr: 0,
            max_device_addr: u64::MAX,
            is_cache_coherent: false,
            supports_scatter_gather: true,
        }
    }

    fn map_frames(
        &self,
        _buf_id: u64,
        frames: &[UFrame],
        _access: DmaAccess,
    ) -> Result<DeviceAddrRange, DmaDomainError> {
        let len = frames.len() * PAGE_SIZE;
        let iova = self.alloc.alloc(len)?;
        self.map_calls.fetch_add(1, Ordering::SeqCst);
        self.events.lock().push("domain_mapped");
        Ok(DeviceAddrRange { iova, len })
    }

    fn unmap_and_invalidate(&self, range: DeviceAddrRange) {
        self.alloc.free(range.iova, range.len);
        self.unmap_calls.fetch_add(1, Ordering::SeqCst);
        self.events.lock().push("domain_unmapped_tlbi");
    }
}

struct TestBuf {
    buf: Arc<DmaBuf>,
    sync_dev: Arc<AtomicU64>,
    sync_cpu: Arc<AtomicU64>,
    events: Arc<Mutex<Vec<&'static str>>>,
}

fn new_test_buf(nframes: usize, policy: CachePolicy, force_frames_mmap: bool) -> TestBuf {
    let seg: USegment = FrameAllocOptions::new()
        .alloc_segment_with(nframes, |_| ())
        .unwrap()
        .into();
    let sync_dev = Arc::new(AtomicU64::new(0));
    let sync_cpu = Arc::new(AtomicU64::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let backing = Arc::new(InstrumentedBacking {
        segment: seg,
        policy,
        sync_to_dev_calls: Arc::clone(&sync_dev),
        sync_to_cpu_calls: Arc::clone(&sync_cpu),
        events: Arc::clone(&events),
        force_frames_mmap,
    });
    TestBuf {
        buf: DmaBuf::new(backing),
        sync_dev,
        sync_cpu,
        events,
    }
}

#[ktest]
fn f2_drop_unmaps_and_invalidates_before_backing_release() {
    let TestBuf { buf, events, .. } = new_test_buf(2, CachePolicy::Cached, false);
    let smmu = Arc::new(MockSmmuDomain::new(18, "smmu-dsp0", Arc::clone(&events)));

    let tl = FenceTimeline::new("dsp0", "compute");
    let (_, fence) = tl.alloc_fence();

    let mapping = DomainMapping::attach(smmu.clone(), buf, DmaAccess::ReadWrite).unwrap();
    mapping.attach_fence(fence);

    // Signal fence before dropping mapping (in real hardware an IRQ signals it),
    // verifying strict order: map -> unmap+TLBI -> backing_dropped.
    tl.advance();
    drop(mapping);

    let log = events.lock().clone();
    assert_eq!(
        log.as_slice(),
        &["domain_mapped", "domain_unmapped_tlbi", "backing_dropped"]
    );
    assert_eq!(smmu.map_calls.load(Ordering::SeqCst), 1);
    assert_eq!(smmu.unmap_calls.load(Ordering::SeqCst), 1);
}

#[ktest]
fn f3_strict_alias_exclusivity_rejects_mixed_cpu_views() {
    // An UncachedExclusive buffer must reject cacheable Frames mmap.
    let uncached_buf = new_test_buf(1, CachePolicy::Uncached, true).buf;
    assert_eq!(
        uncached_buf.mmap_plan(0, PAGE_SIZE).err(),
        Some(DmaBufError::AliasConflict)
    );
    assert_eq!(
        uncached_buf.check_cpu_mapping_policy(false),
        Err(DmaBufError::AliasConflict)
    );
    assert_eq!(uncached_buf.check_cpu_mapping_policy(true), Ok(()));
    assert_eq!(uncached_buf.coherency_stats().alias_rejections, 2);

    // A Cached buffer must reject uncached alias CPU views.
    let cached_buf = new_test_buf(1, CachePolicy::Cached, true).buf;
    assert_eq!(
        cached_buf.check_cpu_mapping_policy(true),
        Err(DmaBufError::AliasConflict)
    );
    assert_eq!(cached_buf.check_cpu_mapping_policy(false), Ok(()));
    assert!(cached_buf.mmap_plan(0, PAGE_SIZE).is_ok());
    assert_eq!(cached_buf.coherency_stats().alias_rejections, 1);
}

#[ktest]
fn f4_zero_cpu_flushes_across_vpu_gpu_display_handoff() {
    let TestBuf {
        buf,
        sync_dev,
        sync_cpu,
        events,
    } = new_test_buf(1, CachePolicy::Cached, false);
    let vpu = Arc::new(MockSmmuDomain::new(1, "vpu", Arc::clone(&events)));
    let gpu = Arc::new(MockSmmuDomain::new(2, "gpu", Arc::clone(&events)));
    let dc = Arc::new(MockSmmuDomain::new(3, "dc8200", Arc::clone(&events)));

    // 1. CPU writes compressed bitstream / metadata -> marks buffer CpuDirty.
    assert_eq!(
        buf.begin_cpu_access(DmaAccess::Write),
        CoherencyAction::None
    );
    assert_eq!(buf.coherency_stats().state, CoherencyState::CpuDirty);
    assert_eq!(sync_dev.load(Ordering::SeqCst), 0);

    // 2. CPU -> VPU (Write): triggers exactly ONE clean to DRAM.
    let m_vpu = DomainMapping::attach(vpu, Arc::clone(&buf), DmaAccess::Write).unwrap();
    assert_eq!(sync_dev.load(Ordering::SeqCst), 1);
    assert_eq!(sync_cpu.load(Ordering::SeqCst), 0);

    // 3. VPU -> GPU (Read) -> DC8200 (Read): ZERO CPU L3 flushes!
    let m_gpu = DomainMapping::attach(gpu, Arc::clone(&buf), DmaAccess::Read).unwrap();
    let m_dc = DomainMapping::attach(dc, Arc::clone(&buf), DmaAccess::Read).unwrap();
    assert_eq!(sync_dev.load(Ordering::SeqCst), 1);
    assert_eq!(sync_cpu.load(Ordering::SeqCst), 0);

    // 4. Device -> CPU (Read): triggers exactly ONE invalidate.
    assert_eq!(
        buf.begin_cpu_access(DmaAccess::Read),
        CoherencyAction::SyncToCpu
    );
    assert_eq!(sync_cpu.load(Ordering::SeqCst), 1);
    assert!(buf.coherency_stats().flushes_elided >= 3);

    drop(m_dc);
    drop(m_gpu);
    drop(m_vpu);
}

#[ktest]
fn f5_window_domain_rejects_out_of_window_physical_address() {
    let buf = new_test_buf(1, CachePolicy::Cached, false).buf;
    let paddr = buf.contiguous_paddr().unwrap() as u64;

    // A window strictly below `paddr` must deterministically reject the attach.
    let impossible_window = Arc::new(WindowDomain::new(
        DomainId(9),
        "restricted-32bit",
        0,
        paddr.saturating_sub(PAGE_SIZE as u64),
        false,
    ));
    let err =
        DomainMapping::attach(impossible_window, Arc::clone(&buf), DmaAccess::Read).unwrap_err();
    assert!(matches!(err, DmaDomainError::AddressOutOfWindow { .. }));

    // A window covering `paddr` succeeds cleanly.
    let valid_window = Arc::new(WindowDomain::new(
        DomainId(10),
        "valid-window",
        paddr,
        paddr + PAGE_SIZE as u64 - 1,
        false,
    ));
    let mapping = DomainMapping::attach(valid_window, buf, DmaAccess::Read).unwrap();
    assert_eq!(mapping.iova(), paddr);
}

#[ktest]
fn domain_mapping_cache_reuses_and_evicts_cleanly() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let smmu = Arc::new(MockSmmuDomain::new(19, "smmu-dsp1", Arc::clone(&events)));
    let cache = DomainMappingCache::new(smmu.clone(), 2);

    let b1 = new_test_buf(1, CachePolicy::Uncached, false).buf;
    let b2 = new_test_buf(1, CachePolicy::Uncached, false).buf;
    let b3 = new_test_buf(1, CachePolicy::Uncached, false).buf;

    let m1a = cache.get_or_attach(&b1, DmaAccess::Read).unwrap();
    let m1b = cache.get_or_attach(&b1, DmaAccess::Read).unwrap();
    assert_eq!(m1a.iova(), m1b.iova());
    assert_eq!(smmu.map_calls.load(Ordering::SeqCst), 1);

    let _m2 = cache.get_or_attach(&b2, DmaAccess::Read).unwrap();
    drop(m1a);
    drop(m1b);

    // Inserting b3 into a 2-slot cache evicts LRU (b1) and runs unmap+TLBI.
    let _m3 = cache.get_or_attach(&b3, DmaAccess::Read).unwrap();
    let stats = cache.stats();
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.misses, 3);
    assert_eq!(stats.evictions, 1);
    assert_eq!(smmu.unmap_calls.load(Ordering::SeqCst), 1);

    let cleared = AtomicBool::new(false);
    cache.clear();
    cleared.store(true, Ordering::Relaxed);
    assert!(cleared.load(Ordering::Relaxed));
    assert_eq!(cache.stats().entries, 0);
}

#[ktest]
fn x86_vtd_domain_capabilities_and_mapping_contract() {
    let vtd = Arc::new(crate::X86VtdDomain::new(DomainId(100), "x86-vtd-test"));
    let caps = vtd.capabilities();
    assert!(!caps.requires_contiguous);
    assert!(caps.supports_scatter_gather);
    assert!(caps.is_cache_coherent);
    assert_eq!(caps.min_device_addr, crate::X86VtdDomain::IOVA_WINDOW_START);

    let buf = new_test_buf(2, CachePolicy::Cached, false).buf;
    if crate::X86VtdDomain::is_available() {
        let mapping = DomainMapping::attach(vtd, buf, DmaAccess::ReadWrite).unwrap();
        assert!(mapping.iova() >= crate::X86VtdDomain::IOVA_WINDOW_START);
        assert_eq!(mapping.len(), 2 * PAGE_SIZE);
        drop(mapping);
    } else {
        // Without VT-d enabled in QEMU (no intel-iommu device), attach cleanly
        // returns `MappingFailed` instead of panicking or leaking IOVAs.
        let err = DomainMapping::attach(vtd, buf, DmaAccess::ReadWrite).unwrap_err();
        assert_eq!(err, DmaDomainError::MappingFailed);
    }
}

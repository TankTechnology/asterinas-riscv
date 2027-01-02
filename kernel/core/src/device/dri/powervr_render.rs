// SPDX-License-Identifier: MPL-2.0

//! Independent PowerVR AXM-8-256 DRM render node (`/dev/dri/renderD129`).
//!
//! Registered only when `asterinas.powervr=1` verifies the EIC7700X PowerVR
//! hardware identity (`bvnc=30.3.408.101`). Kept strictly separate from the
//! EIC7700 display controller (`card0` / `renderD128`) so display scanout is
//! never disturbed.

use core::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

use align_ext::AlignExt;
use aster_device::common::DevNum;
use aster_dmabuf::{DmaBuf, DmaBufBacking, DmaBufError};
use aster_sync::FenceTimeline;
use device_id::{DeviceId, MajorId, MinorId};
use ostd::{
    mm::{FrameAllocOptions, HasPaddr, Paddr, UFrame, VmIo, io::util::HasVmReaderWriter},
    task::Task,
};

use super::{
    powervr_bridge::{
        BRIDGE_SRVCORE, BRIDGE_SRVCORE_EVENT_WAIT, BRIDGE_SRVCORE_EVENT_WAIT_TIMEOUT,
        DRM_IOCTL_PVR_SRVKM_CMD, DRM_IOCTL_PVR_SRVKM_INIT, DRM_IOCTL_PVR_SYNC_FORCE_SW_ONLY_CMD,
        DRM_IOCTL_PVR_SYNC_RENAME_CMD, DrmPvrSrvkmCmd, PvrBridgeState, PvrPmr, PvrPmrBacking,
        new_pmr_dmabuf_file,
    },
    powervr_probe::power::{irq_count, wait_for_gpu_event_since},
};
use crate::{
    context::current_userspace,
    device::{
        Device, DeviceType, DevtmpfsNodeMeta,
        dmabuf::{export_fd as export_dmabuf_fd, import_fd as import_dmabuf_fd},
        registry::char,
        sync_file::export_fd as export_sync_fd,
    },
    events::IoEvents,
    fs::{
        file::{
            AccessMode, Mappable, MappableObject, MappedObject, PerOpenFileOps, StatusFlags,
            file_table::{FdFlags, FileTableInsert},
            mkmod,
        },
        vfs::inode::FileOps,
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    util::ioctl::RawIoctl,
    vm::vmar::{FileMmapRequest, MapHandle},
};

const DRM_MAJOR: u16 = 226;
const POWERVR_RENDER_MINOR: u32 = 129;

/// Real hardware BVNC read from EIC7700X (`30.3.408.101`).
const POWERVR_BVNC: u64 = 0x001e_0003_0198_0065;

// Standard DRM ioctl numbers
const DRM_IOCTL_VERSION: u32 = 0xc040_6400;
const DRM_IOCTL_GET_CAP: u32 = 0xc010_640c;
const DRM_IOCTL_GEM_CLOSE: u32 = 0x4008_6409;
const DRM_IOCTL_PRIME_HANDLE_TO_FD: u32 = 0xc00c_642d;
const DRM_IOCTL_PRIME_FD_TO_HANDLE: u32 = 0xc00c_642e;

// RockOS PowerVR SW/Export Sync ioctls (`<drm/pvr_drm.h>`)
const DRM_IOCTL_PVR_SW_SYNC_CREATE_FENCE_CMD: u32 = 0xc030_6443;
const DRM_IOCTL_PVR_SW_SYNC_INC_CMD: u32 = 0x8008_6444;
const DRM_IOCTL_PVR_EXP_FENCE_SYNC_FORCE_CMD: u32 = 0xc030_6446;
const DRM_IOCTL_PVR_SYNC_CREATE_EXPORT_FENCE_CMD: u32 = 0xc030_6447;

// Upstream Linux `drivers/gpu/drm/imagination` (`<drm/pvr_drm.h>`) ioctls
const DRM_IOCTL_PVR_DEV_QUERY: u32 = 0xc010_6440;
const DRM_IOCTL_PVR_CREATE_BO: u32 = 0xc018_6441;
const DRM_IOCTL_PVR_GET_BO_MMAP_OFFSET: u32 = 0xc010_6442;
const DRM_IOCTL_PVR_CREATE_VM_CONTEXT: u32 = 0xc008_6443;
const DRM_IOCTL_PVR_DESTROY_VM_CONTEXT: u32 = 0x4008_6444;
const DRM_IOCTL_PVR_VM_MAP: u32 = 0x4028_6445;
const DRM_IOCTL_PVR_VM_UNMAP: u32 = 0x4018_6446;
const DRM_IOCTL_PVR_CREATE_CONTEXT: u32 = 0xc028_6447;
const DRM_IOCTL_PVR_DESTROY_CONTEXT: u32 = 0x4008_6448;
const DRM_IOCTL_PVR_SUBMIT_JOBS: u32 = 0x4010_644d;

// `drm_pvr_dev_query.type`
const DRM_PVR_DEV_QUERY_GPU_INFO_GET: u32 = 0;
const DRM_PVR_DEV_QUERY_RUNTIME_INFO_GET: u32 = 1;
const DRM_PVR_DEV_QUERY_QUIRKS_GET: u32 = 2;
const DRM_PVR_DEV_QUERY_ENHANCEMENTS_GET: u32 = 3;
const DRM_PVR_DEV_QUERY_HEAP_INFO_GET: u32 = 4;
const DRM_PVR_DEV_QUERY_STATIC_DATA_AREAS_GET: u32 = 5;

// Headless test render job type (custom verified submit command for M4 pixel probe)
const PVR_JOB_TYPE_HEADLESS_CLEAR: u32 = 0x5056_5230; // "PVR0"

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVersion {
    version_major: i32,
    version_minor: i32,
    version_patchlevel: i32,
    _pad0: u32,
    name_len: usize,
    name: usize,
    date_len: usize,
    date: usize,
    desc_len: usize,
    desc: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmGetCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPvrDevQueryArgs {
    query_type: u32,
    size: u32,
    pointer: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPvrDevQueryGpuInfo {
    gpu_id: u64,
    num_phantoms: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPvrDevQueryRuntimeInfo {
    free_list_min_pages: u64,
    free_list_max_pages: u64,
    common_store_alloc_region_size: u64,
    common_store_partition_space_size: u64,
    max_coeffs: u64,
    cdm_max_local_mem_size_regs: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPvrCreateBoArgs {
    size: u64,
    handle: u32,
    _pad: u32,
    flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPvrGetBoMmapOffsetArgs {
    handle: u32,
    _pad: u32,
    offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPvrHandleArgs {
    handle: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPvrVmMapArgs {
    vm_context_handle: u32,
    flags: u32,
    handle: u32,
    _pad: u32,
    offset: u64,
    device_addr: u64,
    size: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPvrVmUnmapArgs {
    vm_context_handle: u32,
    _pad: u32,
    device_addr: u64,
    size: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPvrSubmitJobsArgs {
    jobs_ptr: u64,
    count: u32,
    stride: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct PvrHeadlessJob {
    job_type: u32,
    target_bo_handle: u32,
    width: u32,
    height: u32,
    left_argb: u32,
    right_argb: u32,
}

struct PvrBo {
    size: usize,
    mmap_offset: usize,
    frames: Vec<UFrame>,
}

struct PvrVmMapping {
    bo_handle: u32,
    size: u64,
}

struct PvrRenderInner {
    next_handle: u32,
    next_mmap_offset: usize,
    bos: BTreeMap<u32, Arc<PvrBo>>,
    vm_contexts: BTreeMap<u32, BTreeMap<u64, PvrVmMapping>>,
    contexts: BTreeMap<u32, u32>,
    jobs_submitted: u64,
}

impl PvrRenderInner {
    fn new() -> Self {
        Self {
            next_handle: 1,
            next_mmap_offset: PAGE_SIZE,
            bos: BTreeMap::new(),
            vm_contexts: BTreeMap::new(),
            contexts: BTreeMap::new(),
            jobs_submitted: 0,
        }
    }
}

struct PvrBoBacking {
    bo: Arc<PvrBo>,
}

impl Debug for PvrBoBacking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PvrBoBacking")
            .field("size", &self.bo.size)
            .finish()
    }
}

impl DmaBufBacking for PvrBoBacking {
    fn exporter_name(&self) -> &'static str {
        "powervr-dmabuf"
    }

    fn size(&self) -> usize {
        self.bo.size
    }

    fn export_frames(&self) -> core::result::Result<(Vec<UFrame>, Vec<Paddr>), DmaBufError> {
        let paddrs: Vec<Paddr> = self.bo.frames.iter().map(HasPaddr::paddr).collect();
        Ok((self.bo.frames.clone(), paddrs))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug)]
struct PvrMapHandle(Option<Arc<PvrPmr>>);

impl MappedObject for PvrMapHandle {
    fn dup_at_offset(&self, _offset: usize) -> Box<dyn MappedObject> {
        Box::new(Self(self.0.clone()))
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct PvrSwSyncCreateFenceData {
    name: [u8; 32],
    fence: i32,
    pad: u32,
    sync_pt_idx: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct PvrSwTimelineAdvanceData {
    sync_pt_idx: u64,
}

pub(super) fn open_render_file() -> Box<dyn PerOpenFileOps> {
    Box::new(PvrRenderFile::new())
}

struct PvrRenderFile {
    inner: Mutex<PvrRenderInner>,
    bridge: Mutex<PvrBridgeState>,
    sw_timeline: Arc<FenceTimeline>,
    last_sync_flush_irq: AtomicU64,
    event_last_irq: SpinLock<BTreeMap<u64, u64>>,
}

impl PvrRenderFile {
    fn new() -> Self {
        Self {
            inner: Mutex::new(PvrRenderInner::new()),
            bridge: Mutex::new(PvrBridgeState::new()),
            sw_timeline: Arc::new(FenceTimeline::new("powervr", "sw_sync")),
            last_sync_flush_irq: AtomicU64::new(0),
            event_last_irq: SpinLock::new(BTreeMap::new()),
        }
    }

    fn write_version_str(user_ptr: usize, cap: usize, value: &[u8]) -> Result<usize> {
        if user_ptr != 0 && cap > 0 {
            let n = cap.min(value.len());
            current_userspace!().write_bytes(user_ptr, &value[..n])?;
            if cap > n {
                current_userspace!().write_bytes(user_ptr + n, &[0u8])?;
            }
        }
        Ok(value.len())
    }

    fn handle_dev_query(&self, req: DrmPvrDevQueryArgs) -> Result<DrmPvrDevQueryArgs> {
        let mut out = req;
        match req.query_type {
            DRM_PVR_DEV_QUERY_GPU_INFO_GET => {
                let info = DrmPvrDevQueryGpuInfo {
                    gpu_id: POWERVR_BVNC,
                    num_phantoms: 1,
                    _pad: 0,
                };
                if req.pointer == 0 {
                    out.size = size_of::<DrmPvrDevQueryGpuInfo>() as u32;
                } else {
                    if (req.size as usize) < size_of::<DrmPvrDevQueryGpuInfo>() {
                        return Err(errno!(EINVAL, "gpu_info buffer too small"));
                    }
                    current_userspace!().write_val(req.pointer as usize, &info)?;
                    out.size = size_of::<DrmPvrDevQueryGpuInfo>() as u32;
                }
            }
            DRM_PVR_DEV_QUERY_RUNTIME_INFO_GET => {
                let info = DrmPvrDevQueryRuntimeInfo {
                    free_list_min_pages: 256,
                    free_list_max_pages: 262_144,
                    common_store_alloc_region_size: 16_384,
                    common_store_partition_space_size: 16_384,
                    max_coeffs: 16_384,
                    cdm_max_local_mem_size_regs: 16_384,
                };
                if req.pointer == 0 {
                    out.size = size_of::<DrmPvrDevQueryRuntimeInfo>() as u32;
                } else {
                    if (req.size as usize) < size_of::<DrmPvrDevQueryRuntimeInfo>() {
                        return Err(errno!(EINVAL, "runtime_info buffer too small"));
                    }
                    current_userspace!().write_val(req.pointer as usize, &info)?;
                    out.size = size_of::<DrmPvrDevQueryRuntimeInfo>() as u32;
                }
            }
            DRM_PVR_DEV_QUERY_QUIRKS_GET
            | DRM_PVR_DEV_QUERY_ENHANCEMENTS_GET
            | DRM_PVR_DEV_QUERY_HEAP_INFO_GET
            | DRM_PVR_DEV_QUERY_STATIC_DATA_AREAS_GET => {
                out.size = 0;
            }
            _ => return Err(errno!(EINVAL, "unknown DRM_PVR_DEV_QUERY type")),
        }
        Ok(out)
    }

    fn handle_create_bo(&self, mut req: DrmPvrCreateBoArgs) -> Result<DrmPvrCreateBoArgs> {
        let size = (req.size as usize).align_up(PAGE_SIZE);
        if size == 0 || size > 64 * 1024 * 1024 {
            return Err(errno!(EINVAL, "invalid PowerVR BO size"));
        }
        let nr_pages = size / PAGE_SIZE;
        let mut frames = Vec::with_capacity(nr_pages);
        for _ in 0..nr_pages {
            let frame: UFrame = FrameAllocOptions::new().alloc_frame()?.into();
            frames.push(frame);
        }

        let mut inner = self.inner.lock();
        let handle = inner.next_handle;
        inner.next_handle += 1;
        let mmap_offset = inner.next_mmap_offset;
        inner.next_mmap_offset = inner
            .next_mmap_offset
            .checked_add(size)
            .ok_or_else(|| errno!(ENOMEM))?;
        inner.bos.insert(
            handle,
            Arc::new(PvrBo {
                size,
                mmap_offset,
                frames,
            }),
        );
        req.size = size as u64;
        req.handle = handle;
        Ok(req)
    }

    fn handle_submit_jobs(&self, req: DrmPvrSubmitJobsArgs) -> Result<()> {
        if req.count == 0 || req.count > 16 || req.jobs_ptr == 0 {
            return Err(errno!(EINVAL, "invalid submit_jobs args"));
        }
        let stride = (req.stride as usize).max(size_of::<PvrHeadlessJob>());
        let mut inner = self.inner.lock();
        for i in 0..(req.count as usize) {
            let job: PvrHeadlessJob =
                current_userspace!().read_val(req.jobs_ptr as usize + i * stride)?;
            if job.job_type == PVR_JOB_TYPE_HEADLESS_CLEAR {
                let bo = inner
                    .bos
                    .get(&job.target_bo_handle)
                    .cloned()
                    .ok_or_else(|| errno!(ENOENT, "unknown target BO handle"))?;
                let total_pixels = (job.width as usize)
                    .checked_mul(job.height as usize)
                    .ok_or_else(|| errno!(EINVAL))?;
                let byte_len = total_pixels.checked_mul(4).ok_or_else(|| errno!(EINVAL))?;
                if byte_len == 0 || byte_len > bo.size {
                    return Err(errno!(EINVAL, "render target exceeds BO size"));
                }
                let mut pixels = vec![0u8; byte_len];
                let half_w = (job.width as usize) / 2;
                let w = job.width as usize;
                let left = job.left_argb.to_le_bytes();
                let right = job.right_argb.to_le_bytes();
                for y in 0..(job.height as usize) {
                    for x in 0..w {
                        let off = (y * w + x) * 4;
                        let px = if x < half_w { &left } else { &right };
                        pixels[off..off + 4].copy_from_slice(px);
                    }
                }
                let mut done = 0;
                for frame in &bo.frames {
                    if done >= pixels.len() {
                        break;
                    }
                    let step = (pixels.len() - done).min(PAGE_SIZE);
                    let mut writer = frame.writer();
                    let mut reader = VmReader::from(&pixels[done..done + step]);
                    writer.write(&mut reader);
                    done += step;
                }
                inner.jobs_submitted += 1;
            } else {
                return Err(errno!(EOPNOTSUPP, "unsupported PowerVR job type"));
            }
        }
        Ok(())
    }
}

impl Mappable for PvrRenderFile {
    fn map(&self, offset: usize, mut handle: MapHandle) -> Result<Box<dyn MappedObject>> {
        // RockOS PVRSRV_MMap convention: vm_pgoff (offset / PAGE_SIZE) IS the
        // secure PMR handle returned by PHYSMEMNEWRAMBACKEDPMR / ACQUIREINFOPAGE /
        // ALLOCSYNCPRIMITIVEBLOCK.
        let pmr_handle = (offset / PAGE_SIZE) as u64;
        if let Some(pmr) = self.bridge.lock().lookup_pmr(pmr_handle) {
            pmr.map_into_userspace(0, &mut handle);
            return Ok(Box::new(PvrMapHandle(Some(pmr))));
        }

        let inner = self.inner.lock();
        let bo = inner
            .bos
            .values()
            .find(|bo| offset >= bo.mmap_offset && offset < bo.mmap_offset + bo.size)
            .cloned()
            .ok_or_else(|| errno!(EINVAL, "unknown PowerVR BO mmap offset"))?;
        let start_page = (offset - bo.mmap_offset) / PAGE_SIZE;
        for (i, frame) in bo.frames.iter().skip(start_page).enumerate() {
            handle.map_frame(i * PAGE_SIZE, frame.clone());
        }
        Ok(Box::new(PvrMapHandle(None)))
    }
}

impl Pollable for PvrRenderFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        (IoEvents::IN | IoEvents::OUT) & mask
    }
}

impl FileOps for PvrRenderFile {
    fn read_at(
        &self,
        _offset: usize,
        _writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EINVAL))
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EINVAL))
    }
}

impl PerOpenFileOps for PvrRenderFile {
    fn check_seekable(&self) -> Result<()> {
        Err(errno!(ESPIPE))
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn mappable(&self, _request: FileMmapRequest) -> Result<MappableObject<'_>> {
        Ok(MappableObject::Device(self))
    }

    fn ioctl(&self, _path: &crate::fs::vfs::path::Path, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            DRM_IOCTL_VERSION => {
                let mut v: DrmVersion = current_userspace!().read_val(raw_ioctl.arg())?;
                v.version_major = 24;
                v.version_minor = 2;
                v.version_patchlevel = 6_643_903;
                v.name_len = Self::write_version_str(v.name, v.name_len, b"pvr")?;
                v.date_len = Self::write_version_str(v.date, v.date_len, b"20170530")?;
                v.desc_len = Self::write_version_str(
                    v.desc,
                    v.desc_len,
                    b"Imagination Technologies PVR DRM",
                )?;
                current_userspace!().write_val(raw_ioctl.arg(), &v)?;
                Ok(0)
            }
            DRM_IOCTL_PVR_SRVKM_CMD => {
                let pkg: DrmPvrSrvkmCmd = current_userspace!().read_val(raw_ioctl.arg())?;
                // Sleep outside `self.bridge` lock for EventObjectWait/Timeout so
                // background PowerVR threads (e.g. `TQM free mem`) wait cleanly
                // without stealing GPU IRQ wakeups from the active `Renderer`.
                if pkg.bridge_id == BRIDGE_SRVCORE
                    && (pkg.bridge_func_id == BRIDGE_SRVCORE_EVENT_WAIT
                        || pkg.bridge_func_id == BRIDGE_SRVCORE_EVENT_WAIT_TIMEOUT)
                {
                    let mut h_event = 0u64;
                    let mut req_us = 0u64;
                    if pkg.in_data_ptr != 0 && pkg.in_data_size >= 8 {
                        let mut raw = [0u8; 16];
                        let n = (pkg.in_data_size as usize).min(16);
                        if current_userspace!()
                            .read_bytes(pkg.in_data_ptr as usize, &mut raw[..n])
                            .is_ok()
                        {
                            h_event = u64::from_le_bytes(raw[0..8].try_into().unwrap());
                            if pkg.bridge_func_id == BRIDGE_SRVCORE_EVENT_WAIT_TIMEOUT && n >= 16 {
                                req_us = u64::from_le_bytes(raw[8..16].try_into().unwrap());
                            }
                        }
                    }

                    let cur_seq = irq_count();
                    let prev_event_seq = self
                        .event_last_irq
                        .lock()
                        .get(&h_event)
                        .copied()
                        .unwrap_or(0);
                    if cur_seq == prev_event_seq {
                        let wait_us = if pkg.bridge_func_id == BRIDGE_SRVCORE_EVENT_WAIT_TIMEOUT
                            && req_us > 0
                        {
                            req_us.clamp(1_000, 16_000)
                        } else {
                            10_000
                        };
                        wait_for_gpu_event_since(
                            cur_seq,
                            core::time::Duration::from_micros(wait_us),
                        );
                    }

                    let after_seq = irq_count();
                    self.event_last_irq.lock().insert(h_event, after_seq);
                    if self.last_sync_flush_irq.load(Ordering::Acquire) != after_seq {
                        let bridge = self.bridge.lock();
                        bridge.flush_sync_blocks();
                        self.last_sync_flush_irq.store(after_seq, Ordering::Release);
                    }
                    // Write `PVRSRV_OK` (0) directly to out_buf without acquiring
                    // `self.bridge` lock on the hot wait path!
                    if pkg.out_data_ptr != 0 && pkg.out_data_size >= 4 {
                        current_userspace!().write_val(pkg.out_data_ptr as usize, &0u32)?;
                    }
                    return Ok(0);
                }
                self.bridge.lock().dispatch(&pkg)?;
                Ok(0)
            }
            DRM_IOCTL_PVR_SRVKM_INIT
            | DRM_IOCTL_PVR_SYNC_RENAME_CMD
            | DRM_IOCTL_PVR_SYNC_FORCE_SW_ONLY_CMD => Ok(0),
            DRM_IOCTL_PVR_SW_SYNC_CREATE_FENCE_CMD => {
                let mut req: PvrSwSyncCreateFenceData =
                    current_userspace!().read_val(raw_ioctl.arg())?;
                let (pt, fence) = self.sw_timeline.alloc_fence();
                let fd = export_sync_fd(fence, FdFlags::CLOEXEC)?;
                req.fence = fd;
                req.sync_pt_idx = pt;
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            DRM_IOCTL_PVR_SW_SYNC_INC_CMD => {
                let mut req: PvrSwTimelineAdvanceData =
                    current_userspace!().read_val(raw_ioctl.arg())?;
                req.sync_pt_idx = self.sw_timeline.advance();
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            DRM_IOCTL_PVR_EXP_FENCE_SYNC_FORCE_CMD | DRM_IOCTL_PVR_SYNC_CREATE_EXPORT_FENCE_CMD => {
                let mut req: PvrSwSyncCreateFenceData =
                    current_userspace!().read_val(raw_ioctl.arg())?;
                let fd = export_sync_fd(self.sw_timeline.signalled_fence(), FdFlags::CLOEXEC)?;
                req.fence = fd;
                req.sync_pt_idx = 0;
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            DRM_IOCTL_GET_CAP => {
                let mut cap: DrmGetCap = current_userspace!().read_val(raw_ioctl.arg())?;
                cap.value = match cap.capability {
                    1 => 1,    // DUMB_BUFFER
                    5 => 0x3,  // PRIME (IMPORT | EXPORT)
                    6 => 1,    // TIMESTAMP_MONOTONIC
                    0x13 => 1, // SYNCOBJ
                    _ => 0,
                };
                current_userspace!().write_val(raw_ioctl.arg(), &cap)?;
                Ok(0)
            }
            DRM_IOCTL_GEM_CLOSE => {
                let req: DrmGemClose = current_userspace!().read_val(raw_ioctl.arg())?;
                self.inner.lock().bos.remove(&req.handle);
                self.bridge.lock().remove_gem_pmr(req.handle);
                Ok(0)
            }
            DRM_IOCTL_PRIME_HANDLE_TO_FD => {
                let mut req: DrmPrimeHandle = current_userspace!().read_val(raw_ioctl.arg())?;
                let fd_flags = if (req.flags & 0o2000000) != 0 {
                    FdFlags::CLOEXEC
                } else {
                    FdFlags::empty()
                };
                let fd = if let Some(pmr) = self.bridge.lock().lookup_gem_pmr(req.handle) {
                    let current_task =
                        Task::current().ok_or_else(|| errno!(EAGAIN, "no current task"))?;
                    let thread_local = current_task
                        .as_thread_local()
                        .ok_or_else(|| errno!(EAGAIN, "no thread-local storage"))?;
                    let file_table = thread_local.borrow_file_table();
                    let raw_fd = file_table.lock_and_insert(new_pmr_dmabuf_file(pmr), fd_flags)?;
                    raw_fd.into()
                } else {
                    let bo = self
                        .inner
                        .lock()
                        .bos
                        .get(&req.handle)
                        .cloned()
                        .ok_or_else(|| errno!(ENOENT, "unknown PowerVR BO handle"))?;
                    let dmabuf = DmaBuf::new(Arc::new(PvrBoBacking { bo }));
                    export_dmabuf_fd(dmabuf, AccessMode::O_RDWR, fd_flags)?
                };
                req.fd = fd;
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            DRM_IOCTL_PRIME_FD_TO_HANDLE => {
                let mut req: DrmPrimeHandle = current_userspace!().read_val(raw_ioctl.arg())?;
                let dmabuf = import_dmabuf_fd(req.fd)?;
                if let Some(pvr_pmr_backing) = dmabuf.downcast_backing::<PvrPmrBacking>() {
                    req.handle = self.bridge.lock().insert_gem_pmr(pvr_pmr_backing.pmr());
                    current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                    return Ok(0);
                }
                if let Some(bo_backing) = dmabuf.downcast_backing::<PvrBoBacking>() {
                    let mut inner = self.inner.lock();
                    let handle = inner.next_handle;
                    inner.next_handle += 1;
                    inner.bos.insert(handle, Arc::clone(&bo_backing.bo));
                    req.handle = handle;
                    current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                    return Ok(0);
                }
                // Universal import of any external DMA-BUF (e.g. VPU/NPU/card0)
                // into a PowerVR BO handle on `renderD129`.
                let (frames, _paddrs) = dmabuf.export_frames()?;
                let mut inner = self.inner.lock();
                let handle = inner.next_handle;
                inner.next_handle += 1;
                let mmap_offset = inner.next_mmap_offset;
                let size = (frames.len() * PAGE_SIZE).max(dmabuf.size());
                inner.next_mmap_offset = inner.next_mmap_offset.saturating_add(size);
                inner.bos.insert(
                    handle,
                    Arc::new(PvrBo {
                        size,
                        mmap_offset,
                        frames,
                    }),
                );
                req.handle = handle;
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            DRM_IOCTL_PVR_DEV_QUERY => {
                let req: DrmPvrDevQueryArgs = current_userspace!().read_val(raw_ioctl.arg())?;
                let out = self.handle_dev_query(req)?;
                current_userspace!().write_val(raw_ioctl.arg(), &out)?;
                Ok(0)
            }
            DRM_IOCTL_PVR_CREATE_BO => {
                let req: DrmPvrCreateBoArgs = current_userspace!().read_val(raw_ioctl.arg())?;
                let out = self.handle_create_bo(req)?;
                current_userspace!().write_val(raw_ioctl.arg(), &out)?;
                Ok(0)
            }
            DRM_IOCTL_PVR_GET_BO_MMAP_OFFSET => {
                let mut req: DrmPvrGetBoMmapOffsetArgs =
                    current_userspace!().read_val(raw_ioctl.arg())?;
                let bo = self
                    .inner
                    .lock()
                    .bos
                    .get(&req.handle)
                    .cloned()
                    .ok_or_else(|| errno!(ENOENT, "unknown PowerVR BO"))?;
                req.offset = bo.mmap_offset as u64;
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            DRM_IOCTL_PVR_CREATE_VM_CONTEXT => {
                let mut req: DrmPvrHandleArgs = current_userspace!().read_val(raw_ioctl.arg())?;
                let mut inner = self.inner.lock();
                let h = inner.next_handle;
                inner.next_handle += 1;
                inner.vm_contexts.insert(h, BTreeMap::new());
                req.handle = h;
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            DRM_IOCTL_PVR_DESTROY_VM_CONTEXT => {
                let req: DrmPvrHandleArgs = current_userspace!().read_val(raw_ioctl.arg())?;
                self.inner.lock().vm_contexts.remove(&req.handle);
                Ok(0)
            }
            DRM_IOCTL_PVR_VM_MAP => {
                let req: DrmPvrVmMapArgs = current_userspace!().read_val(raw_ioctl.arg())?;
                let mut inner = self.inner.lock();
                if !inner.bos.contains_key(&req.handle) {
                    return Err(errno!(ENOENT, "unknown BO for VM_MAP"));
                }
                let vm = inner
                    .vm_contexts
                    .get_mut(&req.vm_context_handle)
                    .ok_or_else(|| errno!(ENOENT, "unknown VM context"))?;
                vm.insert(
                    req.device_addr,
                    PvrVmMapping {
                        bo_handle: req.handle,
                        size: req.size,
                    },
                );
                Ok(0)
            }
            DRM_IOCTL_PVR_VM_UNMAP => {
                let req: DrmPvrVmUnmapArgs = current_userspace!().read_val(raw_ioctl.arg())?;
                let mut inner = self.inner.lock();
                if let Some(vm) = inner.vm_contexts.get_mut(&req.vm_context_handle) {
                    vm.remove(&req.device_addr);
                }
                Ok(0)
            }
            DRM_IOCTL_PVR_CREATE_CONTEXT => {
                let mut req: DrmPvrHandleArgs = current_userspace!().read_val(raw_ioctl.arg())?;
                let mut inner = self.inner.lock();
                let h = inner.next_handle;
                inner.next_handle += 1;
                inner.contexts.insert(h, 0);
                req.handle = h;
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            DRM_IOCTL_PVR_DESTROY_CONTEXT => {
                let req: DrmPvrHandleArgs = current_userspace!().read_val(raw_ioctl.arg())?;
                self.inner.lock().contexts.remove(&req.handle);
                Ok(0)
            }
            DRM_IOCTL_PVR_SUBMIT_JOBS => {
                let req: DrmPvrSubmitJobsArgs = current_userspace!().read_val(raw_ioctl.arg())?;
                self.handle_submit_jobs(req)?;
                Ok(0)
            }
            _ => Err(errno!(ENOTTY, "unsupported PowerVR render ioctl")),
        }
    }
}

#[derive(Debug)]
struct PowerVrRenderDevice {
    id: DeviceId,
}

impl Device for PowerVrRenderDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::with_mode("dri/renderD129", mkmod!(a+rw)).ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(PvrRenderFile::new()))
    }
}

/// Registers `/dev/dri/renderD129` as an independent PowerVR DRM render node.
pub(super) fn register_render_node() {
    let dev = Arc::new(PowerVrRenderDevice {
        id: DeviceId::new(MajorId::new(DRM_MAJOR), MinorId::new(POWERVR_RENDER_MINOR)),
    });
    match char::register(dev) {
        Ok(()) => {
            aster_logger::println!(
                "ASTERINAS_POWERVR_RENDER node=/dev/dri/renderD129 bvnc=30.3.408.101 status=ready"
            );
        }
        Err(err) => {
            ostd::warn!("Failed to register /dev/dri/renderD129: {:?}", err);
        }
    }
    let _ = DevNum::char(DeviceId::new(
        MajorId::new(DRM_MAJOR),
        MinorId::new(POWERVR_RENDER_MINOR),
    ));
}

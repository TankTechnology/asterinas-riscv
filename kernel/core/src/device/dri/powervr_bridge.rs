// SPDX-License-Identifier: MPL-2.0

//! RockOS/Volcanic `PVR_SRVKM_CMD` (`0xc020_6440`) kernel bridge for
//! PowerVR AXM-8-256 (`bvnc=30.3.408.101`) on `/dev/dri/renderD129`.
//!
//! Translates the 26 traced userspace bridge calls from `libsrv_um.so` /
//! `libGLESv2_PVR_MESA.so` into real GPU 4-level MMU mappings, Die-0 PMR
//! allocations, EIC7700 L3 cache flushes, and live META KCCB / Client-CCB
//! hardware submissions (`RGXKickTA3D2` / `RGXTDMSubmitTransfer2`).

use core::{
    fmt,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use ostd::{
    io::IoMem,
    mm::{FrameAllocOptions, HasPaddr, UFrame, VmIo, VmIoOnce},
    task::Task,
};

static KICK_LOG_COUNT: AtomicU32 = AtomicU32::new(0);
static TIMEOUT_LOG_COUNT: AtomicU32 = AtomicU32::new(0);
static TDM_TIMEOUT_LOG_COUNT: AtomicU32 = AtomicU32::new(0);
static UNHANDLED_BRIDGE_LOG_COUNT: AtomicU32 = AtomicU32::new(0);
/// Tracks active GPU Client CCBs `(ctl_gpu_vaddr, target_woff)` submitted
/// asynchronously so cross-context handoffs (e.g. Firefox -> Weston),
/// DC8000 scanout flips, TDM transfers, and context teardown drain cleanly
/// outside the global `POWERVR_RUNTIME` lock.
static PENDING_CCBS: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());

fn record_pending_ccb(ctl_gpu_vaddr: usize, target_woff: u32) {
    let mut pending = PENDING_CCBS.lock();
    if let Some(entry) = pending.iter_mut().find(|(ctl, _)| *ctl == ctl_gpu_vaddr) {
        entry.1 = target_woff;
    } else {
        pending.push((ctl_gpu_vaddr, target_woff));
    }
}

#[inline]
fn ccb_reached(roff: u32, target: u32) -> bool {
    // Modular half-ring comparison: returns true when `roff == target` OR when
    // concurrent pipelined submissions on the same CCB have already advanced
    // `roff` past `target` (preventing false 250 ms timeouts!).
    (roff.wrapping_sub(target) & CLIENT_CCB_WRAP_MASK) < (CLIENT_CCB_SIZE as u32 / 2)
}

fn log_ccb_timeout(tag: &str, target: u32, roff: u32) {
    let allow = if tag == "TDM" {
        TDM_TIMEOUT_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 16
    } else {
        TIMEOUT_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 24
    };
    if allow {
        let _ = with_runtime(|rt| {
            let st = rt.firmware_status_summary().unwrap_or((0, 0, 0, 0));
            let (f1, fpm) = rt.read_mmu_faults();
            let hwr = rt.hwr_first_record();
            ostd::warn!(
                "ASTERINAS_POWERVR_CCB_TIMEOUT tag={} target={} roff={} st={:?} f1={:#x} fpm={:#x} hwr={:#x?} irq={}",
                tag,
                target,
                roff,
                st,
                f1,
                fpm,
                hwr,
                irq_count()
            );
            Ok(())
        });
    }
}

fn wait_ccb_target_unlocked(tag: &str, ctl_gpu_vaddr: usize, target: u32, timeout_ms: u64) -> u32 {
    let start = aster_time::read_monotonic_time();
    let deadline = start + core::time::Duration::from_millis(timeout_ms);
    let spin_until = start + core::time::Duration::from_micros(120);
    let mut roff = 0u32;
    loop {
        let irq_seq = irq_count();
        let mut ctl = [0u8; 8];
        let read_ok = with_runtime(|rt| rt.read_fw_bytes(ctl_gpu_vaddr, &mut ctl)).is_ok();
        if read_ok {
            roff = u32::from_le_bytes(ctl[4..8].try_into().unwrap());
            if ccb_reached(roff, target) {
                return roff;
            }
        } else {
            return target;
        }
        let now = aster_time::read_monotonic_time();
        if now >= deadline {
            break;
        }
        if now < spin_until {
            core::hint::spin_loop();
        } else {
            wait_for_gpu_event_since(irq_seq, core::time::Duration::from_millis(2));
        }
    }
    log_ccb_timeout(tag, target, roff);
    roff
}

fn wait_ccb_space_unlocked(
    ctl_gpu_vaddr: usize,
    write_offset: u32,
    min_free: u32,
    timeout_ms: u64,
) {
    let start = aster_time::read_monotonic_time();
    let deadline = start + core::time::Duration::from_millis(timeout_ms);
    loop {
        let irq_seq = irq_count();
        let mut ctl = [0u8; 8];
        if with_runtime(|rt| rt.read_fw_bytes(ctl_gpu_vaddr, &mut ctl)).is_err() {
            return;
        }
        let roff = u32::from_le_bytes(ctl[4..8].try_into().unwrap());
        let used = write_offset.wrapping_sub(roff) & CLIENT_CCB_WRAP_MASK;
        let free = (CLIENT_CCB_SIZE as u32).saturating_sub(used);
        if free >= min_free {
            return;
        }
        if aster_time::read_monotonic_time() >= deadline {
            return;
        }
        wait_for_gpu_event_since(irq_seq, core::time::Duration::from_millis(2));
    }
}

fn drain_pending_ccbs_except(skip_a: Option<usize>, skip_b: Option<usize>) {
    let to_drain: Vec<(usize, u32)> = {
        let mut pending = PENDING_CCBS.lock();
        if pending.is_empty() {
            return;
        }
        let mut drained = Vec::new();
        let mut keep = Vec::new();
        for &(ctl, target) in pending.iter() {
            if Some(ctl) == skip_a || Some(ctl) == skip_b {
                keep.push((ctl, target));
            } else {
                drained.push((ctl, target));
            }
        }
        *pending = keep;
        drained
    };
    for (ctl, target) in to_drain {
        let _ = wait_ccb_target_unlocked("DRAIN", ctl, target, 250);
    }
}

/// Drains all in-flight asynchronous PowerVR GPU Client CCBs outside the
/// global firmware runtime lock. Called before DC8000 scans out a GPU-rendered
/// buffer, before cross-process DMA-BUF CPU sync, or before tearing down
/// GPU contexts.
pub(super) fn drain_all_pending_ccbs() {
    drain_pending_ccbs_except(None, None);
}

use super::powervr_probe::{
    dma::FwObject,
    mmu::GpuMmu4,
    power::{PowerVrRuntime, get_tq_shaders, irq_count, wait_for_gpu_event_since, with_runtime},
};
use crate::{
    context::current_userspace,
    events::IoEvents,
    fs::{
        file::{
            AccessMode, FileCommon, FileLike, Mappable, MappableObject, MappedObject, SeekFrom,
            StatusFlags,
            file_table::{FdFlags, FileTableInsert},
        },
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    util::ioctl::RawIoctl,
    vm::vmar::{FileMmapRequest, MapHandle},
};

const PVRSRV_MEMALLOCFLAG_CPU_CACHE_MODE_MASK: u64 = 7 << 11;
const PVRSRV_MEMALLOCFLAG_CPU_CACHED: u64 = 7 << 11;
const DMA_BUF_IOCTL_SYNC: u32 = 0x4008_6200;

pub(super) const DRM_IOCTL_PVR_SRVKM_CMD: u32 = 0xc020_6440;
pub(super) const DRM_IOCTL_PVR_SYNC_RENAME_CMD: u32 = 0x4020_6441;
pub(super) const DRM_IOCTL_PVR_SYNC_FORCE_SW_ONLY_CMD: u32 = 0x0000_6442;
pub(super) const DRM_IOCTL_PVR_SRVKM_INIT: u32 = 0x4004_6445;

/// Real hardware BVNC read from EIC7700X (`30.3.408.101`).
const POWERVR_BVNC: u64 = 0x001e_0003_0198_0065;

// Bridge group IDs
pub(super) const BRIDGE_SRVCORE: u32 = 1;
pub(super) const BRIDGE_SRVCORE_EVENT_WAIT: u32 = 5;
pub(super) const BRIDGE_SRVCORE_EVENT_WAIT_TIMEOUT: u32 = 13;
const BRIDGE_SYNC: u32 = 2;
const BRIDGE_MM: u32 = 6;
const BRIDGE_DMABUF: u32 = 11;
const BRIDGE_CACHE: u32 = 13;
const BRIDGE_MMEXTMEM: u32 = 22;
const BRIDGE_RGXCMP: u32 = 129;
const BRIDGE_RGXTA3D: u32 = 130;
const BRIDGE_RGXTQ2: u32 = 137;

// Volcanic FWIF DM enums
const RGXFWIF_DM_TDM: u32 = 1;
const RGXFWIF_DM_GEOM: u32 = 2;
const RGXFWIF_DM_3D: u32 = 3;
const RGXFWIF_DM_CDM: u32 = 4;

// Volcanic FWIF Client CCB command types
const RGXFWIF_CCB_CMD_TYPE_GEOM: u32 = 0x2abc_80c9;
const RGXFWIF_CCB_CMD_TYPE_3D: u32 = 0x2abc_80cb;
const RGXFWIF_CCB_CMD_TYPE_3D_PR: u32 = 0x2abc_80cc;
const RGXFWIF_CCB_CMD_TYPE_CDM: u32 = 0x2abc_80cd;
const RGXFWIF_CCB_CMD_TYPE_TQ_TDM: u32 = 0x2abc_80ce;
const RGXFWIF_CCB_CMD_TYPE_FENCE: u32 = 0x2abc_00d4;
const RGXFWIF_CCB_CMD_TYPE_UPDATE: u32 = 0x2abc_00d5;
const RGXFWIF_CCB_CMD_TYPE_FENCE_PR: u32 = 0x2abc_00d7;
const RGXFWIF_CCB_CMD_TYPE_PADDING: u32 = 0x2abc_00dd;

// Volcanic FWIF Kernel CCB command types
const RGXFWIF_KCCB_CMD_KICK: u32 = 0x2abc_0065;
const RGXFWIF_KCCB_CMD_CLEANUP: u32 = 0x2abc_0069;
const RGXFWIF_KCCB_CMD_COMBINED_TA_3D_KICK: u32 = 0x2abc_0071;

const RGXFWIF_CLEANUP_FWCOMMONCONTEXT: u32 = 0;
const RGXFWIF_CLEANUP_HWRTDATA: u32 = 1;
const RGXFWIF_CLEANUP_FREELIST: u32 = 2;

const CLIENT_CCB_SIZE: usize = 64 * 1024;
const CLIENT_CCB_WRAP_MASK: u32 = (CLIENT_CCB_SIZE - 1) as u32;

const PVRSRV_OK: u32 = 0;
const PVRSRV_ERROR_INVALID_PARAMS: u32 = 2;
const PVRSRV_ERROR_OUT_OF_MEMORY: u32 = 1;
const PVRSRV_ERROR_NOT_SUPPORTED: u32 = 5;
const PVRSRV_ERROR_HANDLE_NOT_FOUND: u32 = 41;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DrmPvrSrvkmCmd {
    pub(super) bridge_id: u32,
    pub(super) bridge_func_id: u32,
    pub(super) in_data_ptr: u64,
    pub(super) out_data_ptr: u64,
    pub(super) in_data_size: u32,
    pub(super) out_data_size: u32,
}

struct HeapDef {
    name: &'static str,
    base: u64,
    length: u64,
    reserved: u64,
    log2_page_size: u32,
}

const VOLCANIC_HEAPS: [HeapDef; 14] = [
    HeapDef {
        name: "General SVM",
        base: 0x0000_0000_8000,
        length: 0x007f_ffff_8000,
        reserved: 0,
        log2_page_size: 12,
    },
    HeapDef {
        name: "General",
        base: 0x0080_0000_0000,
        length: 0x0020_0000_0000,
        reserved: 0x10000,
        log2_page_size: 12,
    },
    HeapDef {
        name: "General NON-4K",
        base: 0x00b8_0000_0000,
        length: 0x0008_0000_0000,
        reserved: 0,
        log2_page_size: 14,
    },
    HeapDef {
        name: "PDS Code and Data",
        base: 0x00da_0000_0000,
        length: 0x0001_0000_0000,
        reserved: 0x10000,
        log2_page_size: 12,
    },
    HeapDef {
        name: "USC Code",
        base: 0x00e0_0000_0000,
        length: 0x0000_fe00_0000,
        reserved: 0x210000,
        log2_page_size: 12,
    },
    HeapDef {
        name: "Vulkan Capture Replay",
        base: 0x00e9_0000_0000,
        length: 0x0000_4000_0000,
        reserved: 0,
        log2_page_size: 12,
    },
    HeapDef {
        name: "Component Control",
        base: 0x00eb_0000_0000,
        length: 0x0001_0000_0000,
        reserved: 0,
        log2_page_size: 12,
    },
    HeapDef {
        name: "FBCDC",
        base: 0x00ec_0000_0000,
        length: 0x0000_0020_0000,
        reserved: 0,
        log2_page_size: 12,
    },
    HeapDef {
        name: "Large FBCDC",
        base: 0x00ec_4000_0000,
        length: 0x0000_0020_0000,
        reserved: 0,
        log2_page_size: 12,
    },
    HeapDef {
        name: "PDS Indirect State",
        base: 0x00ed_0000_0000,
        length: 0x0000_0100_0000,
        reserved: 0,
        log2_page_size: 12,
    },
    HeapDef {
        name: "Compute Mission RMW",
        base: 0x00ee_0000_0000,
        length: 0x0000_4000_0000,
        reserved: 0,
        log2_page_size: 12,
    },
    HeapDef {
        name: "Compute Safety RMW",
        base: 0x00ef_0000_0000,
        length: 0x0000_4000_0000,
        reserved: 0,
        log2_page_size: 12,
    },
    HeapDef {
        name: "Texture State",
        base: 0x00f0_0000_0000,
        length: 0x0001_0000_0000,
        reserved: 0,
        log2_page_size: 12,
    },
    HeapDef {
        name: "Visibility Test",
        base: 0x00f2_0000_0000,
        length: 0x0000_0020_0000,
        reserved: 0,
        log2_page_size: 12,
    },
];

/// Minimum PMR size (`4 KiB`) eligible for EIC7700 hardware uncached DRAM
/// alias mapping (`0xc0_0000_0000`). Mapping all non-CPU_CACHED GPU buffers
/// (including SyncPrim blocks and 4-8 KiB TDM/PDS/USC command rings) via the
/// hardware uncached alias guarantees zero CPU L3 `FLUSH64` writeback
/// clobbering of concurrent GPU writes.
const UNCACHED_ALIAS_MIN_BYTES: usize = PAGE_SIZE;

pub(super) struct PvrPmr {
    pub(super) size: usize,
    pub(super) frames: Vec<UFrame>,
    pub(super) paddrs: Vec<usize>,
    pub(super) flags: u64,
    pub(super) allow_uncached_alias: bool,
    pub(super) cpu_mapped: AtomicBool,
    pub(super) cpu_mapped_uncached_alias: AtomicBool,
}

impl fmt::Debug for PvrPmr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PvrPmr")
            .field("size", &self.size)
            .field("flags", &self.flags)
            .field(
                "uncached_alias",
                &self.cpu_mapped_uncached_alias.load(Ordering::Relaxed),
            )
            .finish()
    }
}

/// Calls `f(run_start_page_idx, run_start_paddr, run_end_paddr)` for each
/// maximally contiguous physical address run in `paddrs`.
fn for_each_contiguous_run(paddrs: &[usize], mut f: impl FnMut(usize, usize, usize)) {
    let mut i = 0;
    while i < paddrs.len() {
        let run_start_idx = i;
        let run_start = paddrs[i];
        let mut run_end = run_start + PAGE_SIZE;
        i += 1;
        while i < paddrs.len() && paddrs[i] == run_end {
            run_end += PAGE_SIZE;
            i += 1;
        }
        f(run_start_idx, run_start, run_end);
    }
}

impl PvrPmr {
    fn alloc(size: usize, flags: u64) -> Result<Arc<Self>> {
        Self::alloc_with_alias(size, flags, false)
    }

    fn alloc_with_alias(size: usize, flags: u64, allow_uncached_alias: bool) -> Result<Arc<Self>> {
        let num_pages = size.max(PAGE_SIZE).div_ceil(PAGE_SIZE);
        let mut frames = Vec::with_capacity(num_pages);
        let mut paddrs = Vec::with_capacity(num_pages);
        let mut remaining = num_pages;
        // Allocate in contiguous power-of-2 segments first (up to 2 MiB) so
        // both L3 cache cleans and EIC7700 uncached alias mappings coalesce
        // into a small number of contiguous physical runs.
        const CHUNK_SIZES: [usize; 4] = [512, 64, 16, 1];
        while remaining > 0 {
            let mut allocated = false;
            for &chunk in &CHUNK_SIZES {
                if remaining < chunk {
                    continue;
                }
                if chunk == 1 {
                    let frame = FrameAllocOptions::new()
                        .zeroed(true)
                        .alloc_frame()
                        .map_err(|_| Error::new(Errno::ENOMEM))?;
                    paddrs.push(frame.paddr());
                    frames.push(frame.into());
                    remaining -= 1;
                    allocated = true;
                    break;
                }
                if let Ok(seg) = FrameAllocOptions::new().zeroed(true).alloc_segment(chunk) {
                    for frame in seg {
                        paddrs.push(frame.paddr());
                        frames.push(frame.into());
                    }
                    remaining -= chunk;
                    allocated = true;
                    break;
                }
            }
            if !allocated {
                return Err(Error::new(Errno::ENOMEM));
            }
        }
        let pmr = Arc::new(Self {
            size: num_pages * PAGE_SIZE,
            frames,
            paddrs,
            flags,
            allow_uncached_alias,
            cpu_mapped: AtomicBool::new(false),
            cpu_mapped_uncached_alias: AtomicBool::new(false),
        });
        // Clean/invalidate the CPU-zeroed pages once so dirty zero cachelines
        // never evict over later non-coherent GPU writes.
        pmr.flush_cache();
        Ok(pmr)
    }

    pub(super) fn mark_cpu_mapped(&self) {
        self.cpu_mapped.store(true, Ordering::Relaxed);
    }

    pub(super) fn is_mapped_uncached_alias(&self) -> bool {
        self.cpu_mapped_uncached_alias.load(Ordering::Relaxed)
    }

    fn is_cpu_cached(&self) -> bool {
        (self.flags & PVRSRV_MEMALLOCFLAG_CPU_CACHE_MODE_MASK) == PVRSRV_MEMALLOCFLAG_CPU_CACHED
    }

    /// Maps this PMR into a userspace VMA starting at `start_page`.
    ///
    /// Non-cached GPU buffer PMRs (VBOs, textures, shaders, command buffers)
    /// are mapped through the EIC7700 hardware non-cacheable DRAM alias when
    /// available so CPU writes hit DRAM directly and subsequent GPU kicks
    /// require zero L3 `FLUSH64` sweeps. Control/sync/info PMRs keep
    /// `allow_uncached_alias = false` so RISC-V `lr/sc` and `amo*` atomics
    /// always succeed.
    pub(super) fn map_into_userspace(&self, start_page: usize, handle: &mut MapHandle) {
        self.mark_cpu_mapped();
        let slice_paddrs = self.paddrs.get(start_page..).unwrap_or(&[]);
        if !self.is_cpu_cached()
            && self.allow_uncached_alias
            && self.size >= UNCACHED_ALIAS_MIN_BYTES
            && !slice_paddrs.is_empty()
        {
            let mut alias_runs = Vec::new();
            let mut all_ok = true;
            for_each_contiguous_run(slice_paddrs, |rel_page, run_start, run_end| {
                if !all_ok {
                    return;
                }
                match ostd::mm::dma::map_eic7700_uncached_dram_alias(run_start..run_end) {
                    Ok(Some(io_mem)) => alias_runs.push((rel_page * PAGE_SIZE, io_mem)),
                    _ => all_ok = false,
                }
            });
            if all_ok && !alias_runs.is_empty() {
                for (offset_bytes, io_mem) in alias_runs {
                    handle.map_iomem(offset_bytes, io_mem);
                }
                self.cpu_mapped_uncached_alias
                    .store(true, Ordering::Relaxed);
                return;
            }
        }

        for (i, frame) in self.frames.iter().skip(start_page).enumerate() {
            handle.map_frame(i * PAGE_SIZE, frame.clone());
        }
    }

    fn flush_if_uncached_cpu_mapped(&self) {
        if self.cpu_mapped.load(Ordering::Relaxed)
            && !self.is_cpu_cached()
            && !self.cpu_mapped_uncached_alias.load(Ordering::Relaxed)
        {
            self.flush_cache();
        }
    }

    fn flush_if_cpu_mapped(&self) {
        if self.cpu_mapped.load(Ordering::Relaxed)
            && !self.cpu_mapped_uncached_alias.load(Ordering::Relaxed)
        {
            self.flush_cache();
        }
    }

    fn flush_range(&self, offset: usize, size: usize) {
        if size == 0 || self.paddrs.is_empty() {
            return;
        }
        let start_page = (offset / PAGE_SIZE).min(self.paddrs.len());
        let end_page = offset
            .saturating_add(size)
            .div_ceil(PAGE_SIZE)
            .min(self.paddrs.len());
        for_each_contiguous_run(&self.paddrs[start_page..end_page], |_, start, end| {
            let _ = ostd::mm::dma::sync_eic7700_dram_to_device(start..end);
        });
    }

    fn write_bytes_at(&self, mut offset: usize, data: &[u8]) {
        let mut src_off = 0usize;
        while src_off < data.len() {
            let page_idx = offset / PAGE_SIZE;
            let page_off = offset % PAGE_SIZE;
            let Some(frame) = self.frames.get(page_idx) else {
                break;
            };
            let step = (data.len() - src_off).min(PAGE_SIZE - page_off);
            let _ = frame.write_bytes(page_off, &data[src_off..src_off + step]);
            offset += step;
            src_off += step;
        }
    }

    fn write_all_bytes(&self, data: &[u8]) {
        self.write_bytes_at(0, data);
        self.flush_cache();
    }

    pub(super) fn flush_cache(&self) {
        for_each_contiguous_run(&self.paddrs, |_, start, end| {
            let _ = ostd::mm::dma::sync_eic7700_dram_to_device(start..end);
        });
    }
}

struct SyncBlock {
    pmr_handle: u64,
    fw_obj: FwObject,
    uncached_io: Option<IoMem>,
}

struct DevMemCtx {
    mmu: GpuMmu4,
    fw_mem_ctx: FwObject,
    mapped_pmrs: Vec<u64>,
}

struct DevMemHeap {
    ctx_handle: u64,
    log2_page_size: u32,
}

struct Reservation {
    ctx_handle: u64,
    dev_vaddr: u64,
    size: u64,
    pmr_handle: u64,
    log2_page_size: u32,
}

struct ClientCcb {
    ctl: FwObject,
    buf: FwObject,
    write_offset: u32,
}

impl ClientCcb {
    fn alloc(rt: &mut PowerVrRuntime) -> core::result::Result<Self, &'static str> {
        // Volcanic RGXFWIF_CCCB_CTL is 32 bytes:
        // +0 ui32WriteOffset, +4 ui32ReadOffset, +8 ui32DepOffset, +12 ui32WrapMask,
        // +16 ui32ReadOffset2, +20 ui32ReadOffset3, +24 ui32ReadOffset4.
        let ctl = rt.alloc_fw_object(32, false, false, false)?;
        let buf = rt.alloc_fw_object(CLIENT_CCB_SIZE, false, false, false)?;
        let mut ctl_bytes = [0u8; 32];
        ctl_bytes[12..16].copy_from_slice(&CLIENT_CCB_WRAP_MASK.to_le_bytes());
        rt.write_fw_bytes(ctl.gpu_vaddr, &ctl_bytes)?;
        Ok(Self {
            ctl,
            buf,
            write_offset: 0,
        })
    }

    fn append_cmd(
        &mut self,
        rt: &mut PowerVrRuntime,
        cmd_type: u32,
        payload: &[u8],
        ext_job_ref: u32,
        int_job_ref: u32,
    ) -> core::result::Result<(), &'static str> {
        // Volcanic RGXFWIF_FWALLOC_ALIGN == sizeof(IMG_UINT64) == 8 bytes.
        let aligned_payload = payload.len().next_multiple_of(8);
        let total = 16 + aligned_payload;
        let cur = self.write_offset as usize;
        // Never leave fewer than 16 bytes at the tail of the CCB ring, because
        // a PADDING wrap header itself requires 16 bytes. If this command would
        // overflow the ring or leave an unusable 8-byte tail, wrap now while
        // `CLIENT_CCB_SIZE - cur >= 16` is guaranteed by induction.
        if cur + total > CLIENT_CCB_SIZE
            || (cur + total < CLIENT_CCB_SIZE && CLIENT_CCB_SIZE - (cur + total) < 16)
        {
            // Emit PADDING command to wrap cleanly to offset 0.
            let pad_payload = CLIENT_CCB_SIZE - cur - 16;
            let mut pad_hdr = [0u8; 16];
            pad_hdr[0..4].copy_from_slice(&RGXFWIF_CCB_CMD_TYPE_PADDING.to_le_bytes());
            pad_hdr[4..8].copy_from_slice(&(pad_payload as u32).to_le_bytes());
            rt.write_fw_bytes(self.buf.gpu_vaddr + cur, &pad_hdr)?;
            self.write_offset = 0;
        }
        let off = self.write_offset as usize;
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&cmd_type.to_le_bytes());
        hdr[4..8].copy_from_slice(&(aligned_payload as u32).to_le_bytes());
        hdr[8..12].copy_from_slice(&ext_job_ref.to_le_bytes());
        hdr[12..16].copy_from_slice(&int_job_ref.to_le_bytes());
        rt.write_fw_bytes(self.buf.gpu_vaddr + off, &hdr)?;
        if !payload.is_empty() {
            rt.write_fw_bytes(self.buf.gpu_vaddr + off + 16, payload)?;
        }
        if aligned_payload > payload.len() {
            let zeros = [0u8; 8];
            rt.write_fw_bytes(
                self.buf.gpu_vaddr + off + 16 + payload.len(),
                &zeros[..aligned_payload - payload.len()],
            )?;
        }
        self.write_offset = ((off + total) & (CLIENT_CCB_SIZE - 1)) as u32;
        Ok(())
    }

    fn commit_woff(&self, rt: &mut PowerVrRuntime) -> core::result::Result<u32, &'static str> {
        core::sync::atomic::fence(Ordering::SeqCst);
        rt.write_fw_bytes(self.ctl.gpu_vaddr, &self.write_offset.to_le_bytes())?;
        core::sync::atomic::fence(Ordering::SeqCst);
        Ok(self.write_offset)
    }

    fn wait_drained(&self, rt: &PowerVrRuntime, target: u32, timeout_ms: u64) -> u32 {
        let start = aster_time::read_monotonic_time();
        let deadline = start + core::time::Duration::from_millis(timeout_ms);
        let spin_until = start + core::time::Duration::from_micros(150);
        let mut roff = 0u32;
        loop {
            let irq_seq = irq_count();
            let mut ctl = [0u8; 8];
            if rt.read_fw_bytes(self.ctl.gpu_vaddr, &mut ctl).is_ok() {
                roff = u32::from_le_bytes(ctl[4..8].try_into().unwrap());
                if roff == target {
                    return roff;
                }
            }
            let now = aster_time::read_monotonic_time();
            if now >= deadline {
                break;
            }
            if now < spin_until {
                core::hint::spin_loop();
            } else {
                wait_for_gpu_event_since(irq_seq, core::time::Duration::from_millis(2));
            }
        }
        roff
    }
}

struct RenderContext {
    ctx_handle: u64,
    fw_render_ctx: FwObject,
    ta_ccb: ClientCcb,
    r3d_ccb: ClientCcb,
    _ta_state: FwObject,
    _r3d_state: FwObject,
    _rf_cmd: Option<FwObject>,
    int_job_ref: u32,
}

struct TransferContext {
    ctx_handle: u64,
    fw_tdm_ctx: FwObject,
    tdm_ccb: ClientCcb,
    _tdm_state: FwObject,
    _rf_cmd: Option<FwObject>,
    int_job_ref: u32,
}

struct ComputeContext {
    ctx_handle: u64,
    fw_cdm_ctx: FwObject,
    cdm_ccb: ClientCcb,
    _cdm_state: FwObject,
    _rf_cmd: Option<FwObject>,
    int_job_ref: u32,
}

struct FreeListObj {
    fw_obj: FwObject,
    _pb_pmr: Arc<PvrPmr>,
}

struct HwRtDataObj {
    fw_obj: FwObject,
}

pub(super) struct PvrBridgeState {
    next_handle: u64,
    next_gem_handle: u32,
    info_page_pmr: Option<u64>,
    tdm_shared_pmr: Option<u64>,
    pmrs: BTreeMap<u64, Arc<PvrPmr>>,
    pmr_refs: BTreeMap<u64, u32>,
    gem_pmrs: BTreeMap<u32, Arc<PvrPmr>>,
    sync_blocks: BTreeMap<u64, SyncBlock>,
    mem_ctxs: BTreeMap<u64, DevMemCtx>,
    heaps: BTreeMap<u64, DevMemHeap>,
    reservations: BTreeMap<u64, Reservation>,
    freelists: BTreeMap<u64, FreeListObj>,
    hw_rt_datas: BTreeMap<u64, HwRtDataObj>,
    render_ctxs: BTreeMap<u64, RenderContext>,
    transfer_ctxs: BTreeMap<u64, TransferContext>,
    compute_ctxs: BTreeMap<u64, ComputeContext>,
}

impl Drop for PvrBridgeState {
    fn drop(&mut self) {
        if !self.render_ctxs.is_empty()
            || !self.transfer_ctxs.is_empty()
            || !self.compute_ctxs.is_empty()
        {
            drain_all_pending_ccbs();
        }
        // Tell META firmware to detach all contexts/RTs/freelists and
        // invalidate the GPU MMU TLB before freeing page tables & PMRs.
        let _ = with_runtime(|rt| {
            let mut send_cleanup = |kind: u32, fw_addr: u32| {
                let mut payload = [0u8; 8];
                payload[0..4].copy_from_slice(&kind.to_le_bytes());
                payload[4..8].copy_from_slice(&fw_addr.to_le_bytes());
                let _ = rt.submit_kccb_and_wait(RGXFWIF_KCCB_CMD_CLEANUP, 0, &payload, 50);
            };
            for rc in self.render_ctxs.values() {
                send_cleanup(RGXFWIF_CLEANUP_FWCOMMONCONTEXT, rc.fw_render_ctx.fw_addr);
                send_cleanup(
                    RGXFWIF_CLEANUP_FWCOMMONCONTEXT,
                    rc.fw_render_ctx.fw_addr + 232,
                );
            }
            for tc in self.transfer_ctxs.values() {
                send_cleanup(RGXFWIF_CLEANUP_FWCOMMONCONTEXT, tc.fw_tdm_ctx.fw_addr);
            }
            for cc in self.compute_ctxs.values() {
                send_cleanup(RGXFWIF_CLEANUP_FWCOMMONCONTEXT, cc.fw_cdm_ctx.fw_addr);
            }
            for hw_rt in self.hw_rt_datas.values() {
                send_cleanup(RGXFWIF_CLEANUP_HWRTDATA, hw_rt.fw_obj.fw_addr);
            }
            for fl in self.freelists.values() {
                send_cleanup(RGXFWIF_CLEANUP_FREELIST, fl.fw_obj.fw_addr);
            }
            if !self.mem_ctxs.is_empty() {
                let _ = rt.invalidate_mmu_cache(0);
            }
            Ok(())
        });
    }
}

impl PvrBridgeState {
    pub(super) fn new() -> Self {
        Self {
            next_handle: 1,
            next_gem_handle: 0x1000,
            info_page_pmr: None,
            tdm_shared_pmr: None,
            pmrs: BTreeMap::new(),
            pmr_refs: BTreeMap::new(),
            gem_pmrs: BTreeMap::new(),
            sync_blocks: BTreeMap::new(),
            mem_ctxs: BTreeMap::new(),
            heaps: BTreeMap::new(),
            reservations: BTreeMap::new(),
            freelists: BTreeMap::new(),
            hw_rt_datas: BTreeMap::new(),
            render_ctxs: BTreeMap::new(),
            transfer_ctxs: BTreeMap::new(),
            compute_ctxs: BTreeMap::new(),
        }
    }

    fn alloc_handle(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        h
    }

    pub(super) fn lookup_pmr(&self, handle: u64) -> Option<Arc<PvrPmr>> {
        self.pmrs.get(&handle).cloned()
    }

    pub(super) fn lookup_gem_pmr(&self, gem_handle: u32) -> Option<Arc<PvrPmr>> {
        self.gem_pmrs.get(&gem_handle).cloned()
    }

    pub(super) fn insert_gem_pmr(&mut self, pmr: Arc<PvrPmr>) -> u32 {
        let h = self.next_gem_handle;
        self.next_gem_handle = self.next_gem_handle.wrapping_add(1).max(0x1000);
        self.gem_pmrs.insert(h, pmr);
        h
    }

    pub(super) fn remove_gem_pmr(&mut self, gem_handle: u32) {
        self.gem_pmrs.remove(&gem_handle);
    }

    pub(super) fn flush_sync_blocks(&self) {
        for sb in self.sync_blocks.values() {
            if let Some(pmr) = self.pmrs.get(&sb.pmr_handle)
                && !(sb.uncached_io.is_some() && pmr.is_mapped_uncached_alias())
            {
                pmr.flush_cache();
            }
        }
    }

    pub(super) fn dispatch(&mut self, pkg: &DrmPvrSrvkmCmd) -> Result<()> {
        let in_len = pkg.in_data_size as usize;
        let out_len = pkg.out_data_size as usize;
        if in_len > 65536 || out_len > 65536 {
            return Err(Error::new(Errno::EINVAL));
        }

        let mut in_buf = vec![0u8; in_len];
        if in_len > 0 && pkg.in_data_ptr != 0 {
            current_userspace!().read_bytes(pkg.in_data_ptr as usize, &mut in_buf)?;
        }

        let mut out_buf = vec![0u8; out_len];
        match (pkg.bridge_id, pkg.bridge_func_id) {
            // ===== Bridge 1: srvcore =====
            (BRIDGE_SRVCORE, 0) => self.srvcore_connect(&in_buf, &mut out_buf),
            (BRIDGE_SRVCORE, 1) => write_u32(&mut out_buf, 0, PVRSRV_OK), // DISCONNECT
            (BRIDGE_SRVCORE, 2) => {
                // ACQUIREGLOBALEVENTOBJECT: out { hGlobalEventObject: u64, eError: u32 }
                write_u64(&mut out_buf, 0, 1);
                write_u32(&mut out_buf, 8, PVRSRV_OK);
            }
            (BRIDGE_SRVCORE, 3) => write_u32(&mut out_buf, 0, PVRSRV_OK), // RELEASEGLOBALEVENTOBJECT
            (BRIDGE_SRVCORE, 4) => {
                // EVENTOBJECTOPEN: out { hOSEvent: u64, eError: u32 }
                let h = self.alloc_handle();
                write_u64(&mut out_buf, 0, h);
                write_u32(&mut out_buf, 8, PVRSRV_OK);
            }
            (BRIDGE_SRVCORE, 5) | (BRIDGE_SRVCORE, 13) => {
                // EVENTOBJECTWAIT / EVENTOBJECTWAITTIMEOUT
                // SyncPrim flushing is handled conditionally in `PvrRenderFile`
                // only when a GPU IRQ has occurred since the last flush.
                write_u32(&mut out_buf, 0, PVRSRV_OK);
            }
            (BRIDGE_SRVCORE, 6) => write_u32(&mut out_buf, 0, PVRSRV_OK), // EVENTOBJECTCLOSE
            (BRIDGE_SRVCORE, 10) => write_u32(&mut out_buf, 0, PVRSRV_OK), // ALIGNMENTCHECK
            (BRIDGE_SRVCORE, 15) => self.srvcore_acquire_info_page(&mut out_buf)?,
            (BRIDGE_SRVCORE, 16) => write_u32(&mut out_buf, 0, PVRSRV_OK), // RELEASEINFOPAGE

            // ===== Bridge 2: sync =====
            (BRIDGE_SYNC, 0) => self.sync_alloc_primitive_block(&mut out_buf)?,
            (BRIDGE_SYNC, 1) => write_u32(&mut out_buf, 0, PVRSRV_OK), // FREESYNCPRIMITIVEBLOCK
            (BRIDGE_SYNC, 2) => self.sync_prim_set(&in_buf, &mut out_buf),
            (BRIDGE_SYNC, 7) | (BRIDGE_SYNC, 8) => write_u32(&mut out_buf, 0, PVRSRV_OK), // SYNCALLOCEVENT / SYNCFREEEVENT

            // ===== Bridge 6: mm =====
            (BRIDGE_MM, 1) | (BRIDGE_MM, 20) => {
                write_u32(&mut out_buf, 0, PVRSRV_OK);
            } // PMRUNEXPORTPMR / DEVMEMINVALIDATEFBSCTABLE
            (BRIDGE_MM, 7) => self.mm_unref_pmr(&in_buf, &mut out_buf),
            (BRIDGE_MM, 3) => {
                // PMRMAKELOCALIMPORTHANDLE: in { hBuffer: u64 }, out { hExtMem: u64, eError: u32 }
                let h_buf = read_u64(&in_buf, 0);
                write_u64(&mut out_buf, 0, h_buf);
                write_u32(&mut out_buf, 8, PVRSRV_OK);
            }
            (BRIDGE_MM, 4) => write_u32(&mut out_buf, 0, PVRSRV_OK), // PMRUNMAKELOCALIMPORTHANDLE
            (BRIDGE_MM, 6) => self.mm_local_import_pmr(&in_buf, &mut out_buf),
            (BRIDGE_MM, 8) => self.mm_new_ram_backed_pmr(&in_buf, &mut out_buf)?,
            (BRIDGE_MM, 9) => self.mm_devmem_ctx_create(&mut out_buf),
            (BRIDGE_MM, 10) => write_u32(&mut out_buf, 0, PVRSRV_OK), // DEVMEMINTCTXDESTROY
            (BRIDGE_MM, 11) => self.mm_devmem_heap_create(&in_buf, &mut out_buf),
            (BRIDGE_MM, 12) => write_u32(&mut out_buf, 0, PVRSRV_OK), // DEVMEMINTHEAPDESTROY
            (BRIDGE_MM, 13) => self.mm_devmem_map_pmr(&in_buf, &mut out_buf),
            (BRIDGE_MM, 14) | (BRIDGE_MM, 17) | (BRIDGE_MM, 25) => {
                write_u32(&mut out_buf, 0, PVRSRV_OK)
            }
            (BRIDGE_MM, 15) => self.mm_devmem_reserve_range(&in_buf, &mut out_buf),
            (BRIDGE_MM, 16) => self.mm_reserve_and_map_pmr(&in_buf, &mut out_buf),
            (BRIDGE_MM, 18) => write_u32(&mut out_buf, 0, PVRSRV_OK), // CHANGESPARSEMEM
            (BRIDGE_MM, 22) => {
                // HEAPCFGHEAPCOUNT: out { eError: u32, ui32NumHeaps: u32 }
                write_u32(&mut out_buf, 0, PVRSRV_OK);
                write_u32(&mut out_buf, 4, VOLCANIC_HEAPS.len() as u32);
            }
            (BRIDGE_MM, 24) => self.mm_heap_cfg_details(&in_buf, &mut out_buf)?,
            (BRIDGE_MM, 27) => {
                // GETDEFAULTPHYSICALHEAP: out { eError: u32, ui32Heap: u32 }
                write_u32(&mut out_buf, 0, PVRSRV_OK);
                write_u32(&mut out_buf, 4, 0);
            }
            (BRIDGE_MM, 30) => self.mm_devmemx_reserve_range(&in_buf, &mut out_buf),
            (BRIDGE_MM, 31) | (BRIDGE_MM, 33) => write_u32(&mut out_buf, 0, PVRSRV_OK), // DEVMEMXINTUNRESERVERANGE / UNMAPPAGES
            (BRIDGE_MM, 32) => self.mm_devmemx_map_pages(&in_buf, &mut out_buf),
            (BRIDGE_MM, 35) => self.mm_phys_heap_get_mem_info2(&in_buf, &mut out_buf)?,

            // ===== Bridge 11: dmabuf =====
            (BRIDGE_DMABUF, 0) => self.dmabuf_import(&in_buf, &mut out_buf)?,
            (BRIDGE_DMABUF, 1) => self.dmabuf_export(&in_buf, &mut out_buf)?,
            (BRIDGE_DMABUF, 2) => self.dmabuf_export_gem_handle(&in_buf, &mut out_buf),

            // ===== Bridge 13: cache =====
            (BRIDGE_CACHE, 0) => self.cache_op_queue(&in_buf, &mut out_buf)?,
            (BRIDGE_CACHE, 1) => self.cache_op_exec(&in_buf, &mut out_buf),

            // ===== Bridge 22: mmextmem =====
            (BRIDGE_MMEXTMEM, 0) => {
                // PHYSMEMWRAPEXTMEM: out { hPMRPtr: u64 (0), eError: u32 (8) }
                // Cleanly report NOT_SUPPORTED at offset 8 (leaving hPMRPtr = 0)
                // so libGLESv2_PVR_MESA uses its fast internal staging-buffer
                // upload path instead of receiving a corrupted handle + OK!
                write_u64(&mut out_buf, 0, 0);
                write_u32(&mut out_buf, 8, PVRSRV_ERROR_NOT_SUPPORTED);
            }

            // ===== Bridge 129: rgxcmp (Compute DM / Vulkan) =====
            (BRIDGE_RGXCMP, 0) => self.rgx_create_compute_context(&in_buf, &mut out_buf)?,
            (BRIDGE_RGXCMP, 1)
            | (BRIDGE_RGXCMP, 2)
            | (BRIDGE_RGXCMP, 4)
            | (BRIDGE_RGXCMP, 5)
            | (BRIDGE_RGXCMP, 6)
            | (BRIDGE_RGXCMP, 11) => write_u32(&mut out_buf, 0, PVRSRV_OK),
            (BRIDGE_RGXCMP, 9) => self.rgx_kick_cdm(&in_buf, &mut out_buf)?,

            // ===== Bridge 130: rgxta3d =====
            (BRIDGE_RGXTA3D, 0)
            | (BRIDGE_RGXTA3D, 2)
            | (BRIDGE_RGXTA3D, 4)
            | (BRIDGE_RGXTA3D, 5)
            | (BRIDGE_RGXTA3D, 6)
            | (BRIDGE_RGXTA3D, 7) // RGXSendZSStoreDisable
            | (BRIDGE_RGXTA3D, 8) // RGXSetRenderContextPriority
            | (BRIDGE_RGXTA3D, 9) // RGXRenderContextStalled
            | (BRIDGE_RGXTA3D, 11) => {
                write_u32(&mut out_buf, 0, PVRSRV_OK);
            }
            (BRIDGE_RGXTA3D, 1) | (BRIDGE_RGXTA3D, 3) => {
                // RGXCreateZSBuffer / RGXPopulateZSBuffer: out { handle: u64 (0), eError: u32 (8) }
                let h = self.alloc_handle();
                write_u64(&mut out_buf, 0, h);
                write_u32(&mut out_buf, 8, PVRSRV_OK);
            }
            (BRIDGE_RGXTA3D, 10) => self.rgx_kick_ta3d2(&in_buf, &mut out_buf)?,
            (BRIDGE_RGXTA3D, 13) => self.rgx_create_freelist(&in_buf, &mut out_buf),
            (BRIDGE_RGXTA3D, 14) => self.rgx_create_render_context(&in_buf, &mut out_buf)?,
            (BRIDGE_RGXTA3D, 15) => self.rgx_create_hw_rt_data_set2(&in_buf, &mut out_buf)?,

            // ===== Bridge 137: rgxtq2 =====
            (BRIDGE_RGXTQ2, 0) => self.rgx_tdm_create_transfer_context(&in_buf, &mut out_buf)?,
            (BRIDGE_RGXTQ2, 1) | (BRIDGE_RGXTQ2, 6) => write_u32(&mut out_buf, 0, PVRSRV_OK),
            (BRIDGE_RGXTQ2, 4) => self.rgx_tdm_submit_transfer2(&in_buf, &mut out_buf)?,
            (BRIDGE_RGXTQ2, 5) => self.rgx_tdm_get_shared_memory(&mut out_buf)?,

            (bid, fid) => {
                // Rate-limit unhandled bridge diagnostics so unexpected ioctls
                // never flood the synchronous 115200-baud UART console.
                if UNHANDLED_BRIDGE_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 16 {
                    ostd::warn!(
                        "ASTERINAS_POWERVR_BRIDGE unhandled bridge={} func={} in={} out={}",
                        bid,
                        fid,
                        in_len,
                        out_len,
                    );
                }
                if out_len >= 4 {
                    write_u32(&mut out_buf, 0, PVRSRV_ERROR_NOT_SUPPORTED);
                }
            }
        }

        if out_len > 0 && pkg.out_data_ptr != 0 {
            current_userspace!().write_bytes(pkg.out_data_ptr as usize, &out_buf)?;
        }
        Ok(())
    }

    fn srvcore_connect(&self, _in_buf: &[u8], out_buf: &mut [u8]) {
        // out: { ui64PackedBvnc: u64 (0), eError: u32 (8), ui32CapabilityFlags: u32 (12), ui8KernelArch: u8 (16) }
        write_u64(out_buf, 0, POWERVR_BVNC);
        write_u32(out_buf, 8, PVRSRV_OK);
        write_u32(out_buf, 12, 0);
        if out_buf.len() > 16 {
            out_buf[16] = 64;
        }
    }

    fn srvcore_acquire_info_page(&mut self, out_buf: &mut [u8]) -> Result<()> {
        let handle = if let Some(h) = self.info_page_pmr {
            h
        } else {
            let pmr = PvrPmr::alloc(PAGE_SIZE, 0)?;
            let mut page = [0u32; 64];
            page[0] = 0; // CACHEOP_INFO_UMKMTHRESHLD: always route to KM
            page[1] = 1 << 20; // CACHEOP_INFO_KMDFTHRESHLD
            page[2] = 64; // CACHEOP_INFO_LINESIZE
            page[3] = PAGE_SIZE as u32; // CACHEOP_INFO_PGSIZE
            page[16] = 100; // TIMEOUT_INFO_VALUE_RETRIES
            page[17] = 10_000; // TIMEOUT_INFO_VALUE_TIMEOUT_MS
            page[18] = 5; // TIMEOUT_INFO_CONDITION_RETRIES
            page[19] = 500; // TIMEOUT_INFO_CONDITION_TIMEOUT_MS
            page[20] = 10; // TIMEOUT_INFO_TASK_QUEUE_RETRIES
            page[21] = 1000; // TIMEOUT_INFO_TASK_QUEUE_FLUSH_TIMEOUT_MS
            page[32] = 0x0000_0b57; // BRIDGE_INFO_RGX_BRIDGES (exact RockOS gui32RGXBridges)
            page[33] = 0x02c8_a847; // BRIDGE_INFO_PVR_BRIDGES (exact RockOS gui32PVRBridges)
            page[40] = 0; // DEBUG_FEATURE_FLAGS
            page[48] = 256 * 1024 * 1024; // DEVMEM_INFO_PHYS_BUF_MAX_SIZE
            let mut bytes = [0u8; 256];
            for (i, w) in page.iter().enumerate() {
                bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            let _ = pmr.frames[0].write_bytes(0, &bytes);
            pmr.flush_cache();
            let h = self.alloc_handle();
            self.pmrs.insert(h, pmr);
            self.info_page_pmr = Some(h);
            h
        };
        write_u64(out_buf, 0, handle);
        write_u32(out_buf, 8, PVRSRV_OK);
        Ok(())
    }

    fn sync_alloc_primitive_block(&mut self, out_buf: &mut [u8]) -> Result<()> {
        // Allocate SyncPrim pages with the EIC7700 hardware uncached DRAM alias
        // so neither kernel `sync_prim_set` nor userspace polling ever dirties
        // a 64-byte CPU cache line shared with live GPU SyncPrim updates.
        let pmr = PvrPmr::alloc_with_alias(PAGE_SIZE, 0, true)?;
        let paddr = pmr.paddrs[0];
        let uncached_io = ostd::mm::dma::map_eic7700_uncached_dram_alias(paddr..paddr + PAGE_SIZE)
            .ok()
            .flatten();
        let fw_obj =
            match with_runtime(|rt| rt.map_fw_external_pages(&[paddr], false, false, false)) {
                Ok(obj) => obj,
                Err(_) => {
                    write_u32(out_buf, 16, PVRSRV_ERROR_OUT_OF_MEMORY);
                    return Ok(());
                }
            };
        let pmr_handle = self.alloc_handle();
        self.pmrs.insert(pmr_handle, pmr);
        let sync_handle = self.alloc_handle();
        let fw_addr = fw_obj.fw_addr;
        self.sync_blocks.insert(
            sync_handle,
            SyncBlock {
                pmr_handle,
                fw_obj,
                uncached_io,
            },
        );
        // out: { hSyncHandle: u64 (0), hhSyncPMR: u64 (8), eError: u32 (16), ui32SyncPrimBlockSize: u32 (20), ui32SyncPrimVAddr: u32 (24) }
        write_u64(out_buf, 0, sync_handle);
        write_u64(out_buf, 8, pmr_handle);
        write_u32(out_buf, 16, PVRSRV_OK);
        write_u32(out_buf, 20, PAGE_SIZE as u32);
        write_u32(out_buf, 24, fw_addr);
        Ok(())
    }

    fn sync_prim_set(&self, in_buf: &[u8], out_buf: &mut [u8]) {
        // in: { hSyncHandle: u64 (0), ui32Index: u32 (8), ui32Value: u32 (12) }
        let h_sync = read_u64(in_buf, 0);
        let idx = read_u32(in_buf, 8) as usize;
        let val = read_u32(in_buf, 12);
        let Some(sb) = self.sync_blocks.get(&h_sync) else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        if let Some(pmr) = self.pmrs.get(&sb.pmr_handle)
            && idx * 4 + 4 <= pmr.size
        {
            if let Some(ref io) = sb.uncached_io {
                let _ = io.write_once(idx * 4, &val);
                core::sync::atomic::fence(Ordering::SeqCst);
            } else {
                let _ = pmr.frames[0].write_bytes(idx * 4, &val.to_le_bytes());
                pmr.flush_cache();
            }
        }
        write_u32(out_buf, 0, PVRSRV_OK);
    }

    fn mm_local_import_pmr(&mut self, in_buf: &[u8], out_buf: &mut [u8]) {
        // in: { hExtHandle: u64 (0) }
        // out: { uiAlign: u64 (0), uiSize: u64 (8), hPMR: u64 (16), eError: u32 (24) }
        let h = read_u64(in_buf, 0);
        let Some(size) = self.pmrs.get(&h).map(|p| p.size) else {
            write_u32(out_buf, 24, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        if let Some(rc) = self.pmr_refs.get_mut(&h) {
            *rc = rc.saturating_add(1);
        }
        write_u64(out_buf, 0, PAGE_SIZE as u64);
        write_u64(out_buf, 8, size as u64);
        write_u64(out_buf, 16, h);
        write_u32(out_buf, 24, PVRSRV_OK);
    }

    fn mm_unref_pmr(&mut self, in_buf: &[u8], out_buf: &mut [u8]) {
        // in: { hPMR: u64 (0) }, out: { eError: u32 (0) }
        let h = read_u64(in_buf, 0);
        if self.info_page_pmr != Some(h) && self.tdm_shared_pmr != Some(h) {
            let should_remove = match self.pmr_refs.get_mut(&h) {
                Some(rc) if *rc > 1 => {
                    *rc -= 1;
                    false
                }
                Some(_) => true,
                None => false,
            };
            // Never drop physical frames while any GPU MMU context still has
            // their physical addresses mapped; `GpuMmu4` retains those PTEs
            // until the context or render FD is destroyed.
            let still_gpu_mapped = self
                .mem_ctxs
                .values()
                .any(|ctx| ctx.mapped_pmrs.contains(&h));
            if should_remove && !still_gpu_mapped {
                self.pmr_refs.remove(&h);
                self.pmrs.remove(&h);
            }
        }
        write_u32(out_buf, 0, PVRSRV_OK);
    }

    fn mm_new_ram_backed_pmr(&mut self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // in (56 B): uiSize (0, u64), ..., uiFlags (48, u64)
        let ui_size = read_u64(in_buf, 0) as usize;
        let ui_flags = read_u64(in_buf, 48);
        let pmr = PvrPmr::alloc_with_alias(ui_size, ui_flags, true)?;
        let handle = self.alloc_handle();
        self.pmrs.insert(handle, pmr);
        self.pmr_refs.insert(handle, 1);
        // out (20 B): hPMRPtr (0, u64), eError (8, u32), uiOutFlags (12, u64)
        write_u64(out_buf, 0, handle);
        write_u32(out_buf, 8, PVRSRV_OK);
        write_u64(out_buf, 12, ui_flags);
        Ok(())
    }

    fn mm_devmem_ctx_create(&mut self, out_buf: &mut [u8]) {
        let Ok(mut mmu) = GpuMmu4::new() else {
            write_u32(out_buf, 16, PVRSRV_ERROR_OUT_OF_MEMORY);
            return;
        };
        let mut mapped_pmrs = Vec::new();
        // Map the TQ USC shader code binary (rgx.sh.30.3.408.101 fragment section)
        // at RGX_USCCODE_HEAP_BASE + 0x10000 (0xe0_0001_0000), matching USCHeapInit.
        if let Some((_cli, usc)) = get_tq_shaders()
            && let Ok(usc_pmr) = PvrPmr::alloc(usc.len(), 0)
        {
            usc_pmr.write_all_bytes(&usc);
            if mmu
                .map_external_pages(0x00e0_0001_0000, &usc_pmr.paddrs, true, false)
                .is_ok()
            {
                let usc_h = self.alloc_handle();
                self.pmrs.insert(usc_h, usc_pmr);
                mapped_pmrs.push(usc_h);
            }
        }
        let pc_daddr = mmu.root_daddr() as u64;
        let fw_mem_ctx = match with_runtime(|rt| {
            let obj = rt.alloc_fw_object(48, false, false, false)?;
            let mut buf = [0u8; 48];
            buf[0..8].copy_from_slice(&pc_daddr.to_le_bytes());
            buf[8..12].copy_from_slice(&u32::MAX.to_le_bytes()); // RGXFW_BIF_INVALID_PCSET
            rt.write_fw_bytes(obj.gpu_vaddr, &buf)?;
            Ok(obj)
        }) {
            Ok(obj) => obj,
            Err(_) => {
                write_u32(out_buf, 16, PVRSRV_ERROR_OUT_OF_MEMORY);
                return;
            }
        };
        let h = self.alloc_handle();
        self.mem_ctxs.insert(
            h,
            DevMemCtx {
                mmu,
                fw_mem_ctx,
                mapped_pmrs,
            },
        );
        // out (24 B): hDevMemServerContext (0, u64), hPrivData (8, u64), eError (16, u32), ui32CPUCacheLineSize (20, u32)
        write_u64(out_buf, 0, h);
        write_u64(out_buf, 8, h);
        write_u32(out_buf, 16, PVRSRV_OK);
        write_u32(out_buf, 20, 64);
    }

    fn mm_devmem_heap_create(&mut self, in_buf: &[u8], out_buf: &mut [u8]) {
        // in (16 B): hDevmemCtx (0, u64), ui32HeapConfigIndex (8, u32), ui32HeapIndex (12, u32)
        let ctx_handle = read_u64(in_buf, 0);
        let heap_index = read_u32(in_buf, 12) as usize;
        let log2_page_size = VOLCANIC_HEAPS
            .get(heap_index)
            .map_or(12, |def| def.log2_page_size);
        let h = self.alloc_handle();
        self.heaps.insert(
            h,
            DevMemHeap {
                ctx_handle,
                log2_page_size,
            },
        );
        // out (12 B): hDevmemHeapPtr (0, u64), eError (8, u32)
        write_u64(out_buf, 0, h);
        write_u32(out_buf, 8, PVRSRV_OK);
    }

    fn mm_devmem_reserve_range(&mut self, in_buf: &[u8], out_buf: &mut [u8]) {
        // PVRSRV_BRIDGE_IN_DEVMEMINTRESERVERANGE (32 B):
        // sAddress (0, u64), uiLength (8, u64), hDevmemServerHeap (16, u64), uiFlags (24, u64)
        // OUT (12 B): hReservation (0, u64), eError (8, u32)
        let dev_vaddr = read_u64(in_buf, 0);
        let size = read_u64(in_buf, 8);
        let heap_h = read_u64(in_buf, 16);
        let Some(heap) = self.heaps.get(&heap_h) else {
            write_u32(out_buf, 8, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        let ctx_handle = heap.ctx_handle;
        let log2_page_size = heap.log2_page_size;
        let res_handle = self.alloc_handle();
        self.reservations.insert(
            res_handle,
            Reservation {
                ctx_handle,
                dev_vaddr,
                size,
                pmr_handle: 0,
                log2_page_size,
            },
        );
        write_u64(out_buf, 0, res_handle);
        write_u32(out_buf, 8, PVRSRV_OK);
    }

    fn mm_devmem_map_pmr(&mut self, in_buf: &[u8], out_buf: &mut [u8]) {
        // PVRSRV_BRIDGE_IN_DEVMEMINTMAPPMR (16 B): hPMR (0, u64), hReservation (8, u64)
        // OUT (4 B): eError (0, u32)
        let h_pmr = read_u64(in_buf, 0);
        let h_res = read_u64(in_buf, 8);
        let Some((ctx_handle, dev_vaddr)) = self.reservations.get_mut(&h_res).map(|r| {
            r.pmr_handle = h_pmr;
            (r.ctx_handle, r.dev_vaddr)
        }) else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        let Some(pmr) = self.pmrs.get(&h_pmr).cloned() else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        let Some(ctx) = self.mem_ctxs.get_mut(&ctx_handle) else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        if ctx
            .mmu
            .map_external_pages(dev_vaddr as usize, &pmr.paddrs, false, false)
            .is_err()
        {
            write_u32(out_buf, 0, PVRSRV_ERROR_OUT_OF_MEMORY);
            return;
        }
        if !ctx.mapped_pmrs.contains(&h_pmr) {
            ctx.mapped_pmrs.push(h_pmr);
        }
        let fw_mem_ctx_addr = ctx.fw_mem_ctx.fw_addr;
        let _ = with_runtime(|rt| rt.invalidate_mmu_cache(fw_mem_ctx_addr));
        write_u32(out_buf, 0, PVRSRV_OK);
    }

    fn mm_reserve_and_map_pmr(&mut self, in_buf: &[u8], out_buf: &mut [u8]) {
        // in (40 B): sAddress (0, u64), uiLength (8, u64), hDevmemServerHeap (16, u64), hPMR (24, u64), uiFlags (32, u64)
        let dev_vaddr = read_u64(in_buf, 0);
        let length = read_u64(in_buf, 8);
        let heap_handle = read_u64(in_buf, 16);
        let pmr_handle = read_u64(in_buf, 24);
        let flags = read_u64(in_buf, 32);

        let Some(heap) = self.heaps.get(&heap_handle) else {
            write_u32(out_buf, 8, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        let ctx_handle = heap.ctx_handle;
        let log2_page_size = heap.log2_page_size;
        let Some(pmr) = self.pmrs.get(&pmr_handle).cloned() else {
            write_u32(out_buf, 8, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        let Some(ctx) = self.mem_ctxs.get_mut(&ctx_handle) else {
            write_u32(out_buf, 8, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };

        // Map client PMRs read-write in GpuMmu4 so render targets, staging
        // buffers, and sparse allocations are always writable by TA/3D/TDM.
        let read_only = false;
        let _ = flags;
        if ctx
            .mmu
            .map_external_pages(dev_vaddr as usize, &pmr.paddrs, read_only, false)
            .is_err()
        {
            write_u32(out_buf, 8, PVRSRV_ERROR_INVALID_PARAMS);
            return;
        }
        ctx.mapped_pmrs.push(pmr_handle);
        let fw_mem_ctx_addr = ctx.fw_mem_ctx.fw_addr;
        let _ = with_runtime(|rt| rt.invalidate_mmu_cache(fw_mem_ctx_addr));

        let res_handle = self.alloc_handle();
        self.reservations.insert(
            res_handle,
            Reservation {
                ctx_handle,
                dev_vaddr,
                size: length,
                pmr_handle,
                log2_page_size,
            },
        );
        // out (12 B): hReservation (0, u64), eError (8, u32)
        write_u64(out_buf, 0, res_handle);
        write_u32(out_buf, 8, PVRSRV_OK);
    }

    fn mm_devmemx_reserve_range(&mut self, in_buf: &[u8], out_buf: &mut [u8]) {
        // PVRSRV_BRIDGE_IN_DEVMEMXINTRESERVERANGE (24 B):
        // sAddress (0, u64), uiLength (8, u64), hDevmemServerHeap (16, u64)
        // OUT (12 B): hReservation (0, u64), eError (8, u32)
        let dev_vaddr = read_u64(in_buf, 0);
        let size = read_u64(in_buf, 8);
        let heap_h = read_u64(in_buf, 16);
        let Some(heap) = self.heaps.get(&heap_h) else {
            write_u32(out_buf, 8, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        let ctx_handle = heap.ctx_handle;
        let log2_page_size = heap.log2_page_size;
        let res_handle = self.alloc_handle();
        self.reservations.insert(
            res_handle,
            Reservation {
                ctx_handle,
                dev_vaddr,
                size,
                pmr_handle: 0,
                log2_page_size,
            },
        );
        write_u64(out_buf, 0, res_handle);
        write_u32(out_buf, 8, PVRSRV_OK);
    }

    fn mm_devmemx_map_pages(&mut self, in_buf: &[u8], out_buf: &mut [u8]) {
        // PVRSRV_BRIDGE_IN_DEVMEMXINTMAPPAGES (36 B):
        // hPMR (0, u64), hReservation (8, u64), ui32PageCount (16, u32),
        // ui32PhysPageOffset (20, u32), ui32VirtPageOffset (24, u32), uiFlags (28, u64)
        let h_pmr = read_u64(in_buf, 0);
        let h_res = read_u64(in_buf, 8);
        let page_count = read_u32(in_buf, 16) as usize;
        let phys_off = read_u32(in_buf, 20) as usize;
        let virt_off = read_u32(in_buf, 24) as usize;
        let Some((res_ctx_handle, res_dev_vaddr, log2_page_size)) =
            self.reservations.get_mut(&h_res).map(|r| {
                if r.pmr_handle == 0 {
                    r.pmr_handle = h_pmr;
                }
                (r.ctx_handle, r.dev_vaddr, r.log2_page_size)
            })
        else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        let Some(pmr) = self.pmrs.get(&h_pmr).cloned() else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        let subpages = 1usize << log2_page_size.saturating_sub(12);
        let phys_4k = phys_off.saturating_mul(subpages);
        let count_4k = page_count.saturating_mul(subpages);
        let virt_4k = virt_off.saturating_mul(subpages);
        let end_phys = phys_4k.saturating_add(count_4k).min(pmr.paddrs.len());
        if phys_4k >= end_phys {
            write_u32(out_buf, 0, PVRSRV_OK);
            return;
        }
        let target_va = res_dev_vaddr
            .saturating_add((virt_4k as u64).saturating_mul(PAGE_SIZE as u64))
            as usize;
        let Some(ctx) = self.mem_ctxs.get_mut(&res_ctx_handle) else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        if ctx
            .mmu
            .map_external_pages(target_va, &pmr.paddrs[phys_4k..end_phys], false, false)
            .is_err()
        {
            write_u32(out_buf, 0, PVRSRV_ERROR_OUT_OF_MEMORY);
            return;
        }
        if !ctx.mapped_pmrs.contains(&h_pmr) {
            ctx.mapped_pmrs.push(h_pmr);
        }
        let fw_mem_ctx_addr = ctx.fw_mem_ctx.fw_addr;
        let _ = with_runtime(|rt| rt.invalidate_mmu_cache(fw_mem_ctx_addr));
        write_u32(out_buf, 0, PVRSRV_OK);
    }

    fn mm_phys_heap_get_mem_info2(&self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // PVRSRV_BRIDGE_IN_PHYSHEAPGETMEMINFO2 (20 B):
        // pasapPhysHeapMemStats (0, u64 ptr), peaPhysHeapID (8, u64 ptr), ui32PhysHeapCount (16, u32)
        // OUT (12 B): pasapPhysHeapMemStats (0, u64 ptr), eError (8, u32)
        let stats_ptr = read_u64(in_buf, 0) as usize;
        let count = (read_u32(in_buf, 16) as usize).min(16);
        if stats_ptr != 0 && count > 0 {
            // PHYS_HEAP_MEM_STATS_V2 (32 B):
            // +0 ui64TotalSize, +8 ui64FreeSize, +16 ui32PhysHeapFlags,
            // +20 ePhysHeapType (1 = UMA), +24 ui64DevicesInSPAS (1)
            let mut stat = [0u8; 32];
            stat[0..8].copy_from_slice(&(2u64 * 1024 * 1024 * 1024).to_le_bytes());
            stat[8..16].copy_from_slice(&(1536u64 * 1024 * 1024).to_le_bytes());
            stat[20..24].copy_from_slice(&1u32.to_le_bytes());
            stat[24..32].copy_from_slice(&1u64.to_le_bytes());
            for i in 0..count {
                current_userspace!().write_bytes(stats_ptr + i * 32, &stat)?;
            }
        }
        write_u64(out_buf, 0, stats_ptr as u64);
        write_u32(out_buf, 8, PVRSRV_OK);
        Ok(())
    }

    fn mm_heap_cfg_details(&self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // in (20 B): puiHeapNameOut (0, u64), ui32HeapConfigIndex (8, u32), ui32HeapIndex (12, u32), ui32HeapNameBufSz (16, u32)
        let name_ptr = read_u64(in_buf, 0) as usize;
        let heap_idx = read_u32(in_buf, 12) as usize;
        let name_buf_sz = read_u32(in_buf, 16) as usize;
        let Some(def) = VOLCANIC_HEAPS.get(heap_idx) else {
            write_u32(out_buf, 32, PVRSRV_ERROR_INVALID_PARAMS);
            return Ok(());
        };
        if name_ptr != 0 && name_buf_sz > 0 {
            let mut name_bytes = def.name.as_bytes().to_vec();
            name_bytes.push(0);
            let copy_len = name_bytes.len().min(name_buf_sz);
            current_userspace!().write_bytes(name_ptr, &name_bytes[..copy_len])?;
        }
        // out (44 B): sDevVAddrBase (0, u64), uiHeapLength (8, u64), uiReservedRegionLength (16, u64),
        //             puiHeapNameOut (24, u64), eError (32, u32), ui32Log2DataPageSizeOut (36, u32), ui32Log2ImportAlignmentOut (40, u32)
        write_u64(out_buf, 0, def.base);
        write_u64(out_buf, 8, def.length);
        write_u64(out_buf, 16, def.reserved);
        write_u64(out_buf, 24, name_ptr as u64);
        write_u32(out_buf, 32, PVRSRV_OK);
        write_u32(out_buf, 36, def.log2_page_size);
        write_u32(out_buf, 40, 0);
        Ok(())
    }

    fn dmabuf_import(&mut self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // PVRSRV_BRIDGE_IN_PHYSMEMIMPORTDMABUF:
        // puiName (0, u64), ifd (8, i32), ui32NameSize (12, u32), uiFlags (16, u64)
        // OUT: uiAlign (0, u64), uiSize (8, u64), hPMRPtr (16, u64), eError (24, u32)
        let ifd = read_u32(in_buf, 8) as i32;
        let ui_flags = read_u64(in_buf, 16);
        enum ImportedBacking {
            PvrPmr(Arc<PvrPmr>),
            Card0Object(u32),
            DmaHeapBuf(Arc<crate::device::npu::DmaHeapBuf>),
        }
        let backing = {
            let Some(current_task) = Task::current() else {
                write_u32(out_buf, 24, PVRSRV_ERROR_INVALID_PARAMS);
                return Ok(());
            };
            let Some(thread_local) = current_task.as_thread_local() else {
                write_u32(out_buf, 24, PVRSRV_ERROR_INVALID_PARAMS);
                return Ok(());
            };
            let file_table = thread_local.borrow_file_table();
            let file_table_locked = file_table.read();
            let Ok(fd_num) = ifd.try_into() else {
                write_u32(out_buf, 24, PVRSRV_ERROR_INVALID_PARAMS);
                return Ok(());
            };
            let Ok(file) = file_table_locked.get_file(fd_num) else {
                write_u32(out_buf, 24, PVRSRV_ERROR_HANDLE_NOT_FOUND);
                return Ok(());
            };
            if let Some(pvr_dmabuf) = (**file).downcast_ref::<PvrPmrDmaBufFile>() {
                ImportedBacking::PvrPmr(Arc::clone(&pvr_dmabuf.pmr))
            } else if let Some(dma_buf) = (**file).downcast_ref::<super::prime::DmaBufFile>() {
                ImportedBacking::Card0Object(dma_buf.object_id())
            } else if let Some(heap_buf) = crate::device::npu::lookup_dmabuf_file(&**file) {
                ImportedBacking::DmaHeapBuf(heap_buf)
            } else {
                write_u32(out_buf, 24, PVRSRV_ERROR_INVALID_PARAMS);
                return Ok(());
            }
        };
        let pmr = match backing {
            ImportedBacking::PvrPmr(pmr) => pmr,
            ImportedBacking::Card0Object(object_id) => {
                let Ok((size, frames, paddrs)) = super::prime_object_backing(object_id) else {
                    write_u32(out_buf, 24, PVRSRV_ERROR_OUT_OF_MEMORY);
                    return Ok(());
                };
                let pmr = Arc::new(PvrPmr {
                    size,
                    frames,
                    paddrs,
                    flags: ui_flags,
                    allow_uncached_alias: true,
                    cpu_mapped: AtomicBool::new(false),
                    cpu_mapped_uncached_alias: AtomicBool::new(false),
                });
                // Flush any dirty CPU cachelines from the GEM pool before the non-coherent
                // PowerVR GPU renders into the imported scanout DMA-BUF.
                pmr.flush_cache();
                pmr
            }
            ImportedBacking::DmaHeapBuf(heap_buf) => {
                // Zero-copy import of a contiguous VPU/NPU DMA-Heap buffer into
                // PowerVR GPU address space (e.g. VC8000D NV12 output -> EGLImage).
                heap_buf.flush_cache();
                let seg = heap_buf.segment();
                let size = heap_buf.size();
                let npages = size / PAGE_SIZE;
                let mut frames = Vec::with_capacity(npages);
                let mut paddrs = Vec::with_capacity(npages);
                for page_idx in 0..npages {
                    let frame = seg.slice(&(page_idx * PAGE_SIZE..(page_idx + 1) * PAGE_SIZE));
                    let paddr = frame.paddr();
                    paddrs.push(paddr);
                    // Extract single-page UFrame from the USegment slice.
                    if let Some(uframe) = frame.into_iter().next() {
                        frames.push(uframe);
                    }
                }
                Arc::new(PvrPmr {
                    size,
                    frames,
                    paddrs,
                    flags: ui_flags,
                    allow_uncached_alias: true,
                    cpu_mapped: AtomicBool::new(false),
                    cpu_mapped_uncached_alias: AtomicBool::new(false),
                })
            }
        };
        let size = pmr.size;
        let handle = self.alloc_handle();
        self.pmrs.insert(handle, pmr);
        self.pmr_refs.insert(handle, 1);
        write_u64(out_buf, 0, PAGE_SIZE as u64);
        write_u64(out_buf, 8, size as u64);
        write_u64(out_buf, 16, handle);
        write_u32(out_buf, 24, PVRSRV_OK);
        Ok(())
    }

    fn dmabuf_export(&self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // PVRSRV_BRIDGE_IN_PHYSMEMEXPORTDMABUF: hPMR (0, u64)
        // OUT: eError (0, u32), iFd (4, i32)
        let h_pmr = read_u64(in_buf, 0);
        let Some(pmr) = self.pmrs.get(&h_pmr).cloned() else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            write_u32(out_buf, 4, u32::MAX);
            return Ok(());
        };
        let Some(current_task) = Task::current() else {
            write_u32(out_buf, 0, PVRSRV_ERROR_INVALID_PARAMS);
            write_u32(out_buf, 4, u32::MAX);
            return Ok(());
        };
        let Some(thread_local) = current_task.as_thread_local() else {
            write_u32(out_buf, 0, PVRSRV_ERROR_INVALID_PARAMS);
            write_u32(out_buf, 4, u32::MAX);
            return Ok(());
        };
        let dmabuf = PvrPmrDmaBufFile::new(pmr);
        let file_table = thread_local.borrow_file_table();
        let fd = file_table.lock_and_insert(dmabuf, FdFlags::CLOEXEC)?;
        let fd_num: i32 = fd.into();
        write_u32(out_buf, 0, PVRSRV_OK);
        write_u32(out_buf, 4, fd_num as u32);
        Ok(())
    }

    fn dmabuf_export_gem_handle(&mut self, in_buf: &[u8], out_buf: &mut [u8]) {
        // PVRSRV_BRIDGE_IN_PHYSMEMEXPORTGEMHANDLE: hPMR (0, u64)
        // OUT: eError (0, u32), ui32Handle (4, u32)
        let h_pmr = read_u64(in_buf, 0);
        let Some(pmr) = self.pmrs.get(&h_pmr).cloned() else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            write_u32(out_buf, 4, 0);
            return;
        };
        let gem_handle = self.insert_gem_pmr(pmr);
        write_u32(out_buf, 0, PVRSRV_OK);
        write_u32(out_buf, 4, gem_handle);
    }

    fn cache_op_queue(&self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // PVRSRV_BRIDGE_IN_CACHEOPQUEUE (48 B):
        // piuCacheOp (0), pui64Address (8), puiOffset (16), puiSize (24),
        // phPMR (32), ui32NumCacheOps (40), ui32OpTimeline (44)
        let off_arr_ptr = read_u64(in_buf, 16) as usize;
        let sz_arr_ptr = read_u64(in_buf, 24) as usize;
        let pmr_arr_ptr = read_u64(in_buf, 32) as usize;
        let num_ops = (read_u32(in_buf, 40) as usize).min(256);
        if pmr_arr_ptr != 0 && num_ops > 0 {
            let mut handles_raw = vec![0u8; num_ops * 8];
            current_userspace!().read_bytes(pmr_arr_ptr, &mut handles_raw)?;
            let mut offs_raw = vec![0u8; num_ops * 8];
            let has_offs = off_arr_ptr != 0
                && current_userspace!()
                    .read_bytes(off_arr_ptr, &mut offs_raw)
                    .is_ok();
            let mut szs_raw = vec![0u8; num_ops * 8];
            let has_szs = sz_arr_ptr != 0
                && current_userspace!()
                    .read_bytes(sz_arr_ptr, &mut szs_raw)
                    .is_ok();
            for i in 0..num_ops {
                let h = u64::from_le_bytes(handles_raw[i * 8..i * 8 + 8].try_into().unwrap());
                if let Some(pmr) = self.pmrs.get(&h) {
                    if has_offs && has_szs {
                        let off = u64::from_le_bytes(offs_raw[i * 8..i * 8 + 8].try_into().unwrap())
                            as usize;
                        let sz = u64::from_le_bytes(szs_raw[i * 8..i * 8 + 8].try_into().unwrap())
                            as usize;
                        if sz > 0 {
                            pmr.flush_range(off, sz);
                        } else {
                            pmr.flush_cache();
                        }
                    } else {
                        pmr.flush_cache();
                    }
                }
            }
        }
        write_u32(out_buf, 0, PVRSRV_OK);
        Ok(())
    }

    fn cache_op_exec(&self, in_buf: &[u8], out_buf: &mut [u8]) {
        // PVRSRV_BRIDGE_IN_CACHEOPEXEC (36 B):
        // ui64Address (0, u64), uiOffset (8, u64), uiSize (16, u64),
        // hPMR (24, u64), iuCacheOp (32, u32)
        let off = read_u64(in_buf, 8) as usize;
        let sz = read_u64(in_buf, 16) as usize;
        let h = read_u64(in_buf, 24);
        if let Some(pmr) = self.pmrs.get(&h) {
            if sz > 0 {
                pmr.flush_range(off, sz);
            } else {
                pmr.flush_cache();
            }
        }
        write_u32(out_buf, 0, PVRSRV_OK);
    }

    fn rgx_create_freelist(&mut self, in_buf: &[u8], out_buf: &mut [u8]) {
        // in (41 B): hFreeListAndStateReservation (0, u64), hMemCtxPrivData (8, u64),
        //            hsGlobalFreeList (16, u64), ui32GrowFLPages (24, u32),
        //            ui32GrowParamThreshold (28, u32), ui32InitFLPages (32, u32),
        //            ui32MaxFLPages (36, u32), bbFreeListCheck (40, u8)
        let res_handle = read_u64(in_buf, 0);
        let grow_pages = read_u32(in_buf, 24);
        let grow_threshold = read_u32(in_buf, 28);
        let init_pages = read_u32(in_buf, 32).max(1);
        let max_pages = read_u32(in_buf, 36).max(init_pages);
        let Some(res) = self.reservations.get(&res_handle) else {
            write_u32(out_buf, 8, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };
        let Some(fl_pmr) = self.pmrs.get(&res.pmr_handle).cloned() else {
            write_u32(out_buf, 8, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return;
        };

        // Volcanic RGXCreateFreeList layout (30.3.408.101, SLC cache line = 1024 bits = 128 B):
        // - Offset 0..32: RGX_PM_FREELISTSTATE_BUFFER (sFreeListStateDevVAddr)
        // - Offset 128..: FreeList physical page-index array (sFreeListBaseDevVAddr)
        const FREELIST_OFFSET: u64 = 128;
        let state_va = res.dev_vaddr;
        let base_va = state_va.saturating_add(FREELIST_OFFSET);

        // Pre-populate Parameter Buffer pages up to min(max_pages, 2048) (8 MiB)
        // with grow_pages = 0 so high-resolution 2560x1600 multi-FBO scenes never
        // stall waiting on an asynchronous FWCCB freelist-grow request.
        let pmr_max_entries = (fl_pmr.size.saturating_sub(FREELIST_OFFSET as usize) / 4) as u32;
        let alloc_pages = max_pages
            .min(2048)
            .min(pmr_max_entries)
            .max(init_pages.min(pmr_max_entries))
            & !7u32;
        let alloc_pages = alloc_pages.max(init_pages.min(pmr_max_entries)).max(1);
        let ready_pages = 0u32;
        let grow_pages = 0u32;
        let _ = grow_threshold;
        let current_pages = alloc_pages;

        // Allocate real 4 KiB Die-0 physical Parameter Buffer pages and populate
        // the FreeList page-entry array with (paddr >> 12) u32 entries.
        let Ok(pb_pmr) = PvrPmr::alloc((alloc_pages as usize) * PAGE_SIZE, 0) else {
            write_u32(out_buf, 8, PVRSRV_ERROR_OUT_OF_MEMORY);
            return;
        };
        let start_page = max_pages.saturating_sub(alloc_pages) as usize;
        let entries_off = (FREELIST_OFFSET as usize) + ((start_page * 4) & !31usize);
        let mut entries = Vec::with_capacity((alloc_pages as usize) * 4);
        for &paddr in pb_pmr.paddrs.iter().take(alloc_pages as usize) {
            let pfn = (paddr >> 12) as u32;
            entries.extend_from_slice(&pfn.to_le_bytes());
        }
        fl_pmr.write_bytes_at(entries_off, &entries);

        // Write RGX_PM_FREELISTSTATE_BUFFER at offset 0 of fl_pmr.
        // On 30.3.408.101, RGX_FEATURE_PM_BYTE_ALIGNED_BASE_ADDRESSES is set:
        // ALIGNSHIFT=5, SHIFT=5 => u32_0..u32_1 holds (sFLBaseAddr & !31) directly.
        let fl_base_addr = (base_va + (start_page as u64) * 4) & !31u64;
        let mut fl_state = [0u8; 32];
        fl_state[0..8].copy_from_slice(&fl_base_addr.to_le_bytes());
        fl_state[8..12].copy_from_slice(&current_pages.saturating_sub(1).to_le_bytes());
        fl_pmr.write_bytes_at(0, &fl_state);
        fl_pmr.flush_cache();

        let fw_obj = match with_runtime(|rt| {
            let obj = rt.alloc_fw_object(64, false, false, false)?;
            let fl_id = rt.next_freelist_id();
            let mut buf = [0u8; 64];
            buf[0..8].copy_from_slice(&base_va.to_le_bytes());
            buf[8..16].copy_from_slice(&state_va.to_le_bytes());
            buf[16..24].copy_from_slice(&0u64.to_le_bytes());
            buf[24..28].copy_from_slice(&max_pages.to_le_bytes());
            buf[28..32].copy_from_slice(&grow_pages.to_le_bytes());
            buf[32..36].copy_from_slice(&current_pages.to_le_bytes());
            buf[36..40].copy_from_slice(&fl_id.to_le_bytes());
            buf[44..48].copy_from_slice(&ready_pages.to_le_bytes());
            rt.write_fw_bytes(obj.gpu_vaddr, &buf)?;
            Ok(obj)
        }) {
            Ok(obj) => obj,
            Err(_) => {
                write_u32(out_buf, 8, PVRSRV_ERROR_OUT_OF_MEMORY);
                return;
            }
        };
        let h = self.alloc_handle();
        self.freelists.insert(
            h,
            FreeListObj {
                fw_obj,
                _pb_pmr: pb_pmr,
            },
        );
        write_u64(out_buf, 0, h);
        write_u32(out_buf, 8, PVRSRV_OK);
    }

    fn rgx_create_hw_rt_data_set2(&mut self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // in (58 B): sVHeapTableDevVAddr (0, u64), hMListsReservation (8, u64),
        //            hPMSecureStatesReservation (16, u64), hPMStatesReservation (24, u64),
        //            psTailPtrsDevVAddr (32, u64 ptr), phKmHwRTDataSet (40, u64 ptr),
        //            phapsFreeLists (48, u64 ptr), ui16MaxRTs (56, u16)
        let vheap_va = read_u64(in_buf, 0);
        let mlists_res_h = read_u64(in_buf, 8);
        let pm_sec_res_h = read_u64(in_buf, 16);
        let pm_state_res_h = read_u64(in_buf, 24);
        let tail_ptrs_ptr = read_u64(in_buf, 32) as usize;
        let out_handles_ptr = read_u64(in_buf, 40) as usize;
        let fl_ptrs_ptr = read_u64(in_buf, 48) as usize;
        let max_rts = if in_buf.len() >= 58 {
            u16::from_le_bytes([in_buf[56], in_buf[57]]) as u32
        } else {
            1
        };

        let (pm_state_va, pm_state_size, pm_state_pmr_h) = self
            .reservations
            .get(&pm_state_res_h)
            .map_or((0, 0, 0), |r| (r.dev_vaddr, r.size, r.pmr_handle));
        let (pm_sec_va, pm_sec_size) = self
            .reservations
            .get(&pm_sec_res_h)
            .map_or((0, 0), |r| (r.dev_vaddr, r.size));
        let (mlists_va, mlists_size) = self
            .reservations
            .get(&mlists_res_h)
            .map_or((0, 0), |r| (r.dev_vaddr, r.size));

        // Each HWRTData slot (RGXMKIF_NUM_RTDATAS = 2) owns half of PMState,
        // PMSecureState, and MLists. Aligned RenderState size is 256 B (184 B
        // aligned to 128 B SLC cache line).
        let pm_state_stride = (pm_state_size / 2).max(256);
        let pm_sec_stride = (pm_sec_size / 2).max(256);
        let mlists_stride = mlists_size / 2;

        // On single-GEOM Volcanic (30.3.408.101), RGXMKIF_NUM_GEOMDATAS == 1,
        // so both HWRTData slots share asTailPtrsDevVAddr[0].
        let mut tail_raw = [0u8; 8];
        if tail_ptrs_ptr != 0 {
            let _ = current_userspace!().read_bytes(tail_ptrs_ptr, &mut tail_raw);
        }
        let tail_va = u64::from_le_bytes(tail_raw);
        let mut fl_raw = [0u8; 16];
        if fl_ptrs_ptr != 0 {
            let _ = current_userspace!().read_bytes(fl_ptrs_ptr, &mut fl_raw);
        }
        let fl0_h = u64::from_le_bytes(fl_raw[0..8].try_into().unwrap());
        let fl1_h = u64::from_le_bytes(fl_raw[8..16].try_into().unwrap());
        let fl0_fw = self.freelists.get(&fl0_h).map_or(0, |f| f.fw_obj.fw_addr);
        let fl1_fw = self.freelists.get(&fl1_h).map_or(0, |f| f.fw_obj.fw_addr);

        let pm_state_pmr = self.pmrs.get(&pm_state_pmr_h).cloned();
        let mut rt_handles = [0u64; 2];
        for i in 0..2 {
            let slot_pm_state_va = pm_state_va.saturating_add(pm_state_stride * i as u64);
            let slot_pm_sec_va = pm_sec_va.saturating_add(pm_sec_stride * i as u64);
            let slot_mlist_va = mlists_va.saturating_add(mlists_stride * i as u64);

            // Volcanic _WritePMStateBuffer (rgxdefs_km.h):
            // 46 dwords (184 B), u32[2..4] = MListBaseAddr & !0xf, u32[6..8] = VHeapBaseAddr & !0xf.
            if let Some(ref pmr) = pm_state_pmr {
                let mut rstate = [0u8; 184];
                rstate[8..16].copy_from_slice(&(slot_mlist_va & !0xfu64).to_le_bytes());
                rstate[24..32].copy_from_slice(&(vheap_va & !0xfu64).to_le_bytes());
                pmr.write_bytes_at((pm_state_stride as usize) * i, &rstate);
                pmr.flush_cache();
            }

            let fw_obj = match with_runtime(|rt| {
                let obj = rt.alloc_fw_object(256, false, false, false)?;
                let mut buf = [0u8; 256];
                // Compiler-verified Volcanic RGXFWIF_HWRTDATA (256 B) offsets:
                // sPMRenderStateDevVAddr=+80, sPMSecureRenderStateDevVAddr=+88,
                // apsFreeLists[0..2]=+96..+104, bRenderStateNeedsReset=+112 (0=FALSE),
                // sRTACtl.ui32MaxRTs=+148, sTailPtrsDevVAddr=+160.
                buf[80..88].copy_from_slice(&slot_pm_state_va.to_le_bytes());
                buf[88..96].copy_from_slice(&slot_pm_sec_va.to_le_bytes());
                buf[96..100].copy_from_slice(&fl0_fw.to_le_bytes());
                buf[100..104].copy_from_slice(&fl1_fw.to_le_bytes());
                buf[112] = 0; // bRenderStateNeedsReset = IMG_FALSE
                buf[148..152].copy_from_slice(&max_rts.to_le_bytes());
                buf[160..168].copy_from_slice(&tail_va.to_le_bytes());
                rt.write_fw_bytes(obj.gpu_vaddr, &buf)?;
                Ok(obj)
            }) {
                Ok(obj) => obj,
                Err(_) => {
                    write_u32(out_buf, 8, PVRSRV_ERROR_OUT_OF_MEMORY);
                    return Ok(());
                }
            };
            let h = self.alloc_handle();
            self.hw_rt_datas.insert(h, HwRtDataObj { fw_obj });
            rt_handles[i] = h;
        }
        if let Some(ref pmr) = pm_state_pmr {
            pmr.flush_cache();
        }

        if out_handles_ptr != 0 {
            let mut out_h_bytes = [0u8; 16];
            out_h_bytes[0..8].copy_from_slice(&rt_handles[0].to_le_bytes());
            out_h_bytes[8..16].copy_from_slice(&rt_handles[1].to_le_bytes());
            current_userspace!().write_bytes(out_handles_ptr, &out_h_bytes)?;
        }
        // out (12 B): phKmHwRTDataSet (0, u64), eError (8, u32)
        write_u64(out_buf, 0, out_handles_ptr as u64);
        write_u32(out_buf, 8, PVRSRV_OK);
        Ok(())
    }

    fn rgx_create_render_context(&mut self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // in (60 B): ui64RobustnessAddress (0, u64), hPrivData (8, u64),
        //            pui8FrameworkCmd (16, u64), pui8StaticRenderContextState (24, u64),
        //            i32Priority (32, i32), ui32ContextFlags (36, u32),
        //            ui32FrameworkCmdSize (40, u32), ui32Max3DDeadlineMS (44, u32),
        //            ui32MaxTADeadlineMS (48, u32), ui32PackedCCBSizeU8888 (52, u32),
        //            ui32StaticRenderContextStateSize (56, u32)
        let ctx_handle = read_u64(in_buf, 8);
        let rf_ptr = read_u64(in_buf, 16) as usize;
        let static_state_ptr = read_u64(in_buf, 24) as usize;
        let priority = read_u32(in_buf, 32);
        let rf_size = (read_u32(in_buf, 40) as usize).min(4096);
        let max_3d_ms = read_u32(in_buf, 44);
        let max_ta_ms = read_u32(in_buf, 48);
        let static_state_size = (read_u32(in_buf, 56) as usize).min(248);

        let Some(mem_ctx) = self.mem_ctxs.get(&ctx_handle) else {
            write_u32(out_buf, 8, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return Ok(());
        };
        let fw_mem_ctx_addr = mem_ctx.fw_mem_ctx.fw_addr;

        let mut rf_bytes = vec![0u8; rf_size];
        if rf_ptr != 0 && rf_size > 0 {
            current_userspace!().read_bytes(rf_ptr, &mut rf_bytes)?;
        }
        let mut static_state = vec![0u8; static_state_size];
        if static_state_ptr != 0 && static_state_size > 0 {
            current_userspace!().read_bytes(static_state_ptr, &mut static_state)?;
        }

        let created = with_runtime(|rt| {
            let ta_ccb = ClientCcb::alloc(rt)?;
            let r3d_ccb = ClientCcb::alloc(rt)?;
            let ta_state = rt.alloc_fw_object(256, false, false, false)?;
            let r3d_state = rt.alloc_fw_object(256, false, false, false)?;
            let rf_cmd = if !rf_bytes.is_empty() {
                let obj = rt.alloc_fw_object(rf_bytes.len(), false, false, false)?;
                rt.write_fw_bytes(obj.gpu_vaddr, &rf_bytes)?;
                Some(obj)
            } else {
                None
            };
            let rf_fw = rf_cmd.map_or(0, |o| o.fw_addr);
            let fw_render_ctx = rt.alloc_fw_object(792, false, false, false)?;
            let mut buf = [0u8; 792];
            populate_common_ctx(
                &mut buf[0..232],
                &ta_ccb,
                ta_state.fw_addr,
                priority,
                rf_fw,
                RGXFWIF_DM_GEOM,
                fw_mem_ctx_addr,
                max_ta_ms,
            );
            populate_common_ctx(
                &mut buf[232..464],
                &r3d_ccb,
                r3d_state.fw_addr,
                priority,
                rf_fw,
                RGXFWIF_DM_3D,
                fw_mem_ctx_addr,
                max_3d_ms,
            );
            if !static_state.is_empty() {
                buf[464..464 + static_state.len()].copy_from_slice(&static_state);
            }
            rt.write_fw_bytes(fw_render_ctx.gpu_vaddr, &buf)?;
            Ok(RenderContext {
                ctx_handle,
                fw_render_ctx,
                ta_ccb,
                r3d_ccb,
                _ta_state: ta_state,
                _r3d_state: r3d_state,
                _rf_cmd: rf_cmd,
                int_job_ref: 1,
            })
        });

        match created {
            Ok(rc) => {
                let h = self.alloc_handle();
                self.render_ctxs.insert(h, rc);
                write_u64(out_buf, 0, h);
                write_u32(out_buf, 8, PVRSRV_OK);
            }
            Err(_) => {
                write_u32(out_buf, 8, PVRSRV_ERROR_OUT_OF_MEMORY);
            }
        }
        Ok(())
    }

    fn rgx_kick_ta3d2(&mut self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // Key offsets in packed 256-byte PVRSRV_BRIDGE_IN_RGXKICKTA3D2:
        // hRenderContext: +32 (u64)
        // pui32Client3DUpdateSyncOffset: +48, pui32Client3DUpdateValue: +56
        // pui32ClientTAFenceSyncOffset: +64, pui32ClientTAFenceValue: +72
        // pui32ClientTAUpdateSyncOffset: +80, pui32ClientTAUpdateValue: +88
        // pui83DCmd: +104, pui83DPRCmd: +112, pui8TACmd: +120
        // phClient3DUpdateSyncPrimBlock: +144
        // phClientTAFenceSyncPrimBlock: +152
        // phClientTAUpdateSyncPrimBlock: +160
        // ui323DCmdSize: +192, ui323DPRCmdSize: +196
        // ui32Client3DUpdateCount: +200, ui32ClientTAFenceCount: +204, ui32ClientTAUpdateCount: +208
        // ui32ExtJobRef: +212
        // ui32TACmdSize: +248
        // bbAbort: +252, bbKick3D: +253, bbKickPR: +254, bbKickTA: +255
        if in_buf.len() < 256 {
            write_u32(out_buf, 0, PVRSRV_ERROR_INVALID_PARAMS);
            return Ok(());
        }
        let h_hw_rt_data_set = read_u64(in_buf, 8);
        let h_pr_fence_blk = read_u64(in_buf, 24);
        let h_rc = read_u64(in_buf, 32);
        let p_3d_cmd = read_u64(in_buf, 104) as usize;
        let p_3dpr_cmd = read_u64(in_buf, 112) as usize;
        let p_ta_cmd = read_u64(in_buf, 120) as usize;
        let sz_3d = (read_u32(in_buf, 192) as usize).min(16384);
        let sz_3dpr = (read_u32(in_buf, 196) as usize).min(16384);
        let cnt_3d_upd = (read_u32(in_buf, 200) as usize).min(32);
        let cnt_ta_fnc = (read_u32(in_buf, 204) as usize).min(32);
        let cnt_ta_upd = (read_u32(in_buf, 208) as usize).min(32);
        let ext_job_ref = read_u32(in_buf, 212);
        let pr_fence_off = read_u32(in_buf, 232);
        let pr_fence_val = read_u32(in_buf, 236);
        let sz_ta = (read_u32(in_buf, 248) as usize).min(16384);
        let kick_3d = in_buf[253] != 0;
        let kick_pr = in_buf[254] != 0;
        let kick_ta = in_buf[255] != 0;

        let pr_fence_ufo = self.sync_blocks.get(&h_pr_fence_blk).map(|sb| {
            let mut ufo = [0u8; 8];
            let fw_addr = sb.fw_obj.fw_addr.wrapping_add(pr_fence_off);
            ufo[0..4].copy_from_slice(&fw_addr.to_le_bytes());
            ufo[4..8].copy_from_slice(&pr_fence_val.to_le_bytes());
            ufo
        });

        let hw_rt_fw = self
            .hw_rt_datas
            .get(&h_hw_rt_data_set)
            .map_or(0, |rt| rt.fw_obj.fw_addr);

        let mut ta_cmd = vec![0u8; sz_ta];
        if kick_ta && p_ta_cmd != 0 && sz_ta > 0 {
            current_userspace!().read_bytes(p_ta_cmd, &mut ta_cmd)?;
            // Patch Volcanic CMDTA3D_SHARED.sHWRTData (+4) and zero asPRBuffer (+8..+16).
            if ta_cmd.len() >= 16 {
                ta_cmd[4..8].copy_from_slice(&hw_rt_fw.to_le_bytes());
                ta_cmd[8..16].fill(0);
            }
        }
        let mut r3d_cmd = vec![0u8; sz_3d];
        if kick_3d && p_3d_cmd != 0 && sz_3d > 0 {
            current_userspace!().read_bytes(p_3d_cmd, &mut r3d_cmd)?;
            if r3d_cmd.len() >= 16 {
                r3d_cmd[4..8].copy_from_slice(&hw_rt_fw.to_le_bytes());
                r3d_cmd[8..16].fill(0);
            }
        }
        let mut r3dpr_cmd = vec![0u8; sz_3dpr];
        if kick_pr && p_3dpr_cmd != 0 && sz_3dpr > 0 {
            current_userspace!().read_bytes(p_3dpr_cmd, &mut r3dpr_cmd)?;
            if r3dpr_cmd.len() >= 16 {
                r3dpr_cmd[4..8].copy_from_slice(&hw_rt_fw.to_le_bytes());
                r3dpr_cmd[8..16].fill(0);
            }
        }

        let ta_fences = self.read_ufo_list(
            read_u64(in_buf, 152) as usize,
            read_u64(in_buf, 64) as usize,
            read_u64(in_buf, 72) as usize,
            cnt_ta_fnc,
        )?;
        let ta_updates = self.read_ufo_list(
            read_u64(in_buf, 160) as usize,
            read_u64(in_buf, 80) as usize,
            read_u64(in_buf, 88) as usize,
            cnt_ta_upd,
        )?;
        let r3d_updates = self.read_ufo_list(
            read_u64(in_buf, 144) as usize,
            read_u64(in_buf, 48) as usize,
            read_u64(in_buf, 56) as usize,
            cnt_3d_upd,
        )?;

        self.flush_sync_blocks();
        // Flush only non-CPU_CACHED CPU-mapped PMRs that could not use the
        // EIC7700 uncached DRAM alias.
        if let Some(rc) = self.render_ctxs.get(&h_rc)
            && let Some(ctx) = self.mem_ctxs.get(&rc.ctx_handle)
        {
            for &pmr_h in &ctx.mapped_pmrs {
                if let Some(pmr) = self.pmrs.get(&pmr_h) {
                    pmr.flush_if_uncached_cpu_mapped();
                }
            }
        }

        let (ta_ctl_vaddr, r3d_ctl_vaddr, ta_prev_woff, r3d_prev_woff) = {
            let Some(rc) = self.render_ctxs.get(&h_rc) else {
                write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
                return Ok(());
            };
            (
                rc.ta_ccb.ctl.gpu_vaddr,
                rc.r3d_ccb.ctl.gpu_vaddr,
                rc.ta_ccb.write_offset,
                rc.r3d_ccb.write_offset,
            )
        };

        // Drain any pending GPU work from *other* render contexts (e.g. Firefox
        // -> Weston DMA-BUF handoff) before submitting, while keeping repeated
        // passes on this context 100% pipelined with the CPU.
        drain_pending_ccbs_except(Some(ta_ctl_vaddr), Some(r3d_ctl_vaddr));
        if kick_ta {
            wait_ccb_space_unlocked(ta_ctl_vaddr, ta_prev_woff, 16 * 1024, 250);
        }
        if kick_3d {
            wait_ccb_space_unlocked(r3d_ctl_vaddr, r3d_prev_woff, 16 * 1024, 250);
        }

        let Some(rc) = self.render_ctxs.get_mut(&h_rc) else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return Ok(());
        };
        let int_ref = rc.int_job_ref;
        rc.int_job_ref = rc.int_job_ref.wrapping_add(1);
        let ta_fw_ctx = rc.fw_render_ctx.fw_addr;
        let r3d_fw_ctx = rc.fw_render_ctx.fw_addr + 232;

        let mut submitted_ta: Option<u32> = None;
        let mut submitted_r3d: Option<u32> = None;
        let res = with_runtime(|rt| {
            let mut ta_woff = 0u32;
            let mut r3d_woff = 0u32;
            if kick_ta {
                if !ta_fences.is_empty() {
                    rc.ta_ccb.append_cmd(
                        rt,
                        RGXFWIF_CCB_CMD_TYPE_FENCE,
                        &ta_fences,
                        ext_job_ref,
                        int_ref,
                    )?;
                }
                if !ta_cmd.is_empty() {
                    rc.ta_ccb.append_cmd(
                        rt,
                        RGXFWIF_CCB_CMD_TYPE_GEOM,
                        &ta_cmd,
                        ext_job_ref,
                        int_ref,
                    )?;
                }
                if !ta_updates.is_empty() {
                    rc.ta_ccb.append_cmd(
                        rt,
                        RGXFWIF_CCB_CMD_TYPE_UPDATE,
                        &ta_updates,
                        ext_job_ref,
                        int_ref,
                    )?;
                }
                ta_woff = rc.ta_ccb.commit_woff(rt)?;
                submitted_ta = Some(ta_woff);
            }
            if kick_3d {
                if kick_pr {
                    if let Some(ref ufo) = pr_fence_ufo {
                        rc.r3d_ccb.append_cmd(
                            rt,
                            RGXFWIF_CCB_CMD_TYPE_FENCE_PR,
                            ufo,
                            ext_job_ref,
                            int_ref,
                        )?;
                    }
                    let pr_payload = if !r3dpr_cmd.is_empty() {
                        &r3dpr_cmd
                    } else {
                        &r3d_cmd
                    };
                    if !pr_payload.is_empty() {
                        rc.r3d_ccb.append_cmd(
                            rt,
                            RGXFWIF_CCB_CMD_TYPE_3D_PR,
                            pr_payload,
                            ext_job_ref,
                            int_ref,
                        )?;
                    }
                }
                if !r3d_cmd.is_empty() {
                    rc.r3d_ccb.append_cmd(
                        rt,
                        RGXFWIF_CCB_CMD_TYPE_3D,
                        &r3d_cmd,
                        ext_job_ref,
                        int_ref,
                    )?;
                }
                if !r3d_updates.is_empty() {
                    rc.r3d_ccb.append_cmd(
                        rt,
                        RGXFWIF_CCB_CMD_TYPE_UPDATE,
                        &r3d_updates,
                        ext_job_ref,
                        int_ref,
                    )?;
                }
                r3d_woff = rc.r3d_ccb.commit_woff(rt)?;
                submitted_r3d = Some(r3d_woff);
            }

            if kick_ta && kick_3d {
                let mut payload = [0u8; 56];
                payload[0..4].copy_from_slice(&ta_fw_ctx.to_le_bytes());
                payload[4..8].copy_from_slice(&ta_woff.to_le_bytes());
                payload[8..12].copy_from_slice(&CLIENT_CCB_WRAP_MASK.to_le_bytes());
                payload[28..32].copy_from_slice(&r3d_fw_ctx.to_le_bytes());
                payload[32..36].copy_from_slice(&r3d_woff.to_le_bytes());
                payload[36..40].copy_from_slice(&CLIENT_CCB_WRAP_MASK.to_le_bytes());
                let (w, r, rtn) = rt.submit_kccb_and_wait(
                    RGXFWIF_KCCB_CMD_COMBINED_TA_3D_KICK,
                    RGXFWIF_DM_GEOM,
                    &payload,
                    250,
                )?;
                let timed_out = r != w;
                if (timed_out && TIMEOUT_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 12)
                    || KICK_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 6
                {
                    let st = rt.firmware_status_summary().unwrap_or((0, 0, 0, 0));
                    let (f1, fpm) = rt.read_mmu_faults();
                    let hwr = rt.hwr_first_record();
                    ostd::warn!(
                        "ASTERINAS_POWERVR_KICK type=TA3D_ASYNC timeout={} ta_w={} r3d_w={} kccb_w={} kccb_r={} rtn={:#x} st={:?} f1={:#x} fpm={:#x} hwr={:#x?} irq={}",
                        timed_out,
                        ta_woff,
                        r3d_woff,
                        w,
                        r,
                        rtn,
                        st,
                        f1,
                        fpm,
                        hwr,
                        irq_count()
                    );
                }
            } else if kick_ta {
                let mut payload = [0u8; 28];
                payload[0..4].copy_from_slice(&ta_fw_ctx.to_le_bytes());
                payload[4..8].copy_from_slice(&ta_woff.to_le_bytes());
                payload[8..12].copy_from_slice(&CLIENT_CCB_WRAP_MASK.to_le_bytes());
                let (w, r, rtn) =
                    rt.submit_kccb_and_wait(RGXFWIF_KCCB_CMD_KICK, RGXFWIF_DM_GEOM, &payload, 500)?;
                if KICK_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 6 {
                    ostd::warn!(
                        "ASTERINAS_POWERVR_KICK type=TA_ASYNC ta_w={} kccb_w={} kccb_r={} rtn={:#x}",
                        ta_woff,
                        w,
                        r,
                        rtn
                    );
                }
            } else if kick_3d {
                let mut payload = [0u8; 28];
                payload[0..4].copy_from_slice(&r3d_fw_ctx.to_le_bytes());
                payload[4..8].copy_from_slice(&r3d_woff.to_le_bytes());
                payload[8..12].copy_from_slice(&CLIENT_CCB_WRAP_MASK.to_le_bytes());
                let (w, r, rtn) =
                    rt.submit_kccb_and_wait(RGXFWIF_KCCB_CMD_KICK, RGXFWIF_DM_3D, &payload, 500)?;
                if KICK_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 6 {
                    ostd::warn!(
                        "ASTERINAS_POWERVR_KICK type=3D_ASYNC r3d_w={} kccb_w={} kccb_r={} rtn={:#x}",
                        r3d_woff,
                        w,
                        r,
                        rtn
                    );
                }
            }
            Ok(())
        });

        if res.is_ok() {
            if let Some(w) = submitted_ta {
                record_pending_ccb(ta_ctl_vaddr, w);
            }
            if let Some(w) = submitted_r3d {
                record_pending_ccb(r3d_ctl_vaddr, w);
            }
        }

        write_u32(
            out_buf,
            0,
            if res.is_ok() {
                PVRSRV_OK
            } else {
                PVRSRV_ERROR_OUT_OF_MEMORY
            },
        );
        write_u32(out_buf, 4, u32::MAX); // hUpdateFence = -1
        write_u32(out_buf, 8, u32::MAX); // hUpdateFence3D = -1
        Ok(())
    }

    fn rgx_create_compute_context(&mut self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // PVRSRV_BRIDGE_IN_RGXCREATECOMPUTECONTEXT (56 B):
        // hPrivData (8, u64), pui8FrameworkCmd (16, u64), pui8StaticComputeContextState (24, u64),
        // i32Priority (32, i32), ui32FrameworkCmdSize (40, u32), ui32MaxDeadlineMS (44, u32),
        // ui32StaticComputeContextStateSize (52, u32)
        // OUT (12 B): hComputeContext (0, u64), eError (8, u32)
        let ctx_handle = read_u64(in_buf, 8);
        let fw_cmd_ptr = read_u64(in_buf, 16) as usize;
        let static_ptr = read_u64(in_buf, 24) as usize;
        let priority = read_u32(in_buf, 32);
        let fw_cmd_sz = (read_u32(in_buf, 40) as usize).min(4096);
        let max_deadline_ms = read_u32(in_buf, 44);
        let static_sz = (read_u32(in_buf, 52) as usize).min(24);

        let mut fw_cmd_bytes = vec![0u8; fw_cmd_sz];
        if fw_cmd_ptr != 0 && fw_cmd_sz > 0 {
            current_userspace!().read_bytes(fw_cmd_ptr, &mut fw_cmd_bytes)?;
        }
        let mut static_state = vec![0u8; static_sz];
        if static_ptr != 0 && static_sz > 0 {
            current_userspace!().read_bytes(static_ptr, &mut static_state)?;
        }
        let fw_mem_ctx_addr = self
            .mem_ctxs
            .get(&ctx_handle)
            .map_or(0, |c| c.fw_mem_ctx.fw_addr);

        let created = with_runtime(|rt| {
            let cdm_ccb = ClientCcb::alloc(rt)?;
            let cdm_state = rt.alloc_fw_object(128, false, false, false)?;
            let rf_cmd = if !fw_cmd_bytes.is_empty() {
                let obj = rt.alloc_fw_object(fw_cmd_bytes.len().max(64), false, false, false)?;
                rt.write_fw_bytes(obj.gpu_vaddr, &fw_cmd_bytes)?;
                Some(obj)
            } else {
                None
            };
            let rf_fw = rf_cmd.as_ref().map_or(0, |o| o.fw_addr);
            let fw_cdm_ctx = rt.alloc_fw_object(256, false, false, false)?;
            let mut buf = [0u8; 256];
            populate_common_ctx(
                &mut buf[0..232],
                &cdm_ccb,
                cdm_state.fw_addr,
                priority,
                rf_fw,
                RGXFWIF_DM_CDM,
                fw_mem_ctx_addr,
                max_deadline_ms,
            );
            if !static_state.is_empty() {
                buf[232..232 + static_state.len()].copy_from_slice(&static_state);
            }
            rt.write_fw_bytes(fw_cdm_ctx.gpu_vaddr, &buf)?;
            Ok(ComputeContext {
                ctx_handle,
                fw_cdm_ctx,
                cdm_ccb,
                _cdm_state: cdm_state,
                _rf_cmd: rf_cmd,
                int_job_ref: 1,
            })
        });

        match created {
            Ok(cc) => {
                let h = self.alloc_handle();
                self.compute_ctxs.insert(h, cc);
                write_u64(out_buf, 0, h);
                write_u32(out_buf, 8, PVRSRV_OK);
            }
            Err(_) => {
                write_u32(out_buf, 8, PVRSRV_ERROR_OUT_OF_MEMORY);
            }
        }
        Ok(())
    }

    fn rgx_kick_cdm(&mut self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // PVRSRV_BRIDGE_IN_RGXKICKCDM:
        // hComputeContext (8), pui32ClientUpdateOffset (16), pui32ClientUpdateValue (24),
        // pui8DMCmd (40), phClientUpdateUFOSyncPrimBlock (56),
        // ui32ClientUpdateCount (84), ui32CmdSize (88), ui32ExtJobRef (92)
        // OUT (12 B): eError (0, u32), hUpdateFence (4, u32), ui32IntJobRef (8, u32)
        let h_cc = read_u64(in_buf, 8);
        let p_cmd = read_u64(in_buf, 40) as usize;
        let cnt_upd = (read_u32(in_buf, 84) as usize).min(32);
        let sz_cmd = (read_u32(in_buf, 88) as usize).min(16384);
        let ext_job_ref = read_u32(in_buf, 92);

        let mut cmd = vec![0u8; sz_cmd];
        if p_cmd != 0 && sz_cmd > 0 {
            current_userspace!().read_bytes(p_cmd, &mut cmd)?;
        }
        let updates = self.read_ufo_list(
            read_u64(in_buf, 56) as usize,
            read_u64(in_buf, 16) as usize,
            read_u64(in_buf, 24) as usize,
            cnt_upd,
        )?;

        self.flush_sync_blocks();
        let mapped_ids: Vec<u64> = self
            .compute_ctxs
            .get(&h_cc)
            .and_then(|cc| self.mem_ctxs.get(&cc.ctx_handle))
            .map(|ctx| ctx.mapped_pmrs.clone())
            .unwrap_or_default();
        for &pmr_h in &mapped_ids {
            if let Some(pmr) = self.pmrs.get(&pmr_h) {
                pmr.flush_if_uncached_cpu_mapped();
            }
        }

        let Some(cc) = self.compute_ctxs.get_mut(&h_cc) else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return Ok(());
        };
        let int_ref = cc.int_job_ref;
        cc.int_job_ref = cc.int_job_ref.wrapping_add(1);
        let cdm_fw_ctx = cc.fw_cdm_ctx.fw_addr;

        let res = with_runtime(|rt| {
            if !cmd.is_empty() {
                cc.cdm_ccb
                    .append_cmd(rt, RGXFWIF_CCB_CMD_TYPE_CDM, &cmd, ext_job_ref, int_ref)?;
            }
            if !updates.is_empty() {
                cc.cdm_ccb.append_cmd(
                    rt,
                    RGXFWIF_CCB_CMD_TYPE_UPDATE,
                    &updates,
                    ext_job_ref,
                    int_ref,
                )?;
            }
            let woff = cc.cdm_ccb.commit_woff(rt)?;
            let mut payload = [0u8; 28];
            payload[0..4].copy_from_slice(&cdm_fw_ctx.to_le_bytes());
            payload[4..8].copy_from_slice(&woff.to_le_bytes());
            payload[8..12].copy_from_slice(&CLIENT_CCB_WRAP_MASK.to_le_bytes());
            let (w, r, rtn) =
                rt.submit_kccb_and_wait(RGXFWIF_KCCB_CMD_KICK, RGXFWIF_DM_CDM, &payload, 500)?;
            let cdm_roff = cc.cdm_ccb.wait_drained(rt, woff, 250);
            if KICK_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 12 {
                let st = rt.firmware_status_summary().unwrap_or((0, 0, 0, 0));
                let (f1, fpm) = rt.read_mmu_faults();
                ostd::warn!(
                    "ASTERINAS_POWERVR_KICK type=CDM w={} r={} kccb_w={} kccb_r={} rtn={:#x} st={:?} f1={:#x} fpm={:#x} irq={}",
                    woff,
                    cdm_roff,
                    w,
                    r,
                    rtn,
                    st,
                    f1,
                    fpm,
                    irq_count()
                );
            }
            Ok(())
        });

        self.flush_sync_blocks();
        for &pmr_h in &mapped_ids {
            if let Some(pmr) = self.pmrs.get(&pmr_h)
                && pmr.size <= 256 * 1024
            {
                pmr.flush_if_cpu_mapped();
            }
        }

        write_u32(
            out_buf,
            0,
            if res.is_ok() {
                PVRSRV_OK
            } else {
                PVRSRV_ERROR_OUT_OF_MEMORY
            },
        );
        write_u32(out_buf, 4, u32::MAX);
        write_u32(out_buf, 8, int_ref);
        Ok(())
    }

    fn rgx_tdm_get_shared_memory(&mut self, out_buf: &mut [u8]) -> Result<()> {
        let h = if let Some(h) = self.tdm_shared_pmr {
            h
        } else {
            let pmr = if let Some((cli, _usc)) = get_tq_shaders() {
                let pmr = PvrPmr::alloc(cli.len(), 0)?;
                pmr.write_all_bytes(&cli);
                pmr
            } else {
                PvrPmr::alloc(PAGE_SIZE, 0)?
            };
            let h = self.alloc_handle();
            self.pmrs.insert(h, pmr);
            self.tdm_shared_pmr = Some(h);
            h
        };
        write_u64(out_buf, 0, h);
        write_u32(out_buf, 8, PVRSRV_OK);
        Ok(())
    }

    fn rgx_tdm_create_transfer_context(&mut self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // in (44 B): ui64RobustnessAddress (0, u64), hPrivData (8, u64),
        //            pui8FrameworkCmd (16, u64), i32Priority (24, i32),
        //            ui32ContextFlags (28, u32), ui32FrameworkCmdSize (32, u32),
        //            ui32MaxDeadlineMS (36, u32), ui32PackedCCBSizeU88 (40, u32)
        let ctx_handle = read_u64(in_buf, 8);
        let rf_ptr = read_u64(in_buf, 16) as usize;
        let priority = read_u32(in_buf, 24);
        let rf_size = (read_u32(in_buf, 32) as usize).min(4096);
        let max_ms = read_u32(in_buf, 36);

        let Some(mem_ctx) = self.mem_ctxs.get(&ctx_handle) else {
            write_u32(out_buf, 8, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return Ok(());
        };
        let fw_mem_ctx_addr = mem_ctx.fw_mem_ctx.fw_addr;
        let mut rf_bytes = vec![0u8; rf_size];
        if rf_ptr != 0 && rf_size > 0 {
            current_userspace!().read_bytes(rf_ptr, &mut rf_bytes)?;
        }

        let created = with_runtime(|rt| {
            let tdm_ccb = ClientCcb::alloc(rt)?;
            let tdm_state = rt.alloc_fw_object(256, false, false, false)?;
            let rf_cmd = if !rf_bytes.is_empty() {
                let obj = rt.alloc_fw_object(rf_bytes.len(), false, false, false)?;
                rt.write_fw_bytes(obj.gpu_vaddr, &rf_bytes)?;
                Some(obj)
            } else {
                None
            };
            let rf_fw = rf_cmd.map_or(0, |o| o.fw_addr);
            let fw_tdm_ctx = rt.alloc_fw_object(240, false, false, false)?;
            let mut buf = [0u8; 240];
            populate_common_ctx(
                &mut buf[0..232],
                &tdm_ccb,
                tdm_state.fw_addr,
                priority,
                rf_fw,
                RGXFWIF_DM_TDM,
                fw_mem_ctx_addr,
                max_ms,
            );
            rt.write_fw_bytes(fw_tdm_ctx.gpu_vaddr, &buf)?;
            Ok(TransferContext {
                ctx_handle,
                fw_tdm_ctx,
                tdm_ccb,
                _tdm_state: tdm_state,
                _rf_cmd: rf_cmd,
                int_job_ref: 1,
            })
        });

        match created {
            Ok(tc) => {
                let h = self.alloc_handle();
                self.transfer_ctxs.insert(h, tc);
                write_u64(out_buf, 0, h);
                write_u32(out_buf, 8, PVRSRV_OK);
            }
            Err(_) => {
                write_u32(out_buf, 8, PVRSRV_ERROR_OUT_OF_MEMORY);
            }
        }
        Ok(())
    }

    fn rgx_tdm_submit_transfer2(&mut self, in_buf: &[u8], out_buf: &mut [u8]) -> Result<()> {
        // in (108 B): hTransferContext (8, u64), pui32UpdateSyncOffset (24, u64),
        //             pui32UpdateValue (32, u64), pui8FWCommand (40, u64),
        //             phUpdateUFOSyncPrimBlock (64, u64),
        //             ui32ClientUpdateCount (88, u32), ui32CommandSize (92, u32),
        //             ui32ExternalJobReference (96, u32)
        if in_buf.len() < 108 {
            write_u32(out_buf, 0, PVRSRV_ERROR_INVALID_PARAMS);
            return Ok(());
        }
        let h_tc = read_u64(in_buf, 8);
        let p_cmd = read_u64(in_buf, 40) as usize;
        let cnt_upd = (read_u32(in_buf, 88) as usize).min(32);
        let sz_cmd = (read_u32(in_buf, 92) as usize).min(16384);
        let ext_job_ref = read_u32(in_buf, 96);

        let mut cmd = vec![0u8; sz_cmd];
        if p_cmd != 0 && sz_cmd > 0 {
            current_userspace!().read_bytes(p_cmd, &mut cmd)?;
        }
        let updates = self.read_ufo_list(
            read_u64(in_buf, 64) as usize,
            read_u64(in_buf, 24) as usize,
            read_u64(in_buf, 32) as usize,
            cnt_upd,
        )?;

        drain_all_pending_ccbs();
        self.flush_sync_blocks();
        if let Some(tc) = self.transfer_ctxs.get(&h_tc)
            && let Some(ctx) = self.mem_ctxs.get(&tc.ctx_handle)
        {
            for &pmr_h in &ctx.mapped_pmrs {
                if let Some(pmr) = self.pmrs.get(&pmr_h) {
                    pmr.flush_if_uncached_cpu_mapped();
                }
            }
        }

        let Some(tc) = self.transfer_ctxs.get_mut(&h_tc) else {
            write_u32(out_buf, 0, PVRSRV_ERROR_HANDLE_NOT_FOUND);
            return Ok(());
        };
        let int_ref = tc.int_job_ref;
        tc.int_job_ref = tc.int_job_ref.wrapping_add(1);
        let tdm_fw_ctx = tc.fw_tdm_ctx.fw_addr;
        let tdm_ctl_vaddr = tc.tdm_ccb.ctl.gpu_vaddr;

        let mut tdm_woff = 0u32;
        let mut kccb_ok = false;
        let res = with_runtime(|rt| {
            if !cmd.is_empty() {
                tc.tdm_ccb.append_cmd(
                    rt,
                    RGXFWIF_CCB_CMD_TYPE_TQ_TDM,
                    &cmd,
                    ext_job_ref,
                    int_ref,
                )?;
            }
            if !updates.is_empty() {
                tc.tdm_ccb.append_cmd(
                    rt,
                    RGXFWIF_CCB_CMD_TYPE_UPDATE,
                    &updates,
                    ext_job_ref,
                    int_ref,
                )?;
            }
            tdm_woff = tc.tdm_ccb.commit_woff(rt)?;
            let mut payload = [0u8; 28];
            payload[0..4].copy_from_slice(&tdm_fw_ctx.to_le_bytes());
            payload[4..8].copy_from_slice(&tdm_woff.to_le_bytes());
            payload[8..12].copy_from_slice(&CLIENT_CCB_WRAP_MASK.to_le_bytes());
            let (w, r, rtn) =
                rt.submit_kccb_and_wait(RGXFWIF_KCCB_CMD_KICK, RGXFWIF_DM_TDM, &payload, 250)?;
            kccb_ok = r == w;
            if (!kccb_ok && TIMEOUT_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 12)
                || KICK_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 6
            {
                let st = rt.firmware_status_summary().unwrap_or((0, 0, 0, 0));
                let (f1, fpm) = rt.read_mmu_faults();
                let hwr = rt.hwr_first_record();
                ostd::warn!(
                    "ASTERINAS_POWERVR_KICK type=TDM kccb_ok={} w={} kccb_w={} kccb_r={} rtn={:#x} st={:?} f1={:#x} fpm={:#x} hwr={:#x?}",
                    kccb_ok,
                    tdm_woff,
                    w,
                    r,
                    rtn,
                    st,
                    f1,
                    fpm,
                    hwr
                );
            }
            Ok(())
        });

        if res.is_ok() && kccb_ok {
            let _ = wait_ccb_target_unlocked("TDM", tdm_ctl_vaddr, tdm_woff, 250);
        }

        self.flush_sync_blocks();
        // Invalidate small CPU-mapped PMRs (e.g. glReadPixels staging buffers)
        // after TDM completes without re-flushing multi-MB display textures.
        if let Some(tc) = self.transfer_ctxs.get(&h_tc)
            && let Some(ctx) = self.mem_ctxs.get(&tc.ctx_handle)
        {
            for &pmr_h in &ctx.mapped_pmrs {
                if let Some(pmr) = self.pmrs.get(&pmr_h)
                    && pmr.size <= 256 * 1024
                {
                    pmr.flush_if_cpu_mapped();
                }
            }
        }

        write_u32(
            out_buf,
            0,
            if res.is_ok() {
                PVRSRV_OK
            } else {
                PVRSRV_ERROR_OUT_OF_MEMORY
            },
        );
        write_u32(out_buf, 4, u32::MAX);
        Ok(())
    }

    fn read_ufo_list(
        &self,
        blocks_ptr: usize,
        offsets_ptr: usize,
        values_ptr: usize,
        count: usize,
    ) -> Result<Vec<u8>> {
        if count == 0 || blocks_ptr == 0 || offsets_ptr == 0 || values_ptr == 0 {
            return Ok(Vec::new());
        }
        let mut blocks_raw = vec![0u8; count * 8];
        let mut offsets_raw = vec![0u8; count * 4];
        let mut values_raw = vec![0u8; count * 4];
        current_userspace!().read_bytes(blocks_ptr, &mut blocks_raw)?;
        current_userspace!().read_bytes(offsets_ptr, &mut offsets_raw)?;
        current_userspace!().read_bytes(values_ptr, &mut values_raw)?;

        // Each RGXFWIF_UFO is 8 bytes: { puiAddrInUFOAddressSpace: u32, ui32Value: u32 }
        let mut out = Vec::with_capacity(count * 8);
        for i in 0..count {
            let blk_h = u64::from_le_bytes(blocks_raw[i * 8..i * 8 + 8].try_into().unwrap());
            let off = u32::from_le_bytes(offsets_raw[i * 4..i * 4 + 4].try_into().unwrap());
            let val = u32::from_le_bytes(values_raw[i * 4..i * 4 + 4].try_into().unwrap());
            if let Some(sb) = self.sync_blocks.get(&blk_h) {
                let fw_addr = sb.fw_obj.fw_addr.wrapping_add(off);
                out.extend_from_slice(&fw_addr.to_le_bytes());
                out.extend_from_slice(&val.to_le_bytes());
            }
        }
        Ok(out)
    }
}

#[allow(clippy::too_many_arguments)]
fn populate_common_ctx(
    dst: &mut [u8],
    ccb: &ClientCcb,
    ctx_state_fw: u32,
    priority: u32,
    rf_cmd_fw: u32,
    dm: u32,
    fw_mem_ctx_fw: u32,
    max_deadline_ms: u32,
) {
    // Verified Volcanic offsets in RGXFWIF_FWCOMMONCONTEXT (232 B):
    // .psCCBCtl = 0 (4), .psCCB = 4 (4), .sCCBMetaDMAAddr = 8 (16: dev_va:u64, fw_addr:u32),
    // .psContextState = 24 (4), .i32Priority = 32 (4), .psRFCmd = 40 (4),
    // .eDM = 60 (4), .ui32MaxDeadlineMS = 88 (4), .psFWMemContext = 120 (4)
    dst[0..4].copy_from_slice(&ccb.ctl.fw_addr.to_le_bytes());
    dst[4..8].copy_from_slice(&ccb.buf.fw_addr.to_le_bytes());
    dst[8..16].copy_from_slice(&(ccb.buf.gpu_vaddr as u64).to_le_bytes());
    dst[16..20].copy_from_slice(&ccb.buf.fw_addr.to_le_bytes());
    dst[24..28].copy_from_slice(&ctx_state_fw.to_le_bytes());
    dst[32..36].copy_from_slice(&priority.to_le_bytes());
    dst[40..44].copy_from_slice(&rf_cmd_fw.to_le_bytes());
    dst[60..64].copy_from_slice(&dm.to_le_bytes());
    dst[88..92].copy_from_slice(&max_deadline_ms.to_le_bytes());
    dst[120..124].copy_from_slice(&fw_mem_ctx_fw.to_le_bytes());
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    buf.get(off..off + 4)
        .and_then(|s| s.try_into().ok())
        .map_or(0, u32::from_le_bytes)
}

fn read_u64(buf: &[u8], off: usize) -> u64 {
    buf.get(off..off + 8)
        .and_then(|s| s.try_into().ok())
        .map_or(0, u64::from_le_bytes)
}

fn write_u32(buf: &mut [u8], off: usize, val: u32) {
    if let Some(dst) = buf.get_mut(off..off + 4) {
        dst.copy_from_slice(&val.to_le_bytes());
    }
}

fn write_u64(buf: &mut [u8], off: usize, val: u64) {
    if let Some(dst) = buf.get_mut(off..off + 8) {
        dst.copy_from_slice(&val.to_le_bytes());
    }
}

#[derive(Debug)]
struct PvrPmrMapHandle(Arc<PvrPmr>);

impl MappedObject for PvrPmrMapHandle {
    fn dup_at_offset(&self, _offset: usize) -> Box<dyn MappedObject> {
        Box::new(Self(Arc::clone(&self.0)))
    }
}

/// Zero-copy DMA-BUF file descriptor wrapping an exported PowerVR [`PvrPmr`].
///
/// Exported via `BRIDGE_DMABUF (11, 1) PhysmemExportDmaBuf`, passed across
/// Wayland sockets via `SCM_RIGHTS`, and imported zero-copy by Weston via
/// `BRIDGE_DMABUF (11, 0) PhysmemImportDmaBuf`.
pub(super) struct PvrPmrDmaBufFile {
    common: FileCommon,
    pmr: Arc<PvrPmr>,
}

impl PvrPmrDmaBufFile {
    pub(super) fn new(pmr: Arc<PvrPmr>) -> Arc<Self> {
        Arc::new(Self {
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "dmabuf:[powervr-pmr]".to_string()),
                AccessMode::O_RDWR,
                StatusFlags::empty(),
            ),
            pmr,
        })
    }

    pub(super) fn pmr(&self) -> Arc<PvrPmr> {
        Arc::clone(&self.pmr)
    }
}

impl fmt::Debug for PvrPmrDmaBufFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PvrPmrDmaBufFile")
            .field("size", &self.pmr.size)
            .finish()
    }
}

impl Mappable for PvrPmrDmaBufFile {
    fn map(&self, offset: usize, mut handle: MapHandle) -> Result<Box<dyn MappedObject>> {
        let start_page = offset / PAGE_SIZE;
        self.pmr.map_into_userspace(start_page, &mut handle);
        if !self.pmr.is_mapped_uncached_alias() {
            self.pmr.flush_cache();
        }
        Ok(Box::new(PvrPmrMapHandle(Arc::clone(&self.pmr))))
    }
}

impl Pollable for PvrPmrDmaBufFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileLike for PvrPmrDmaBufFile {
    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn mappable(&self, _request: FileMmapRequest) -> Result<MappableObject<'_>> {
        Ok(MappableObject::Device(self))
    }

    fn seek(&self, seek_from: SeekFrom) -> Result<usize> {
        match seek_from {
            SeekFrom::Start(0) | SeekFrom::Current(0) => Ok(0),
            SeekFrom::End(0) => Ok(self.pmr.size),
            _ => Err(errno!(EINVAL, "unsupported dma-buf seek")),
        }
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        if raw_ioctl.cmd() == DMA_BUF_IOCTL_SYNC {
            drain_all_pending_ccbs();
            self.pmr.flush_cache();
            return Ok(0);
        }
        Err(errno!(ENOTTY))
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _fd_flags: FdFlags) -> Box<dyn fmt::Display> {
        struct Info(usize);
        impl fmt::Display for Info {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                writeln!(f, "size:\t{}", self.0)?;
                writeln!(f, "exp_name:\tpowervr-pmr-dmabuf")
            }
        }
        Box::new(Info(self.pmr.size))
    }
}

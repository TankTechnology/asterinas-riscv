// SPDX-License-Identifier: MPL-2.0

//! Opt-in, reversible PowerVR ID read after an exact Megrez CRG gate.

use core::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    time::Duration,
};

use device_id::{DeviceId, MinorId};
use ostd::{
    arch::{
        boot::DEVICE_TREE,
        irq::{IRQ_CHIP, InterruptSourceInFdt, MappedIrqLine},
    },
    io::IoMem,
    irq::IrqLine,
    mm::VmIoOnce,
    sync::{Mutex, WaitQueue},
};
use spin::Once;

use super::{
    catalogue::{
        clear_selected_catalogue, install_selected_catalogue, selected_catalogue_state,
        validate_selected_catalogue, CatalogueIo,
    },
    dma::{FwObject, GpuDmaAllocation, GpuFirmwareStage, FIRMWARE_STATUS_SIZE},
    inspect_gpu_crg_dt, print_gpu_crg_snapshot,
    start::{
        prepare_selected_meta, release_selected_meta, wait_selected_firmware, FirmwareStartIo,
        StartIo,
    },
    CrgSnapshot, CRG_BASE, CRG_GATE_BIT, GPU_ACLK_OFFSET, GPU_CFG_OFFSET, GPU_GRAY_OFFSET,
    GPU_REG_SIZE, GPU_REG_START, GPU_RESET_OFFSET,
};
use crate::{
    device::{registry::char, Device, DeviceType, DevtmpfsNodeMeta},
    events::IoEvents,
    fs::{
        file::{PerOpenFileOps, StatusFlags},
        vfs::inode::FileOps,
    },
    prelude::*,
    process::{
        credentials::capabilities::CapSet,
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable},
        UserNamespace,
    },
    security::lsm::hooks as lsm_hooks,
};

const EXPECTED_INITIAL: CrgSnapshot = CrgSnapshot {
    aclk: 0x20,
    cfg: 0,
    gray: 0,
    reset: 0,
};
const EXPECTED_GPU_ID: u64 = 0x001e_0003_0198_0065;
const GPU_ID_OFFSET: usize = 0x20;
// RockOS bf2ec5d5 clk-eic7700.c fixes SPLL0_FOUT1 at 1.6 GHz and uses a
// special divider for GPU_ACLK_CTRL[7:4]: values 0, 1 and 2 all mean /2.
const GPU_ACLK_PARENT_HZ: u32 = 1_600_000_000;
const LEASE_IDLE: u8 = 0;
const LEASE_CLAIMING: u8 = 1;
const LEASE_ACTIVE: u8 = 2;
const LEASE_POISONED: u8 = 3;

const RGX_CR_MTS_SCHEDULE: usize = 0x0b00;
const RGX_CR_META_SP_MSLVIRQSTATUS: usize = 0x0ac8;
const RGXFWIF_KCCB_CMD_MMUCACHE: u32 = 0x2abc_0000 | 102;

static POWER_LEASE: AtomicU8 = AtomicU8::new(LEASE_IDLE);
static CONTROL_MAJOR: Once<char::MajorIdOwner> = Once::new();
static POWERVR_RUNTIME: Mutex<Option<PowerVrRuntime>> = Mutex::new(None);
static TQ_SHADER_BLOB: Mutex<Option<(Vec<u8>, Vec<u8>)>> = Mutex::new(None);

pub(in crate::device::dri) fn get_tq_shaders() -> Option<(Vec<u8>, Vec<u8>)> {
    TQ_SHADER_BLOB.lock().clone()
}

/// Persistent kernel-owned PowerVR AXM-8-256 live firmware runtime.
/// Holds the active CRG power lease and META firmware stage across
/// `/dev/dri/renderD129` client sessions.
const RGX_CR_IRQ_OS0_EVENT_STATUS: usize = 0x0BD0;
const RGX_CR_IRQ_OS0_EVENT_CLEAR: usize = 0x0BE0;
const RGX_CR_META_SP_MSLVIRQSTATUS_TRIGVECT2_EN: u32 = 1 << 2;

static POWERVR_IRQ_WAIT_QUEUE: WaitQueue = WaitQueue::new();
static POWERVR_IRQ_COUNT: AtomicU64 = AtomicU64::new(0);
static POWERVR_IRQ_LINE: Once<Option<MappedIrqLine>> = Once::new();

pub(in crate::device::dri) fn irq_count() -> u64 {
    POWERVR_IRQ_COUNT.load(Ordering::Relaxed)
}

pub(in crate::device::dri) fn wait_for_gpu_event_since(since_seq: u64, timeout: Duration) {
    let _ = POWERVR_IRQ_WAIT_QUEUE.wait_until_or_timeout(
        || {
            if POWERVR_IRQ_COUNT.load(Ordering::Acquire) != since_seq {
                Some(())
            } else {
                None
            }
        },
        &timeout,
    );
}

fn gpu_interrupt_source_from_fdt() -> Option<InterruptSourceInFdt> {
    let tree = DEVICE_TREE.get()?;
    let gpu = tree.find_compatible(&["img,gpu"])?;
    let intr = gpu.property("interrupts")?;
    if intr.value.len() < 4 {
        return None;
    }
    let pin = u32::from_be_bytes(intr.value[0..4].try_into().ok()?);
    let parent = gpu
        .property("interrupt-parent")
        .or_else(|| tree.find_node("/soc").and_then(|n| n.property("interrupt-parent")))
        .or_else(|| tree.find_node("/").and_then(|n| n.property("interrupt-parent")))?;
    if parent.value.len() < 4 {
        return None;
    }
    let parent_phandle = u32::from_be_bytes(parent.value[0..4].try_into().ok()?);
    Some(InterruptSourceInFdt {
        interrupt_parent: parent_phandle,
        arguments: [pin],
    })
}

fn ensure_powervr_irq_registered() {
    POWERVR_IRQ_LINE.call_once(|| {
        let source = gpu_interrupt_source_from_fdt()?;
        let irq_chip = IRQ_CHIP.get()?;
        let irq_line = IrqLine::alloc().ok()?;
        let owner = hardware_power_io().ok()?;
        let gpu_regs = owner.lock().gpu.clone();
        let mut mapped = irq_chip.map_fdt_pin_to(source, irq_line).ok()?;
        mapped.on_active(move |_| {
            let os0 = gpu_regs.read_once::<u32>(RGX_CR_IRQ_OS0_EVENT_STATUS).unwrap_or(0);
            if os0 != 0 {
                let _ = gpu_regs.write_once(RGX_CR_IRQ_OS0_EVENT_CLEAR, &os0);
                let _ = gpu_regs.read_once::<u32>(RGX_CR_IRQ_OS0_EVENT_STATUS);
            }
            let mslv = gpu_regs
                .read_once::<u32>(RGX_CR_META_SP_MSLVIRQSTATUS)
                .unwrap_or(0);
            if (mslv & RGX_CR_META_SP_MSLVIRQSTATUS_TRIGVECT2_EN) != 0 {
                let cleared = mslv & !RGX_CR_META_SP_MSLVIRQSTATUS_TRIGVECT2_EN;
                let _ = gpu_regs.write_once(RGX_CR_META_SP_MSLVIRQSTATUS, &cleared);
                let _ = gpu_regs.read_once::<u32>(RGX_CR_META_SP_MSLVIRQSTATUS);
            }
            POWERVR_IRQ_COUNT.fetch_add(1, Ordering::Release);
            POWERVR_IRQ_WAIT_QUEUE.wake_all();
        });
        ostd::info!(
            "ASTERINAS_POWERVR_IRQ status=registered parent={:#x} pin={}",
            source.interrupt_parent,
            source.arguments[0]
        );
        Some(mapped)
    });
}

pub(in crate::device::dri) struct PowerVrRuntime {
    initial: CrgSnapshot,
    stage: GpuFirmwareStage,
    next_freelist_id: u32,
}

impl PowerVrRuntime {
    pub(in crate::device::dri) fn alloc_fw_object(
        &mut self,
        bytes: usize,
        firmware_cached: bool,
        gpu_cached: bool,
        gpu_read_only: bool,
    ) -> Result<FwObject, &'static str> {
        let obj = self
            .stage
            .alloc_fw_object(bytes, firmware_cached, gpu_cached, gpu_read_only)?;
        self.invalidate_mmu_cache(0)?;
        Ok(obj)
    }

    pub(in crate::device::dri) fn map_fw_external_pages(
        &mut self,
        paddrs: &[usize],
        firmware_cached: bool,
        gpu_cached: bool,
        gpu_read_only: bool,
    ) -> Result<FwObject, &'static str> {
        let obj = self
            .stage
            .map_fw_external_pages(paddrs, firmware_cached, gpu_cached, gpu_read_only)?;
        self.invalidate_mmu_cache(0)?;
        Ok(obj)
    }

    pub(in crate::device::dri) fn write_fw_bytes(
        &self,
        gpu_vaddr: usize,
        src: &[u8],
    ) -> Result<(), &'static str> {
        self.stage.write_fw_bytes(gpu_vaddr, src)
    }

    pub(in crate::device::dri) fn read_fw_bytes(
        &self,
        gpu_vaddr: usize,
        dst: &mut [u8],
    ) -> Result<(), &'static str> {
        self.stage.read_fw_bytes(gpu_vaddr, dst)
    }

    pub(in crate::device::dri) fn next_freelist_id(&mut self) -> u32 {
        self.next_freelist_id = self.next_freelist_id.wrapping_add(1);
        self.next_freelist_id
    }

    pub(in crate::device::dri) fn ring_mts_doorbell(&self) -> Result<(), &'static str> {
        let owner = hardware_power_io()?;
        let io = owner.lock();
        // Volcanic rgxfwutils.c:__MTSScheduleWrite always writes RGXFWIF_DM_GP (0)
        // for every KCCB kick and reads back to fence the AXI write.
        io.gpu
            .write_once(RGX_CR_MTS_SCHEDULE, &0u32)
            .map_err(|_| "gpu_mts_doorbell_failed")?;
        let _ = io.gpu.read_once::<u32>(RGX_CR_MTS_SCHEDULE);
        Ok(())
    }

    pub(in crate::device::dri) fn submit_kccb_and_wait(
        &mut self,
        cmd_type: u32,
        _dm: u32,
        payload: &[u8],
        timeout_ms: u64,
    ) -> Result<(u32, u32, u32), &'static str> {
        let (slot, new_write_off) = self.stage.submit_kccb_cmd(cmd_type, 0, payload)?;
        self.ring_mts_doorbell()?;
        let start = aster_time::read_monotonic_time();
        let deadline = start
            .checked_add(Duration::from_millis(timeout_ms))
            .ok_or("gpu_kccb_deadline_overflow")?;
        let spin_until = start.checked_add(Duration::from_micros(250)).unwrap_or(deadline);
        let mut last = (new_write_off, 0u32, 0u32);
        loop {
            let irq_seq = POWERVR_IRQ_COUNT.load(Ordering::Acquire);
            last = self.stage.read_kccb_progress(slot)?;
            if last.1 == new_write_off || (last.2 & 1) != 0 {
                return Ok(last);
            }
            let now = aster_time::read_monotonic_time();
            if now >= deadline {
                break;
            }
            if now < spin_until {
                spin_loop();
            } else {
                wait_for_gpu_event_since(irq_seq, Duration::from_millis(1));
            }
        }
        Ok(last)
    }

    pub(in crate::device::dri) fn invalidate_mmu_cache(
        &mut self,
        _fw_mem_ctx_addr: u32,
    ) -> Result<(), &'static str> {
        // Volcanic RGXFWIF_MMUCACHEDATA:
        // +0 ui32CacheFlags = PT(1) | PD(2) | PC(4) | CTX_ALL(0x800) = 0x807
        // +4 sMMUCacheSync = 0 (NULL; MUST NOT pass fw_mem_ctx_addr or META
        //    overwrites RGXFWIF_FWMEMCONTEXT.sPCDevPAddr with 0!)
        // +8 ui32MMUCacheSyncUpdateValue = 0
        let mut payload = [0u8; 12];
        payload[0..4].copy_from_slice(&0x0000_0807u32.to_le_bytes());
        let _ = self.submit_kccb_and_wait(RGXFWIF_KCCB_CMD_MMUCACHE, 0, &payload, 50)?;
        Ok(())
    }

    pub(in crate::device::dri) fn read_mmu_faults(&self) -> (u64, u64) {
        let Ok(owner) = hardware_power_io() else {
            return (0, 0);
        };
        let io = owner.lock();
        let f1 = io.gpu.read_once::<u64>(0xE150).unwrap_or(0);
        let fpm = io.gpu.read_once::<u64>(0xE130).unwrap_or(0);
        (f1, fpm)
    }

    pub(in crate::device::dri) fn firmware_status_summary(&self) -> Result<(u32, u32, u32, u32), &'static str> {
        Ok(self.stage.firmware_status()?.fault_summary())
    }

    pub(in crate::device::dri) fn hwr_first_record(&self) -> [u32; 8] {
        self.stage.read_hwr_first_record()
    }
}

pub(in crate::device::dri) fn is_runtime_active() -> bool {
    POWERVR_RUNTIME.lock().is_some()
}

pub(in crate::device::dri) fn with_runtime<R, F>(f: F) -> Result<R, &'static str>
where
    F: FnOnce(&mut PowerVrRuntime) -> Result<R, &'static str>,
{
    let mut guard = POWERVR_RUNTIME.lock();
    let rt = guard.as_mut().ok_or("powervr_runtime_not_started")?;
    f(rt)
}

trait PowerIo {
    fn snapshot(&mut self) -> Result<CrgSnapshot, &'static str>;
    fn write_clock(&mut self, index: usize, value: u32) -> Result<(), &'static str>;
    fn write_reset(&mut self, value: u32) -> Result<(), &'static str>;
    fn delay_reset_pulse(&mut self) -> Result<(), &'static str>;
    fn read_gpu_id(&mut self) -> Result<u64, &'static str>;
}

fn gpu_core_clock_hz(aclk: u32) -> Result<u32, &'static str> {
    if aclk & CRG_GATE_BIT == 0 {
        return Err("gpu_clock_gated");
    }
    let encoded_divider = (aclk >> 4) & 0xf;
    let divider = encoded_divider.max(2);
    Ok(GPU_ACLK_PARENT_HZ / divider)
}

fn selected_powered_core_clock_hz(snapshot: CrgSnapshot) -> Result<u32, &'static str> {
    if snapshot.aclk & !(CRG_GATE_BIT | 0xf0) != 0
        || snapshot.cfg != CRG_GATE_BIT
        || snapshot.gray != CRG_GATE_BIT
        || snapshot.reset != 0x1f
    {
        return Err("gpu_power_state_drift");
    }
    gpu_core_clock_hz(snapshot.aclk)
}

fn write_clock_checked(
    io: &mut impl PowerIo,
    index: usize,
    value: u32,
) -> Result<(), &'static str> {
    io.write_clock(index, value)?;
    let observed = io.snapshot()?;
    let actual = match index {
        0 => observed.aclk,
        1 => observed.cfg,
        2 => observed.gray,
        _ => return Err("invalid_clock_index"),
    };
    if actual != value {
        return Err("clock_readback_mismatch");
    }
    Ok(())
}

fn write_reset_checked(io: &mut impl PowerIo, value: u32) -> Result<(), &'static str> {
    io.write_reset(value)?;
    if io.snapshot()?.reset != value {
        return Err("reset_readback_mismatch");
    }
    Ok(())
}

fn restore_crg(io: &mut impl PowerIo, initial: CrgSnapshot) -> Result<CrgSnapshot, &'static str> {
    // Assert reset before gating clocks, matching the RockOS device deinit.
    // Attempt all writes even if one fails so a partial restore is visible.
    let mut restored = write_reset_checked(io, initial.reset).is_ok();
    for (index, value) in [(2, initial.gray), (1, initial.cfg), (0, initial.aclk)] {
        restored &= write_clock_checked(io, index, value).is_ok();
    }
    let observed = io.snapshot()?;
    if !restored || observed != initial {
        return Err("crg_restore_failed");
    }
    Ok(observed)
}

fn start_power_session(io: &mut impl PowerIo) -> Result<CrgSnapshot, &'static str> {
    let initial = io.snapshot()?;
    if initial != EXPECTED_INITIAL {
        return Err("unexpected_initial_crg");
    }

    let attempt = (|| {
        for (index, value) in [
            initial.aclk | CRG_GATE_BIT,
            initial.cfg | CRG_GATE_BIT,
            initial.gray | CRG_GATE_BIT,
        ]
        .into_iter()
        .enumerate()
        {
            write_clock_checked(io, index, value)?;
        }
        let mut reset = initial.reset;
        for mask in [1, 2, 4, 8, 16] {
            io.delay_reset_pulse()?;
            reset |= mask;
            write_reset_checked(io, reset)?;
        }
        if io.snapshot()?
            != (CrgSnapshot {
                aclk: initial.aclk | CRG_GATE_BIT,
                cfg: initial.cfg | CRG_GATE_BIT,
                gray: initial.gray | CRG_GATE_BIT,
                reset: 0x1f,
            })
        {
            return Err("powered_crg_readback_mismatch");
        }
        let id = io.read_gpu_id()?;
        if id != EXPECTED_GPU_ID {
            return Err("unexpected_gpu_id");
        }
        Ok(())
    })();

    if let Err(reason) = attempt {
        restore_crg(io, initial)?;
        return Err(reason);
    }
    Ok(initial)
}

#[must_use]
struct PowerSession<'a, I: PowerIo> {
    io: &'a mut I,
    initial: CrgSnapshot,
    restored: bool,
}

impl<'a, I: PowerIo> PowerSession<'a, I> {
    fn start(io: &'a mut I) -> Result<Self, &'static str> {
        let initial = start_power_session(io)?;
        Ok(Self {
            io,
            initial,
            restored: false,
        })
    }

    fn restore(mut self) -> Result<(), &'static str> {
        restore_crg(self.io, self.initial)?;
        self.restored = true;
        Ok(())
    }
}

impl<I: PowerIo> Drop for PowerSession<'_, I> {
    fn drop(&mut self) {
        if !self.restored {
            if let Err(reason) = restore_crg(self.io, self.initial) {
                aster_logger::println!(
                    "ASTERINAS_GPU_POWERED_ID status=restore_failed reason={}",
                    reason
                );
            }
        }
    }
}

fn run_powered_id(io: &mut impl PowerIo) -> Result<u64, &'static str> {
    PowerSession::start(io)?.restore()?;
    Ok(EXPECTED_GPU_ID)
}

fn claim_power(io: &mut impl PowerIo, lease: &AtomicU8) -> Result<CrgSnapshot, &'static str> {
    lease
        .compare_exchange(
            LEASE_IDLE,
            LEASE_CLAIMING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .map_err(|_| "gpu_control_busy")?;
    match start_power_session(io) {
        Ok(initial) => {
            lease.store(LEASE_ACTIVE, Ordering::Release);
            Ok(initial)
        }
        Err(reason) => {
            let next = if reason == "crg_restore_failed" {
                LEASE_POISONED
            } else {
                LEASE_IDLE
            };
            lease.store(next, Ordering::Release);
            Err(reason)
        }
    }
}

fn release_power(
    io: &mut impl PowerIo,
    lease: &AtomicU8,
    initial: CrgSnapshot,
) -> Result<CrgSnapshot, &'static str> {
    let result = restore_crg(io, initial);
    lease.store(
        if result.is_ok() {
            LEASE_IDLE
        } else {
            LEASE_POISONED
        },
        Ordering::Release,
    );
    result
}

fn close_power_session(
    io: &mut (impl PowerIo + CatalogueIo),
    lease: &AtomicU8,
    initial: CrgSnapshot,
    catalogue_touched: bool,
    firmware_may_run: bool,
) -> Result<CrgSnapshot, &'static str> {
    if firmware_may_run {
        // Once META has been released, changing its live page tables could
        // race a DMA read. RockOS deinitialization asserts CRG reset before
        // gating clocks. Do not access GPU MMIO after that reset; a failed
        // restore poisons the lease so its allocations remain owned.
        return release_power(io, lease, initial);
    }

    // The processor was held in reset throughout a preflight session, so
    // the catalogue can be cleared while register access is still enabled.
    let catalogue_cleared = !catalogue_touched || clear_selected_catalogue(io).is_ok();
    let restored = release_power(io, lease, initial);
    if !catalogue_cleared {
        lease.store(LEASE_POISONED, Ordering::Release);
        return Err("gpu_catalogue_clear_failed");
    }
    restored
}

struct HardwarePowerIo {
    clocks: IoMem,
    reset: IoMem,
    gpu: IoMem,
}

// The IoMem allocator does not recycle acquired ranges. Keep the CRG and GPU
// mappings together so a later selected GPU session can reuse this owner.
static HARDWARE_POWER_IO: Once<Result<Mutex<HardwarePowerIo>, &'static str>> = Once::new();

impl HardwarePowerIo {
    fn new() -> Result<Self, &'static str> {
        Ok(Self {
            clocks: IoMem::acquire(CRG_BASE + GPU_ACLK_OFFSET..CRG_BASE + GPU_GRAY_OFFSET + 4)
                .map_err(|_| "clock_registers_unavailable")?,
            reset: IoMem::acquire(CRG_BASE + GPU_RESET_OFFSET..CRG_BASE + GPU_RESET_OFFSET + 4)
                .map_err(|_| "reset_register_unavailable")?,
            gpu: IoMem::acquire(GPU_REG_START..GPU_REG_START + GPU_REG_SIZE)
                .map_err(|_| "gpu_registers_unavailable")?,
        })
    }
}

fn hardware_power_io() -> Result<&'static Mutex<HardwarePowerIo>, &'static str> {
    HARDWARE_POWER_IO
        .call_once(|| HardwarePowerIo::new().map(Mutex::new))
        .as_ref()
        .map_err(|reason| *reason)
}

fn check_control_access() -> Result<()> {
    let thread = current_thread!();
    let posix_thread = thread.as_posix_thread().unwrap();
    let initial_user_ns = UserNamespace::get_init_singleton();
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        initial_user_ns.as_ref(),
        posix_thread,
        CapSet::SYS_RAWIO,
    ))
}

#[derive(Debug)]
struct PowerControlDevice {
    id: DeviceId,
}

impl Device for PowerControlDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::new("powervr-control").ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        check_control_access()?;
        let owner =
            hardware_power_io().map_err(|_reason| Error::new(Errno::ENODEV))?;
        let mut io = owner.lock();
        let initial = claim_power(&mut *io, &POWER_LEASE).map_err(|reason| {
            Error::new(if reason == "gpu_control_busy" {
                Errno::EBUSY
            } else {
                Errno::EIO
            })
        })?;
        aster_logger::println!(
            "ASTERINAS_POWERVR_OWNER session=opened bvnc=30.3.408.101 gates={:#05b} deasserted={:#07b}",
            0b111,
            0b11111,
        );
        drop(io);
        let mut file = PowerControlFile {
            initial,
            dma: None,
            staging: None,
            catalogue_touched: AtomicBool::new(false),
            meta_release_attempted: AtomicBool::new(false),
            promoted: AtomicBool::new(false),
        };
        if ostd::boot::boot_info()
            .kernel_cmdline
            .split_whitespace()
            .any(|word| word == "asterinas.powervr_dma_probe=1")
        {
            let dma = GpuDmaAllocation::new(1)
                .map_err(|reason| Error::new(Errno::EIO))?;
            dma.cpu_probe()
                .map_err(|reason| Error::new(Errno::EIO))?;
            aster_logger::println!(
                "ASTERINAS_POWERVR_DMA status=cpu_alias_ready paddr={:#x} daddr={:#x} alias={:#x?} pages=1 gpu_visibility=unverified",
                dma.paddr(),
                dma.daddr(),
                dma.uncached_alias_paddr(),
            );
            file.dma = Some(dma);
        }
        if ostd::boot::boot_info()
            .kernel_cmdline
            .split_whitespace()
            .any(|word| word == "asterinas.powervr_dma_stage=1")
        {
            file.staging = Some(Mutex::new(GpuFirmwareStage::default()));
            aster_logger::println!(
                "ASTERINAS_POWERVR_DMA_STAGE status=enabled gpu_visibility=unverified"
            );
        }
        Ok(Box::new(file))
    }
}

struct PowerControlFile {
    initial: CrgSnapshot,
    dma: Option<GpuDmaAllocation>,
    staging: Option<Mutex<GpuFirmwareStage>>,
    catalogue_touched: AtomicBool,
    // Set immediately before the first write that may release META. Until
    // then the live-catalogue cleanup path remains safe for preflight.
    meta_release_attempted: AtomicBool,
    // Set when ownership of the live firmware session is transferred to
    // `POWERVR_RUNTIME` via `PVRK`, so Drop does not reset CRG.
    promoted: AtomicBool,
}

fn is_release_command(command: &[u8]) -> bool {
    command == b"PVRR"
}

struct FirmwareWait<'a> {
    staging: &'a mut GpuFirmwareStage,
}

impl FirmwareStartIo for FirmwareWait<'_> {
    fn monotonic_time(&mut self) -> Duration {
        aster_time::read_monotonic_time()
    }

    fn observe_start(&mut self) -> Result<bool, &'static str> {
        self.staging.firmware_status()?.startup_observed()
    }

    fn wait_interval(&mut self) -> Result<(), &'static str> {
        let deadline = aster_time::read_monotonic_time()
            .checked_add(Duration::from_millis(1))
            .ok_or("gpu_firmware_wait_deadline_overflow")?;
        let mut spins = 0usize;
        while aster_time::read_monotonic_time() < deadline {
            spin_loop();
            spins = spins.saturating_add(1);
            if spins >= 1_000_000 {
                return Err("gpu_firmware_wait_clock_stalled");
            }
        }
        Ok(())
    }
}

impl Drop for PowerControlFile {
    fn drop(&mut self) {
        if self.promoted.load(Ordering::Acquire) {
            aster_logger::println!(
                "ASTERINAS_POWERVR_OWNER session=promoted_persistent crg_restored=0"
            );
            return;
        }
        let Ok(owner) = hardware_power_io() else {
            POWER_LEASE.store(LEASE_POISONED, Ordering::Release);
            core::mem::forget((self.dma.take(), self.staging.take()));
            aster_logger::println!(
                "ASTERINAS_POWERVR_OWNER session=close_failed reason=owner_unavailable"
            );
            return;
        };
        let mut io = owner.lock();
        let restored = close_power_session(
            &mut *io,
            &POWER_LEASE,
            self.initial,
            self.catalogue_touched.load(Ordering::Acquire),
            self.meta_release_attempted.load(Ordering::Acquire),
        );
        drop(io);
        if restored.is_err() {
            // A failed CRG restore or catalogue clear must not free memory
            // that could still be referenced by the GPU.
            core::mem::forget((self.dma.take(), self.staging.take()));
        }
        match restored {
            Ok(observed) => aster_logger::println!(
                "ASTERINAS_POWERVR_OWNER session=closed crg_restored=1 aclk={:#010x} cfg={:#010x} gray={:#010x} reset={:#010x}",
                observed.aclk,
                observed.cfg,
                observed.gray,
                observed.reset,
            ),
            Err(reason) => aster_logger::println!(
                "ASTERINAS_POWERVR_OWNER session=close_failed reason={}",
                reason
            ),
        }
    }
}

impl Pollable for PowerControlFile {
    fn poll(&self, _mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        IoEvents::empty()
    }
}

impl PowerControlFile {
    fn release_firmware(&self) -> Result<usize> {
        if !ostd::boot::boot_info()
            .kernel_cmdline
            .split_whitespace()
            .any(|word| word == "asterinas.powervr_release=1")
        {
            return Err(Error::new(Errno::EPERM));
        }
        let Some(staging) = &self.staging else {
            return Err(Error::new(Errno::EOPNOTSUPP));
        };
        let mut staging = staging.lock();
        // Serialize the check with the staging lock so two writers cannot
        // both pass the guard and release META twice.
        if self.meta_release_attempted.load(Ordering::Acquire) {
            return Err(Error::new(Errno::EBUSY));
        }
        let Some(root) = staging.mmu_root_daddr() else {
            return Err(Error::new(Errno::EINVAL));
        };
        staging
            .validate_meta_boot_config()
            .map_err(|reason| Error::new(Errno::EINVAL))?;

        let owner =
            hardware_power_io().map_err(|reason| Error::new(Errno::EIO))?;
        let mut io = owner.lock();
        selected_powered_core_clock_hz(
            io.snapshot()
                .map_err(|reason| Error::new(Errno::EIO))?,
        )
        .map_err(|reason| Error::new(Errno::EIO))?;
        prepare_selected_meta(&mut *io)
            .map_err(|reason| Error::new(Errno::EIO))?;
        if self.catalogue_touched.load(Ordering::Acquire) {
            // The optional MMU preflight may already have installed this
            // session's catalogue. Reuse it after a readback check instead
            // of treating the valid non-zero state as initial-state drift.
        } else {
            let mut catalogue_touched = false;
            let catalogue_result =
                install_selected_catalogue(&mut *io, root, &mut catalogue_touched);
            if catalogue_touched {
                // `install_selected_catalogue` marks this before its first
                // register write. Preserve that fact even when a later
                // readback fails, so Drop clears a partially installed
                // catalogue before freeing the page-table DMA.
                self.catalogue_touched.store(true, Ordering::Release);
            }
            catalogue_result.map_err(|reason| Error::new(Errno::EIO))?;
        }
        validate_selected_catalogue(&mut *io, root)
            .map_err(|reason| Error::new(Errno::EIO))?;
        release_selected_meta(&mut *io, &self.meta_release_attempted)
            .map_err(|reason| Error::new(Errno::EIO))?;
        drop(io);

        wait_selected_firmware(&mut FirmwareWait {
            staging: &mut staging,
        })
        .map_err(|reason| Error::new(Errno::EIO))?;
        let status = staging
            .firmware_status()
            .map_err(|reason| Error::new(Errno::EIO))?;
        let (started, compatibility, ddk_version, ddk_build) = status.startup_summary();
        aster_logger::println!(
            "ASTERINAS_POWERVR_META status=started started={} compatibility={} ddk={}.{} gpu_visibility=observed",
            started,
            compatibility,
            ddk_version,
            ddk_build,
        );
        Ok(4)
    }

    /// Promotes the booted META firmware session into the global persistent
    /// `POWERVR_RUNTIME` so `/dev/dri/renderD129` clients can execute real
    /// GPU workloads after `/dev/powervr-control` is closed.
    fn promote_runtime(&self) -> Result<usize> {
        if !self.meta_release_attempted.load(Ordering::Acquire) {
            self.release_firmware()?;
        }
        let Some(staging) = &self.staging else {
            return Err(Error::new(Errno::EOPNOTSUPP));
        };
        let mut rt_guard = POWERVR_RUNTIME.lock();
        if rt_guard.is_some() {
            return Err(Error::new(Errno::EBUSY));
        }
        let mut staging_guard = staging.lock();
        let live_stage = core::mem::take(&mut *staging_guard);
        *rt_guard = Some(PowerVrRuntime {
            initial: self.initial,
            stage: live_stage,
            next_freelist_id: 0,
        });
        drop(rt_guard);
        ensure_powervr_irq_registered();
        self.promoted.store(true, Ordering::Release);
        aster_logger::println!(
            "ASTERINAS_POWERVR_RUNTIME status=active bvnc=30.3.408.101 render_node=/dev/dri/renderD129"
        );
        Ok(4)
    }

    /// Submits a Volcanic `RGXFWIF_KCCB_CMD_HEALTH_CHECK` command, rings the
    /// hardware MTS doorbell (`RGX_CR_MTS_SCHEDULE = 0x0B00`), and polls
    /// KCCB `read_offset`, return slot, and `RGX_CR_META_SP_MSLVIRQSTATUS`.
    fn ping_firmware(&self) -> Result<usize> {
        let Some(staging) = &self.staging else {
            return Err(Error::new(Errno::EOPNOTSUPP));
        };
        if !self.meta_release_attempted.load(Ordering::Acquire) {
            return Err(Error::new(Errno::EINVAL));
        }
        let mut staging = staging.lock();
        let (slot, new_write_off) = staging
            .submit_kccb_health_check(0x1234_5678)
            .map_err(|_| Error::new(Errno::EIO))?;

        let owner = hardware_power_io().map_err(|_| Error::new(Errno::EIO))?;
        {
            let io = owner.lock();
            io.gpu
                .write_once(RGX_CR_MTS_SCHEDULE, &0u32)
                .map_err(|_| Error::new(Errno::EIO))?;
        }

        let start = aster_time::read_monotonic_time();
        let deadline = start + core::time::Duration::from_millis(200);
        let mut last = (new_write_off, 0u32, 0u32);
        let mut irq_status = 0u32;
        while aster_time::read_monotonic_time() < deadline {
            last = staging
                .read_kccb_progress(slot)
                .map_err(|_| Error::new(Errno::EIO))?;
            irq_status = owner
                .lock()
                .gpu
                .read_once::<u32>(RGX_CR_META_SP_MSLVIRQSTATUS)
                .unwrap_or(0);
            if last.1 == new_write_off || (last.2 & 1) != 0 {
                break;
            }
            core::hint::spin_loop();
        }
        let status = staging
            .firmware_status()
            .map_err(|_| Error::new(Errno::EIO))?;
        let (started, _, _, _) = status.startup_summary();
        aster_logger::println!(
            "ASTERINAS_POWERVR_KCCB_PING slot={} write_off={} read_off={} rtn={:#x} irq_status={:#x} started={}",
            slot,
            last.0,
            last.1,
            last.2,
            irq_status,
            started,
        );
        Ok(4)
    }
}

impl FileOps for PowerControlFile {
    fn read_at(
        &self,
        _offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        check_control_access()?;
        let Some(staging) = &self.staging else {
            return Err(Error::new(Errno::EOPNOTSUPP));
        };
        if writer.avail() < FIRMWARE_STATUS_SIZE {
            return Err(Error::new(Errno::EINVAL));
        }
        let bytes = staging
            .lock()
            .firmware_status()
            .map_err(|reason| Error::new(Errno::EIO))?
            .encode(self.meta_release_attempted.load(Ordering::Acquire));
        writer.write_fallible(&mut VmReader::from(bytes.as_slice()))?;
        Ok(bytes.len())
    }

    fn write_at(
        &self,
        _offset: usize,
        reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let Some(staging) = &self.staging else {
            return Err(Error::new(Errno::EOPNOTSUPP));
        };
        check_control_access()?;
        let len = reader.remain();
        if len == 4 {
            let mut command = [0; 4];
            reader.read_fallible(&mut VmWriter::from(command.as_mut_slice()))?;
            if is_release_command(&command) {
                return self.release_firmware();
            }
            if &command == b"PVRP" {
                return self.ping_firmware();
            }
            if &command == b"PVRK" {
                return self.promote_runtime();
            }
            return Err(Error::new(Errno::EINVAL));
        }
        if len > 8 && len <= 1024 * 1024 {
            let mut magic = [0u8; 4];
            reader.read_fallible(&mut VmWriter::from(magic.as_mut_slice()))?;
            if &magic == b"PVSH" {
                let mut len_bytes = [0u8; 4];
                reader.read_fallible(&mut VmWriter::from(len_bytes.as_mut_slice()))?;
                let payload_len = u32::from_le_bytes(len_bytes) as usize;
                if payload_len < 16 || payload_len != len - 8 {
                    return Err(Error::new(Errno::EINVAL));
                }
                let mut payload = vec![0u8; payload_len];
                reader.read_fallible(&mut VmWriter::from(payload.as_mut_slice()))?;
                // RGX_SHADER_HEADER (rgxtransfer_shader.h):
                // +0 ui32Version, +4 ui32NumFragment, +8 ui32SizeFragment (USC), +12 ui32SizeClientMem (CLI).
                // File layout: [0..cli_sz] = CLI metadata, [cli_sz..cli_sz+usc_sz] = USC shader binary.
                let usc_sz = u32::from_le_bytes(payload[8..12].try_into().unwrap()) as usize;
                let cli_sz = u32::from_le_bytes(payload[12..16].try_into().unwrap()) as usize;
                if cli_sz == 0 || usc_sz == 0 || cli_sz.checked_add(usc_sz) != Some(payload_len) {
                    return Err(Error::new(Errno::EINVAL));
                }
                let cli = payload[..cli_sz].to_vec();
                let usc = payload[cli_sz..].to_vec();
                *TQ_SHADER_BLOB.lock() = Some((cli, usc));
                aster_logger::println!(
                    "ASTERINAS_POWERVR_SHADERS status=loaded cli_bytes={} usc_bytes={}",
                    cli_sz,
                    usc_sz,
                );
                return Ok(len);
            }
            // Fall through for PVR1 segment frames (already consumed first 4 bytes).
            if !(12..=12 + 73_312).contains(&len) {
                return Err(Error::new(Errno::EINVAL));
            }
            let mut frame = vec![0; len];
            frame[..4].copy_from_slice(&magic);
            reader.read_fallible(&mut VmWriter::from(&mut frame[4..]))?;
            let mut staging = staging.lock();
            let staged = staging.stage_frame(&frame).map_err(|reason| {
                Error::new(if reason == "gpu_dma_stage_duplicate_segment" {
                    Errno::EBUSY
                } else if reason.starts_with("gpu_dma_stage_invalid") {
                    Errno::EINVAL
                } else {
                    Errno::EIO
                })
            })?;
            aster_logger::println!(
                "ASTERINAS_POWERVR_DMA_STAGE segment={} bytes={} pages={} daddr={:#x} cpu_readback=ok gpu_visibility=unverified",
                staged.segment,
                staged.bytes,
                staged.pages,
                staged.daddr,
            );
            if let Some(root) = staged.mmu_code_root {
                let clock_hz = {
                    let owner = hardware_power_io()
                        .map_err(|_reason| Error::new(Errno::EIO))?;
                    let mut io = owner.lock();
                    let snapshot = io
                        .snapshot()
                        .map_err(|_reason| Error::new(Errno::EIO))?;
                    selected_powered_core_clock_hz(snapshot)
                        .map_err(|_reason| Error::new(Errno::EIO))?
                };
                staging
                    .set_core_clock_hz(clock_hz)
                    .map_err(|_reason| Error::new(Errno::EIO))?;
                let now_ns = u64::try_from(aster_time::read_monotonic_time().as_nanos())
                    .map_err(|_| Error::new(Errno::EIO))?;
                staging
                    .initialize_gpu_util_ns(now_ns)
                    .map_err(|_reason| Error::new(Errno::EIO))?;
                if ostd::boot::boot_info()
                    .kernel_cmdline
                    .split_whitespace()
                    .any(|word| word == "asterinas.powervr_boot_config_preflight=1")
                {
                    staging
                        .validate_meta_boot_config()
                        .map_err(|_reason| Error::new(Errno::EIO))?;
                }
                aster_logger::println!(
                    "ASTERINAS_POWERVR_MMU status=all_tables_prepared root_daddr={:#x}",
                    root,
                );
            }
            return Ok(len);
        }
        return Err(Error::new(Errno::EINVAL));
    }
}

impl PerOpenFileOps for PowerControlFile {
    fn check_seekable(&self) -> Result<()> {
        return Err(Error::new(Errno::ESPIPE));
    }

    fn is_offset_aware(&self) -> bool {
        false
    }
}

pub(super) fn register_control_on_request(emit_crg_snapshot: bool) -> Result<(), &'static str> {
    inspect_gpu_crg_dt()?;
    let owner = hardware_power_io()?;
    let mut io = owner.lock();
    if emit_crg_snapshot {
        print_gpu_crg_snapshot(io.snapshot()?);
    }
    run_powered_id(&mut *io)?;
    if io.snapshot()? != EXPECTED_INITIAL {
        return Err("crg_restore_failed");
    }
    drop(io);
    let major = char::allocate_major("powervr").map_err(|_| "gpu_major_unavailable")?;
    let id = DeviceId::new(major.get(), MinorId::new(0));
    char::register(Arc::new(PowerControlDevice { id }))
        .map_err(|_| "gpu_control_registration_failed")?;
    CONTROL_MAJOR.call_once(|| major);
    Ok(())
}

impl CatalogueIo for HardwarePowerIo {
    fn read32(&mut self, offset: usize) -> Result<u32, &'static str> {
        self.gpu
            .read_once(offset)
            .map_err(|_| "gpu_catalogue_register_read_failed")
    }

    fn write32(&mut self, offset: usize, value: u32) -> Result<(), &'static str> {
        self.gpu
            .write_once(offset, &value)
            .map_err(|_| "gpu_catalogue_register_write_failed")
    }
}

impl StartIo for HardwarePowerIo {
    fn read32(&mut self, offset: usize) -> Result<u32, &'static str> {
        self.gpu
            .read_once(offset)
            .map_err(|_| "gpu_start_read_failed")
    }

    fn write32(&mut self, offset: usize, value: u32) -> Result<(), &'static str> {
        self.gpu
            .write_once(offset, &value)
            .map_err(|_| "gpu_start_write_failed")
    }

    fn read64(&mut self, offset: usize) -> Result<u64, &'static str> {
        self.gpu
            .read_once(offset)
            .map_err(|_| "gpu_start_read_failed")
    }

    fn write64(&mut self, offset: usize, value: u64) -> Result<(), &'static str> {
        self.gpu
            .write_once(offset, &value)
            .map_err(|_| "gpu_start_write_failed")
    }

    fn delay_meta_cycles(&mut self) -> Result<(), &'static str> {
        // At the selected 800 MHz core clock, the existing 15 us CRG pulse
        // delay comfortably exceeds the vendor's minimum 32 GPU cycles.
        PowerIo::delay_reset_pulse(self)
    }
}

impl PowerIo for HardwarePowerIo {
    fn snapshot(&mut self) -> Result<CrgSnapshot, &'static str> {
        Ok(CrgSnapshot {
            aclk: self.clocks.read_once(0).map_err(|_| "clock_read_failed")?,
            cfg: self
                .clocks
                .read_once(GPU_CFG_OFFSET - GPU_ACLK_OFFSET)
                .map_err(|_| "clock_read_failed")?,
            gray: self
                .clocks
                .read_once(GPU_GRAY_OFFSET - GPU_ACLK_OFFSET)
                .map_err(|_| "clock_read_failed")?,
            reset: self.reset.read_once(0).map_err(|_| "reset_read_failed")?,
        })
    }

    fn write_clock(&mut self, index: usize, value: u32) -> Result<(), &'static str> {
        let offset = match index {
            0..=2 => index * 4,
            _ => return Err("invalid_clock_index"),
        };
        self.clocks
            .write_once(offset, &value)
            .map_err(|_| "clock_write_failed")
    }

    fn write_reset(&mut self, value: u32) -> Result<(), &'static str> {
        self.reset
            .write_once(0, &value)
            .map_err(|_| "reset_write_failed")
    }

    fn delay_reset_pulse(&mut self) -> Result<(), &'static str> {
        let deadline = aster_time::read_monotonic_time()
            .checked_add(Duration::from_micros(15))
            .ok_or("reset_delay_overflow")?;
        while aster_time::read_monotonic_time() < deadline {
            spin_loop();
        }
        Ok(())
    }

    fn read_gpu_id(&mut self) -> Result<u64, &'static str> {
        let id = self
            .gpu
            .read_once::<u64>(GPU_ID_OFFSET)
            .map_err(|_| "gpu_id_read_failed")?;
        aster_logger::println!("ASTERINAS_GPU_POWERED_ID raw={:#018x}", id);
        Ok(id)
    }
}

pub(super) fn probe_on_request(emit_crg_snapshot: bool) {
    if let Err(reason) = inspect_gpu_crg_dt() {
        if emit_crg_snapshot {
            aster_logger::println!("ASTERINAS_GPU_CRG_PROBE status=skipped reason={}", reason);
        }
        aster_logger::println!("ASTERINAS_GPU_POWERED_ID status=skipped reason={}", reason);
        return;
    }
    let mut io = match hardware_power_io() {
        Ok(io) => io.lock(),
        Err(reason) => {
            if emit_crg_snapshot {
                aster_logger::println!("ASTERINAS_GPU_CRG_PROBE status=skipped reason={}", reason);
            }
            aster_logger::println!("ASTERINAS_GPU_POWERED_ID status=skipped reason={}", reason);
            return;
        }
    };
    if emit_crg_snapshot {
        match io.snapshot() {
            Ok(snapshot) => print_gpu_crg_snapshot(snapshot),
            Err(reason) => {
                aster_logger::println!("ASTERINAS_GPU_CRG_PROBE status=skipped reason={}", reason);
                aster_logger::println!("ASTERINAS_GPU_POWERED_ID status=skipped reason={}", reason);
                return;
            }
        }
    }
    aster_logger::println!("ASTERINAS_GPU_POWERED_ID status=starting");
    match run_powered_id(&mut *io) {
        Ok(_) => aster_logger::println!(
            "ASTERINAS_GPU_POWERED_ID status=validated bvnc=30.3.408.101 crg_restored=1 firmware=untouched render=unavailable"
        ),
        Err(reason) => {
            aster_logger::println!("ASTERINAS_GPU_POWERED_ID status=skipped reason={}", reason)
        }
    }
}

#[cfg(ktest)]
mod tests {
    use alloc::{vec, vec::Vec};

    use ostd::prelude::ktest;

    use super::*;

    #[derive(Debug, Eq, PartialEq)]
    enum Action {
        Clock(usize, u32),
        Reset(u32),
        Delay,
        ReadId,
        CatalogueContext(u32),
        CatalogueBase(u32),
    }

    struct FakePowerIo {
        state: CrgSnapshot,
        id: u64,
        actions: Vec<Action>,
        reject_reset: Option<u32>,
        catalogue_context: u32,
        catalogue_base: u32,
    }

    impl FakePowerIo {
        fn new(id: u64) -> Self {
            Self {
                state: CrgSnapshot {
                    aclk: 0x20,
                    cfg: 0,
                    gray: 0,
                    reset: 0,
                },
                id,
                actions: Vec::new(),
                reject_reset: None,
                catalogue_context: 0,
                catalogue_base: 0x1000_0000,
            }
        }
    }

    impl PowerIo for FakePowerIo {
        fn snapshot(&mut self) -> Result<CrgSnapshot, &'static str> {
            Ok(self.state)
        }

        fn write_clock(&mut self, index: usize, value: u32) -> Result<(), &'static str> {
            match index {
                0 => self.state.aclk = value,
                1 => self.state.cfg = value,
                2 => self.state.gray = value,
                _ => return Err("invalid_clock_index"),
            }
            self.actions.push(Action::Clock(index, value));
            Ok(())
        }

        fn write_reset(&mut self, value: u32) -> Result<(), &'static str> {
            if self.reject_reset == Some(value) {
                return Err("reset_write_failed");
            }
            self.state.reset = value;
            self.actions.push(Action::Reset(value));
            Ok(())
        }

        fn delay_reset_pulse(&mut self) -> Result<(), &'static str> {
            self.actions.push(Action::Delay);
            Ok(())
        }

        fn read_gpu_id(&mut self) -> Result<u64, &'static str> {
            self.actions.push(Action::ReadId);
            Ok(self.id)
        }
    }

    impl CatalogueIo for FakePowerIo {
        fn read32(&mut self, offset: usize) -> Result<u32, &'static str> {
            match offset {
                0xe140 => Ok(self.catalogue_context),
                0xe148 => Ok(self.catalogue_base),
                _ => Err("unexpected_gpu_register"),
            }
        }

        fn write32(&mut self, offset: usize, value: u32) -> Result<(), &'static str> {
            match offset {
                0xe140 => {
                    self.catalogue_context = value;
                    self.actions.push(Action::CatalogueContext(value));
                }
                0xe148 => {
                    self.catalogue_base = value;
                    self.actions.push(Action::CatalogueBase(value));
                }
                _ => return Err("unexpected_gpu_register"),
            }
            Ok(())
        }
    }

    #[ktest]
    fn firmware_session_resets_gpu_before_releasing_page_tables() {
        let mut io = FakePowerIo::new(EXPECTED_GPU_ID);
        let lease = AtomicU8::new(LEASE_IDLE);
        let original = claim_power(&mut io, &lease).unwrap();
        io.catalogue_base = 0x1f16a3;
        io.actions.clear();

        assert_eq!(
            close_power_session(&mut io, &lease, original, true, true),
            Ok(EXPECTED_INITIAL)
        );
        assert_eq!(lease.load(Ordering::Acquire), LEASE_IDLE);
        assert_eq!(io.state, EXPECTED_INITIAL);
        assert_eq!(
            io.actions,
            vec![
                Action::Reset(0),
                Action::Clock(2, 0),
                Action::Clock(1, 0),
                Action::Clock(0, 0x20),
            ]
        );
    }

    #[ktest]
    fn failed_firmware_reset_poison_lease_and_retains_catalogue() {
        let mut io = FakePowerIo::new(EXPECTED_GPU_ID);
        let lease = AtomicU8::new(LEASE_IDLE);
        let original = claim_power(&mut io, &lease).unwrap();
        io.catalogue_base = 0x1f16a3;
        io.reject_reset = Some(0);
        io.actions.clear();

        assert_eq!(
            close_power_session(&mut io, &lease, original, true, true),
            Err("crg_restore_failed")
        );
        assert_eq!(lease.load(Ordering::Acquire), LEASE_POISONED);
        assert_eq!(io.catalogue_base, 0x1f16a3);
        assert!(io.actions.iter().all(|action| !matches!(
            action,
            Action::CatalogueContext(_) | Action::CatalogueBase(_)
        )));
    }

    #[ktest]
    fn held_meta_session_clears_catalogue_before_power_restore() {
        let mut io = FakePowerIo::new(EXPECTED_GPU_ID);
        let lease = AtomicU8::new(LEASE_IDLE);
        let original = claim_power(&mut io, &lease).unwrap();
        io.catalogue_base = 0x1f16a3;
        io.actions.clear();

        assert_eq!(
            close_power_session(&mut io, &lease, original, true, false),
            Ok(EXPECTED_INITIAL)
        );
        assert_eq!(io.catalogue_base, 0x1000_0000);
        assert_eq!(
            io.actions,
            vec![
                Action::CatalogueContext(0),
                Action::CatalogueBase(0x1000_0000),
                Action::Reset(0),
                Action::Clock(2, 0),
                Action::Clock(1, 0),
                Action::Clock(0, 0x20),
            ]
        );
    }

    #[ktest]
    fn powered_id_sequence_restores_original_crg() {
        let mut io = FakePowerIo::new(0x001e_0003_0198_0065);
        assert_eq!(run_powered_id(&mut io), Ok(0x001e_0003_0198_0065));
        assert_eq!(io.state.aclk, 0x20);
        assert_eq!(io.state.cfg, 0);
        assert_eq!(io.state.gray, 0);
        assert_eq!(io.state.reset, 0);
        assert_eq!(
            io.actions,
            vec![
                Action::Clock(0, 0x8000_0020),
                Action::Clock(1, 0x8000_0000),
                Action::Clock(2, 0x8000_0000),
                Action::Delay,
                Action::Reset(1),
                Action::Delay,
                Action::Reset(3),
                Action::Delay,
                Action::Reset(7),
                Action::Delay,
                Action::Reset(15),
                Action::Delay,
                Action::Reset(31),
                Action::ReadId,
                Action::Reset(0),
                Action::Clock(2, 0),
                Action::Clock(1, 0),
                Action::Clock(0, 0x20),
            ]
        );
    }

    #[ktest]
    fn gpu_clock_readback_decodes_selected_special_divider() {
        assert_eq!(gpu_core_clock_hz(0x8000_0020), Ok(800_000_000));
        assert_eq!(gpu_core_clock_hz(0x8000_0000), Ok(800_000_000));
        assert_eq!(gpu_core_clock_hz(0x8000_0010), Ok(800_000_000));
        assert_eq!(gpu_core_clock_hz(0x8000_0030), Ok(533_333_333));
        assert_eq!(gpu_core_clock_hz(0x20), Err("gpu_clock_gated"));
    }

    #[ktest]
    fn gpu_clock_handoff_rejects_power_state_drift() {
        let active = CrgSnapshot {
            aclk: 0x8000_0020,
            cfg: CRG_GATE_BIT,
            gray: CRG_GATE_BIT,
            reset: 0x1f,
        };
        assert_eq!(selected_powered_core_clock_hz(active), Ok(800_000_000));
        assert_eq!(
            selected_powered_core_clock_hz(CrgSnapshot { cfg: 0, ..active }),
            Err("gpu_power_state_drift")
        );
        assert_eq!(
            selected_powered_core_clock_hz(CrgSnapshot {
                aclk: active.aclk | 1,
                ..active
            }),
            Err("gpu_power_state_drift")
        );
        assert_eq!(
            selected_powered_core_clock_hz(CrgSnapshot { reset: 0, ..active }),
            Err("gpu_power_state_drift")
        );
    }

    #[ktest]
    fn powered_session_retains_clocks_until_explicit_restore() {
        let mut io = FakePowerIo::new(EXPECTED_GPU_ID);
        let original = start_power_session(&mut io).unwrap();
        assert_eq!(original, EXPECTED_INITIAL);
        assert_eq!(io.state.clock_gates(), 0b111);
        assert_eq!(io.state.deasserted_resets(), 0b11111);

        restore_crg(&mut io, original).unwrap();
        assert_eq!(io.state, EXPECTED_INITIAL);
    }

    #[ktest]
    fn dropping_power_session_restores_original_crg() {
        let mut io = FakePowerIo::new(EXPECTED_GPU_ID);
        {
            let session = PowerSession::start(&mut io).unwrap();
            assert_eq!(session.io.snapshot().unwrap().clock_gates(), 0b111);
        }
        assert_eq!(io.state, EXPECTED_INITIAL);
    }

    #[ktest]
    fn exclusive_power_lease_restores_on_release() {
        let mut io = FakePowerIo::new(EXPECTED_GPU_ID);
        let lease = AtomicU8::new(LEASE_IDLE);
        let original = claim_power(&mut io, &lease).unwrap();
        assert_eq!(lease.load(Ordering::Acquire), LEASE_ACTIVE);
        assert_eq!(claim_power(&mut io, &lease), Err("gpu_control_busy"));
        assert_eq!(io.state.clock_gates(), 0b111);
        assert_eq!(
            release_power(&mut io, &lease, original),
            Ok(EXPECTED_INITIAL)
        );
        assert_eq!(lease.load(Ordering::Acquire), LEASE_IDLE);
        assert_eq!(io.state, EXPECTED_INITIAL);
    }

    #[ktest]
    fn failed_power_lease_releases_or_poisons_ownership() {
        let mut io = FakePowerIo::new(0);
        let lease = AtomicU8::new(LEASE_IDLE);
        assert_eq!(claim_power(&mut io, &lease), Err("unexpected_gpu_id"));
        assert_eq!(lease.load(Ordering::Acquire), LEASE_IDLE);
        assert_eq!(io.state, EXPECTED_INITIAL);

        let mut io = FakePowerIo::new(EXPECTED_GPU_ID);
        io.reject_reset = Some(0);
        let original = claim_power(&mut io, &lease).unwrap();
        assert_eq!(
            release_power(&mut io, &lease, original),
            Err("crg_restore_failed")
        );
        assert_eq!(lease.load(Ordering::Acquire), LEASE_POISONED);
        assert_eq!(claim_power(&mut io, &lease), Err("gpu_control_busy"));
    }

    #[ktest]
    fn powered_id_mismatch_and_initial_drift_cannot_leave_gpu_enabled() {
        let mut io = FakePowerIo::new(0);
        assert_eq!(run_powered_id(&mut io), Err("unexpected_gpu_id"));
        assert_eq!(io.state.aclk, 0x20);
        assert_eq!(io.state.cfg, 0);
        assert_eq!(io.state.gray, 0);
        assert_eq!(io.state.reset, 0);
        assert_eq!(io.actions.last(), Some(&Action::Clock(0, 0x20)));

        let mut io = FakePowerIo::new(0x001e_0003_0198_0065);
        io.state.reset = 1;
        assert_eq!(run_powered_id(&mut io), Err("unexpected_initial_crg"));
        assert!(io.actions.is_empty());
    }

    #[ktest]
    fn powered_id_reset_write_failure_restores_all_registers() {
        let mut io = FakePowerIo::new(EXPECTED_GPU_ID);
        io.reject_reset = Some(7);
        assert_eq!(run_powered_id(&mut io), Err("reset_write_failed"));
        assert_eq!(io.state, EXPECTED_INITIAL);
        assert!(!io.actions.contains(&Action::ReadId));
        assert_eq!(io.actions.last(), Some(&Action::Clock(0, 0x20)));
    }

    #[ktest]
    fn release_command_requires_exact_magic() {
        assert!(is_release_command(b"PVRR"));
        assert!(!is_release_command(b"PVRR\n"));
        assert!(!is_release_command(b"PVR1"));
        assert!(!is_release_command(b"PVRRxxxx"));
    }
}

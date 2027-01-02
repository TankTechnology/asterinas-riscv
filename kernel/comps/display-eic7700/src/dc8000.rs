// SPDX-License-Identifier: MPL-2.0

//! EIC7700 firmware-mode handoff probe, zero-copy primary scanout, and DC8000
//! hardware cursor overlay.
//!
//! Firmware continues to own HDMI link training and display timing while
//! `asterinas.dc_native_scanout=1` adopts the live 1920x1080 linear mode:
//! - primary scanout points `PRIMARY_ADDRESS` directly at the 32-bit-bounded
//!   DRM GEM dumb-buffer pool and flushes only damaged L3 cache lines;
//! - hardware cursor programs the DC8000 64x64 ARGB8888 cursor overlay
//!   (`CURSOR_CONFIG`, `CURSOR_ADDRESS`, `CURSOR_LOCATION`) inside the same
//!   register aperture so pointer motion updates a single MMIO register without
//!   touching framebuffer memory or L3 cache lines.

use alloc::{string::String, sync::Arc};
use core::{
    hint::spin_loop,
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use aster_core::{prelude::*, time::wait::wait_until_or_timeout};
use aster_drm::dri::{
    MAX_CURSOR_SIZE, NativePoolInfo,
    backend::{
        CursorBackend, CursorScanoutBuffer, DamageRect, FirmwareFramebufferBackend, ScanoutBackend,
        ScanoutBuffer, phase_profile_enabled, visit_damage_union,
    },
    drain_gpu_render_work,
};
use aster_framebuffer::framebuffer::FrameBuffer;
use ostd::{
    arch::boot::DEVICE_TREE,
    boot::boot_info,
    io::IoMem,
    mm::{
        HasPaddr, USegment, VmIoOnce,
        dma::{sync_segment_rect_to_device, sync_segment_to_device},
    },
    sync::{Mutex, WaitQueue},
};
use spin::Once;

use crate::{
    contract::{checked_scanout_span, damage_columns, encode_dc_cursor_registers, is_wide_damage},
    hdmi as eic7700_hdmi,
};

// Keep the existing wide-row policy until native timing and pixel checks pass.
static EXACT_DAMAGE: AtomicBool = AtomicBool::new(false);
aster_cmdline::define_flag_param!("asterinas.dc_exact_damage", EXACT_DAMAGE);

const DC_REG_START: usize = 0x502c_1400;
const DC_REG_SIZE: usize = 0x1400;
const FULL_HD_FRAME_BYTES: usize = 1920 * 1080 * 4;
const DMA_CLEAN_CHUNK_BYTES: usize = 256 * 1024;
const DMA_CLEAN_RECT_MAX_ROWS: u32 = 1080;

const PRIMARY_ADDRESS: usize = 0x000;
const PRIMARY_STRIDE: usize = 0x008;
const DISPLAY_H: usize = 0x030;
const DISPLAY_V: usize = 0x040;
const CURSOR_CONFIG: usize = 0x068;
const CURSOR_ADDRESS: usize = 0x06c;
const CURSOR_LOCATION: usize = 0x070;
const PRIMARY_CONFIG: usize = 0x118;

const DC_PITCH_ALIGNMENT: usize = 128;
const CURSOR_ALIGNMENT: usize = 64;
const FLIP_WAIT_TIMEOUT: Duration = Duration::from_millis(25);

// The firmware handoff observed on the 1920x1080 Megrez desktop. This masks
// status-only underflow/flip bits below, while failing closed on tile, scale,
// rotation, swizzle, clear, and format changes we have not validated.
const MEGREZ_LINEAR_CONFIG: u32 = 0x1800_4011;
// Bit 3 disables vblank shadow latching while plane registers are updated;
// clearing bit 3 arms the shadow commit for the next vblank.
const PRIMARY_SHADOW_FREEZE_BIT: u32 = 1 << 3;
const PRIMARY_UNDERFLOW_BIT: u32 = 1 << 5;
const PRIMARY_FLIP_IN_PROGRESS_BIT: u32 = 1 << 6;
const DC_STATUS_BITS: u32 = PRIMARY_UNDERFLOW_BIT | PRIMARY_FLIP_IN_PROGRESS_BIT;

static NATIVE_BACKEND: Once<Arc<Eic7700Scanout>> = Once::new();
static FLIP_WAIT_QUEUE: WaitQueue = WaitQueue::new();

/// The native display stage adopts firmware's mode and takes ownership of the
/// primary plane address and hardware cursor registers when requested.
pub(crate) fn native_scanout_requested() -> bool {
    boot_info()
        .kernel_cmdline
        .split_whitespace()
        .any(|word| word == "asterinas.dc_native_scanout=1")
}

pub(crate) fn native_backend(
    framebuffer: &FrameBuffer,
    initial_scanout_pool: NativePoolInfo<'_>,
) -> Result<Arc<Eic7700Scanout>> {
    let backend = Arc::new(Eic7700Scanout::new(framebuffer, initial_scanout_pool)?);
    NATIVE_BACKEND.call_once(|| Arc::clone(&backend));
    Ok(backend)
}

pub(crate) fn native_snapshot_line() -> Option<String> {
    let backend = NATIVE_BACKEND.get()?;
    let underflow = u8::from(
        backend
            .registers
            .read_once::<u32>(PRIMARY_CONFIG)
            .unwrap_or(0)
            & PRIMARY_UNDERFLOW_BIT
            != 0,
    );
    let state = backend.state.lock();
    let now_ns = u64::try_from(aster_time::read_monotonic_time().as_nanos()).unwrap_or(u64::MAX);
    let successes = state.full_count.saturating_add(state.dirty_count);
    Some(alloc::format!(
        "at_ns={} phase_profile={} backend=eic7700_dc successes={} full_count={} full_bytes={} full_total_ns={} dirty_count={} dirty_bytes={} dirty_total_ns={} cursor_updates={} cursor_moves={} cursor_hides={} underflow={} full_timed={} dirty_timed={} exact_damage={}\n",
        now_ns,
        u8::from(phase_profile_enabled()),
        successes,
        state.full_count,
        state.full_bytes,
        state.full_total_ns,
        state.dirty_count,
        state.dirty_bytes,
        state.dirty_total_ns,
        state.cursor_updates,
        state.cursor_moves,
        state.cursor_hides,
        underflow,
        state.full_timed,
        state.dirty_timed,
        u8::from(EXACT_DAMAGE.load(Ordering::Relaxed)),
    ))
}

struct ActiveCursor {
    resource_id: u32,
    size: u32,
    _backing: CursorScanoutBuffer,
}

struct NativeState {
    displayed: Option<ScanoutBuffer>,
    full_count: u64,
    full_bytes: u64,
    full_total_ns: u64,
    full_timed: u64,
    dirty_count: u64,
    dirty_bytes: u64,
    dirty_total_ns: u64,
    dirty_timed: u64,
    next_cursor_id: u32,
    cursor: Option<ActiveCursor>,
    last_cursor_config: u32,
    cursor_updates: u64,
    cursor_moves: u64,
    cursor_hides: u64,
}

/// Fixed-mode EIC7700 DC8000 zero-copy scanout and hardware cursor backend.
///
/// Firmware continues to own HDMI and timing, and its framebuffer remains
/// mapped for a reversible handoff on drop.
pub(super) struct Eic7700Scanout {
    registers: IoMem,
    firmware_address: u32,
    mode_width: u32,
    mode_height: u32,
    mode_pitch: usize,
    state: Mutex<NativeState>,
}

impl Eic7700Scanout {
    pub(super) fn new(
        framebuffer: &FrameBuffer,
        initial_scanout_pool: NativePoolInfo<'_>,
    ) -> Result<Self> {
        if !native_scanout_requested() {
            return Err(errno!(EOPNOTSUPP, "native scanout was not requested"));
        }
        if !FirmwareFramebufferBackend::accepts(framebuffer) {
            return Err(errno!(EOPNOTSUPP, "firmware pixel layout is unsupported"));
        }
        let tree = DEVICE_TREE
            .get()
            .ok_or_else(|| errno!(ENODEV, "no device tree"))?;
        let node = tree
            .find_compatible(&["eswin,dc"])
            .ok_or_else(|| errno!(ENODEV, "no EIC7700 display controller"))?;
        let region = node
            .reg()
            .and_then(|mut regions| regions.nth(2))
            .ok_or_else(|| errno!(ENODEV, "no DC register aperture"))?;
        if region.starting_address as usize != DC_REG_START || region.size != Some(DC_REG_SIZE) {
            return Err(errno!(ENODEV, "unexpected DC register aperture"));
        }
        let registers = IoMem::acquire(DC_REG_START..DC_REG_START + DC_REG_SIZE)
            .map_err(|_| errno!(EBUSY, "DC registers unavailable"))?;
        let read = |offset| {
            registers
                .read_once::<u32>(offset)
                .map_err(|_| errno!(EIO, "DC register read failed"))
        };
        let firmware_address = read(PRIMARY_ADDRESS)?;
        let stride = read(PRIMARY_STRIDE)? as usize;
        let config = Self::wait_for_flip_idle_on(&registers)?;
        let display_h = read(DISPLAY_H)?;
        let display_v = read(DISPLAY_V)?;
        let width = u32::try_from(framebuffer.width())
            .map_err(|_| errno!(EINVAL, "firmware width overflows"))?;
        let height = u32::try_from(framebuffer.height())
            .map_err(|_| errno!(EINVAL, "firmware height overflows"))?;
        if firmware_address as usize != framebuffer.io_mem().paddr()
            || stride != framebuffer.line_size()
            || width != display_h & 0xffff
            || height != display_v & 0xffff
            || width.checked_mul(4).map(|v| v as usize) != Some(stride)
            || !stride.is_multiple_of(DC_PITCH_ALIGNMENT)
            || config & !DC_STATUS_BITS != MEGREZ_LINEAR_CONFIG
        {
            return Err(errno!(EINVAL, "firmware DC mode is not safe to adopt"));
        }
        // Ensure the hardware cursor overlay starts hidden before DRM clients attach.
        registers
            .write_once(CURSOR_CONFIG, &0u32)
            .map_err(|_| errno!(EIO, "DC cursor reset failed"))?;

        // Probe the monitor's EDID over DW-HDMI DDC I2C and automatically
        // upgrade to its native 2K mode (e.g. 2560x1440@60Hz) when supported.
        let mut active_width = width;
        let mut active_height = height;
        let mut active_stride = stride;
        if let Some(scanout_seg) = initial_scanout_pool.segment
            && let Some(upgraded) =
                eic7700_hdmi::try_upgrade_edid_mode(&registers, width, height, scanout_seg)
        {
            active_width = upgraded.width;
            active_height = upgraded.height;
            active_stride = (upgraded.width as usize) * 4;
        }

        ostd::info!(
            "ASTERINAS_DC_NATIVE ready firmware_addr={:#x} mode={}x{} pitch={} config={:#x} hw_cursor=64x64",
            firmware_address,
            active_width,
            active_height,
            active_stride,
            config,
        );
        Ok(Self {
            registers,
            firmware_address,
            mode_width: active_width,
            mode_height: active_height,
            mode_pitch: active_stride,
            state: Mutex::new(NativeState {
                displayed: None,
                full_count: 0,
                full_bytes: 0,
                full_total_ns: 0,
                full_timed: 0,
                dirty_count: 0,
                dirty_bytes: 0,
                dirty_total_ns: 0,
                dirty_timed: 0,
                next_cursor_id: 1,
                cursor: None,
                last_cursor_config: 0,
                cursor_updates: 0,
                cursor_moves: 0,
                cursor_hides: 0,
            }),
        })
    }

    fn wait_for_flip_idle_on(registers: &IoMem) -> Result<u32> {
        let start = aster_time::read_monotonic_time();
        let spin_until = start.saturating_add(Duration::from_micros(100));
        let deadline = start.saturating_add(FLIP_WAIT_TIMEOUT);
        loop {
            let config = registers
                .read_once::<u32>(PRIMARY_CONFIG)
                .map_err(|_| errno!(EIO, "DC config read failed"))?;
            if config & (PRIMARY_SHADOW_FREEZE_BIT | PRIMARY_FLIP_IN_PROGRESS_BIT) == 0 {
                return Ok(config);
            }
            let now = aster_time::read_monotonic_time();
            if now >= deadline {
                return Err(errno!(EBUSY, "DC shadow or flip timed out"));
            }
            if now < spin_until {
                spin_loop();
            } else {
                let _ = wait_until_or_timeout(
                    &FLIP_WAIT_QUEUE,
                    || Option::<()>::None,
                    Duration::from_millis(1),
                );
            }
        }
    }

    fn commit_primary_address(&self, new_address: u32, old_address: u32) -> Result<()> {
        let config = Self::wait_for_flip_idle_on(&self.registers)?;
        let frozen = config | PRIMARY_SHADOW_FREEZE_BIT;
        let armed = config & !PRIMARY_SHADOW_FREEZE_BIT;
        self.registers
            .write_once(PRIMARY_CONFIG, &frozen)
            .map_err(|_| errno!(EIO, "DC shadow freeze failed"))?;
        if self
            .registers
            .write_once(PRIMARY_ADDRESS, &new_address)
            .is_err()
        {
            let _ = self.registers.write_once(PRIMARY_CONFIG, &armed);
            return Err(errno!(EIO, "DC primary address write failed"));
        }
        let readback_ok =
            self.registers.read_once::<u32>(PRIMARY_ADDRESS).ok() == Some(new_address);
        if !readback_ok {
            let _ = self.registers.write_once(PRIMARY_ADDRESS, &old_address);
            let _ = self.registers.write_once(PRIMARY_CONFIG, &armed);
            return Err(errno!(EIO, "DC address readback failed"));
        }
        self.registers
            .write_once(PRIMARY_CONFIG, &armed)
            .map_err(|_| errno!(EIO, "DC shadow arm failed"))?;
        Ok(())
    }

    fn clean_range(segment: &USegment, range: Range<usize>) -> Result<u64> {
        let bytes = u64::try_from(range.len()).unwrap_or(u64::MAX);
        for start in (range.start..range.end).step_by(DMA_CLEAN_CHUNK_BYTES) {
            sync_segment_to_device(
                segment,
                start..range.end.min(start.saturating_add(DMA_CLEAN_CHUNK_BYTES)),
            )
            .map_err(|_| errno!(EIO, "DC DMA cache clean failed"))?;
        }
        Ok(bytes)
    }

    fn clean_damage(
        &self,
        segment: &USegment,
        frame_range: Range<usize>,
        damage: &[DamageRect],
    ) -> Result<u64> {
        if damage.is_empty() {
            return Self::clean_range(segment, frame_range);
        }
        let mut total_bytes = 0u64;
        let exact = EXACT_DAMAGE.load(Ordering::Relaxed);
        visit_damage_union(damage, |rect| {
            let (x1, y1, x2, y2) = rect.bounds();
            let columns = damage_columns(x1..x2, self.mode_width, exact);
            let x_start = (columns.start as usize)
                .checked_mul(4)
                .ok_or_else(|| errno!(EINVAL, "damage X offset overflows"))?;
            let x_end = (columns.end as usize)
                .checked_mul(4)
                .ok_or_else(|| errno!(EINVAL, "damage X end overflows"))?;
            if columns == (0..self.mode_width) {
                let start = frame_range.start + y1 as usize * self.mode_pitch;
                let end = frame_range.start + y2 as usize * self.mode_pitch;
                total_bytes = total_bytes.saturating_add(Self::clean_range(segment, start..end)?);
            } else {
                let row_bytes = x_end - x_start;
                // Wide damage used to go through clean_range. Bound the
                // amount of work under the L3 lock for this path as well.
                let max_rows = if exact && is_wide_damage(x2 - x1, self.mode_width) {
                    (DMA_CLEAN_CHUNK_BYTES / self.mode_pitch).max(1) as u32
                } else {
                    self.mode_height.max(DMA_CLEAN_RECT_MAX_ROWS)
                };
                let mut y = y1;
                while y < y2 {
                    let rows = (y2 - y).min(max_rows);
                    let first_row = frame_range.start + y as usize * self.mode_pitch + x_start;
                    sync_segment_rect_to_device(
                        segment,
                        first_row,
                        self.mode_pitch,
                        row_bytes,
                        rows as usize,
                    )
                    .map_err(|_| errno!(EIO, "DC 2D DMA cache clean failed"))?;
                    total_bytes = total_bytes
                        .saturating_add((row_bytes as u64).saturating_mul(u64::from(rows)));
                    y += rows;
                }
            }
            Ok(())
        })?;
        Ok(total_bytes)
    }

    fn submit(&self, buffer: ScanoutBuffer, damage: Option<&[DamageRect]>) -> Result<()> {
        let address = usize::try_from(buffer.paddr()?)
            .map_err(|_| errno!(EINVAL, "scanout address overflows"))?;
        let range = checked_scanout_span(
            address,
            buffer.size_bytes(),
            buffer.dimensions().0,
            buffer.dimensions().1,
            buffer.pitch_bytes(),
            self.mode_width,
            self.mode_height,
        )
        .ok_or_else(|| {
            ostd::warn!(
                "ASTERINAS_DC_NATIVE reject addr={:#x} size={} width={} height={} pitch={} mode={}x{}",
                address,
                buffer.size_bytes(),
                buffer.dimensions().0,
                buffer.dimensions().1,
                buffer.pitch_bytes(),
                self.mode_width,
                self.mode_height,
            );
            errno!(EINVAL, "invalid native scanout buffer")
        })?;
        if buffer.pitch_bytes() != self.mode_pitch {
            return Err(errno!(EINVAL, "scanout pitch differs from DC mode"));
        }

        // Serialize cache synchronization with address updates. The sleeping
        // mutex also keeps the displayed VMO alive until the next submission.
        let mut state = self.state.lock();
        let next_count = state
            .full_count
            .saturating_add(state.dirty_count)
            .saturating_add(1);
        // Keep the boot sample cheap by default. In profiling mode, account
        // for cache maintenance on every successful submission, including
        // steady-state desktop updates long after the initial 64 frames.
        let sample_timing = next_count <= 64 || phase_profile_enabled();
        let started = sample_timing.then(aster_time::read_monotonic_time);
        let was_displayed = state
            .displayed
            .as_ref()
            .is_some_and(|previous| previous.paddr().ok() == Some(address as u64));
        let segment = buffer
            .source_segment()
            .ok_or_else(|| errno!(ENOMEM, "scanout backing segment is not contiguous"))?;
        let seg_range = buffer.source_offset_bytes()..buffer.source_offset_bytes() + range.len();
        let (is_dirty, cleaned_bytes) = if buffer.is_gpu_rendered() {
            // Ensure any in-flight asynchronous PowerVR compositor render has
            // finished writing into this scanout buffer before flipping DC8000.
            // PowerVR renders directly into Die-0 DRAM, so no CPU L3 clean is needed.
            drain_gpu_render_work();
            (false, 0)
        } else if was_displayed {
            match damage {
                Some(rects) => (true, self.clean_damage(segment, seg_range, rects)?),
                None => (false, Self::clean_range(segment, seg_range)?),
            }
        } else {
            (false, Self::clean_range(segment, seg_range)?)
        };
        let elapsed_ns = started.map_or(0, |started| {
            let cleaned_at = aster_time::read_monotonic_time();
            u64::try_from(cleaned_at.saturating_sub(started).as_nanos()).unwrap_or(u64::MAX)
        });
        let old_address = self
            .registers
            .read_once::<u32>(PRIMARY_ADDRESS)
            .map_err(|_| errno!(EIO, "DC address read failed"))?;
        if old_address != address as u32 {
            self.commit_primary_address(address as u32, old_address)?;
        }
        state.displayed = Some(buffer);
        if is_dirty {
            state.dirty_count = state.dirty_count.saturating_add(1);
            state.dirty_bytes = state.dirty_bytes.saturating_add(cleaned_bytes);
            state.dirty_total_ns = state.dirty_total_ns.saturating_add(elapsed_ns);
            state.dirty_timed = state.dirty_timed.saturating_add(u64::from(sample_timing));
        } else {
            state.full_count = state.full_count.saturating_add(1);
            state.full_bytes = state.full_bytes.saturating_add(cleaned_bytes);
            state.full_total_ns = state.full_total_ns.saturating_add(elapsed_ns);
            state.full_timed = state.full_timed.saturating_add(u64::from(sample_timing));
        }
        let count = state.full_count.saturating_add(state.dirty_count);
        if count.is_power_of_two() && count <= 64 {
            ostd::info!(
                "ASTERINAS_DC_NATIVE present_count={} dirty_count={} clean_total_ns={} addr={:#x} underflow={}",
                state.full_count,
                state.dirty_count,
                state.full_total_ns.saturating_add(state.dirty_total_ns),
                address,
                self.registers.read_once::<u32>(PRIMARY_CONFIG).unwrap_or(0)
                    & PRIMARY_UNDERFLOW_BIT
                    != 0,
            );
        }
        Ok(())
    }

    fn apply_cursor_position(
        &self,
        state: &mut NativeState,
        x: i32,
        y: i32,
        size: u32,
    ) -> Result<()> {
        match encode_dc_cursor_registers(x, y, size, self.mode_width, self.mode_height) {
            Some((location, config)) => {
                self.registers
                    .write_once(CURSOR_LOCATION, &location)
                    .map_err(|_| errno!(EIO, "DC cursor location write failed"))?;
                if state.last_cursor_config != config {
                    self.registers
                        .write_once(CURSOR_CONFIG, &config)
                        .map_err(|_| errno!(EIO, "DC cursor config write failed"))?;
                    state.last_cursor_config = config;
                }
            }
            None => {
                if state.last_cursor_config != 0 {
                    self.registers
                        .write_once(CURSOR_CONFIG, &0u32)
                        .map_err(|_| errno!(EIO, "DC cursor hide write failed"))?;
                    state.last_cursor_config = 0;
                }
            }
        }
        Ok(())
    }

    fn disable_cursor_locked(&self, state: &mut NativeState) -> Result<()> {
        self.registers
            .write_once(CURSOR_CONFIG, &0u32)
            .map_err(|_| errno!(EIO, "DC cursor disable failed"))?;
        state.cursor = None;
        state.last_cursor_config = 0;
        state.cursor_hides = state.cursor_hides.saturating_add(1);
        Ok(())
    }
}

static DC_XPU_HANDLE: Once<aster_core::device::xpu::XpuEngineHandle> = Once::new();

fn dc_xpu_handle() -> &'static aster_core::device::xpu::XpuEngineHandle {
    DC_XPU_HANDLE.call_once(|| {
        aster_core::device::xpu::register_xpu_engine(aster_core::device::xpu::XpuEngineDescriptor {
            id: "dc0",
            kind: aster_core::device::xpu::XpuEngineKind::Display,
            device_path: "/dev/dri/card0",
            domain_name: "platform-dram-window",
            capabilities: aster_core::device::xpu::XpuCapabilityFlags::GRAPHICS_2D_3D
                | aster_core::device::xpu::XpuCapabilityFlags::DMABUF_ZERO_COPY,
            max_concurrent_jobs: 1,
        })
    })
}

impl ScanoutBackend for Eic7700Scanout {
    fn dimensions(&self) -> (u32, u32) {
        (self.mode_width, self.mode_height)
    }

    fn fixed_mode(&self) -> Option<(u32, u32)> {
        Some((self.mode_width, self.mode_height))
    }

    fn present_framebuffer(&self, buffer: ScanoutBuffer) -> Result<()> {
        let bytes = buffer.size_bytes() as u64;
        let guard = dc_xpu_handle().begin_job(bytes);
        self.submit(buffer, None)?;
        guard.complete();
        Ok(())
    }

    fn dirty_framebuffer(&self, buffer: ScanoutBuffer, damage: &[DamageRect]) -> Result<()> {
        let bytes = buffer.size_bytes() as u64;
        let guard = dc_xpu_handle().begin_job(bytes);
        self.submit(buffer, Some(damage))?;
        guard.complete();
        Ok(())
    }
}

impl CursorBackend for Eic7700Scanout {
    fn dimensions(&self) -> (u32, u32) {
        (MAX_CURSOR_SIZE, MAX_CURSOR_SIZE)
    }

    fn update_cursor(&self, buffer: CursorScanoutBuffer) -> Result<u32> {
        let (width, height) = buffer.dimensions();
        if width != height || (width != 32 && width != 64) {
            return Err(errno!(
                EINVAL,
                "DC8000 hardware cursor requires 32x32 or 64x64 image"
            ));
        }
        let required_bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| errno!(EINVAL, "cursor byte size overflows"))?;
        if buffer.size_bytes() < required_bytes {
            return Err(errno!(EINVAL, "cursor buffer smaller than image"));
        }
        let addr = usize::try_from(buffer.paddr()?)
            .map_err(|_| errno!(EINVAL, "cursor physical address overflows"))?;
        let end = addr
            .checked_add(required_bytes)
            .ok_or_else(|| errno!(EINVAL, "cursor physical span overflows"))?;
        if addr == 0 || addr % CURSOR_ALIGNMENT != 0 || end > (1usize << 32) {
            return Err(errno!(EINVAL, "cursor buffer outside DC 32-bit DMA window"));
        }

        let segment = buffer
            .source_segment()
            .ok_or_else(|| errno!(ENOMEM, "cursor backing segment is not contiguous"))?;
        let seg_offset = buffer.source_offset_bytes();
        let seg_end = seg_offset
            .checked_add(required_bytes)
            .ok_or_else(|| errno!(EINVAL, "cursor segment span overflows"))?;
        Self::clean_range(segment, seg_offset..seg_end)?;

        let (x, y) = buffer.position();
        let mut state = self.state.lock();
        let resource_id = state.next_cursor_id;
        state.next_cursor_id = state.next_cursor_id.wrapping_add(1).max(1);

        self.registers
            .write_once(CURSOR_ADDRESS, &(addr as u32))
            .map_err(|_| errno!(EIO, "DC cursor address write failed"))?;
        // Force config write after changing CURSOR_ADDRESS so DC8000 latches the new sprite.
        state.last_cursor_config = 0;
        self.apply_cursor_position(&mut state, x, y, width)?;
        state.cursor = Some(ActiveCursor {
            resource_id,
            size: width,
            _backing: buffer,
        });
        state.cursor_updates = state.cursor_updates.saturating_add(1);
        Ok(resource_id)
    }

    fn move_cursor(&self, x: i32, y: i32) -> Result<()> {
        let mut state = self.state.lock();
        let Some(size) = state.cursor.as_ref().map(|c| c.size) else {
            return Ok(());
        };
        self.apply_cursor_position(&mut state, x, y, size)?;
        state.cursor_moves = state.cursor_moves.saturating_add(1);
        Ok(())
    }

    fn hide_cursor(&self, _x: i32, _y: i32) -> Result<()> {
        let mut state = self.state.lock();
        self.disable_cursor_locked(&mut state)
    }

    fn clear_cursor(&self, resource_id: u32, _x: i32, _y: i32) -> Result<bool> {
        let mut state = self.state.lock();
        if state.cursor.as_ref().map(|c| c.resource_id) != Some(resource_id) {
            return Ok(false);
        }
        self.disable_cursor_locked(&mut state)?;
        Ok(true)
    }
}

impl Drop for Eic7700Scanout {
    fn drop(&mut self) {
        let _ = self.registers.write_once(CURSOR_CONFIG, &0u32);
        if self
            .registers
            .write_once(PRIMARY_ADDRESS, &self.firmware_address)
            .is_err()
        {
            ostd::warn!("ASTERINAS_DC_NATIVE firmware address restore failed");
        }
    }
}

pub(crate) fn log_handoff_probe(pool: NativePoolInfo<'_>) {
    if !boot_info()
        .kernel_cmdline
        .split_whitespace()
        .any(|word| word == "asterinas.dc_probe=1")
    {
        return;
    }

    let Some(tree) = DEVICE_TREE.get() else {
        ostd::warn!("ASTERINAS_DC_PROBE skipped=no_device_tree");
        return;
    };
    let Some(node) = tree.find_compatible(&["eswin,dc"]) else {
        ostd::warn!("ASTERINAS_DC_PROBE skipped=no_eswin_dc");
        return;
    };
    let Some(region) = node.reg().and_then(|mut regions| regions.nth(2)) else {
        ostd::warn!("ASTERINAS_DC_PROBE skipped=no_register_aperture");
        return;
    };
    if region.starting_address as usize != DC_REG_START || region.size != Some(DC_REG_SIZE) {
        ostd::warn!("ASTERINAS_DC_PROBE skipped=unexpected_register_aperture");
        return;
    }

    let Ok(registers) = IoMem::acquire(DC_REG_START..DC_REG_START + DC_REG_SIZE) else {
        ostd::warn!("ASTERINAS_DC_PROBE skipped=registers_unavailable");
        return;
    };
    let (Ok(primary_addr), Ok(stride), Ok(config), Ok(display_h), Ok(display_v)) = (
        registers.read_once::<u32>(0x000),
        registers.read_once::<u32>(0x008),
        registers.read_once::<u32>(0x118),
        registers.read_once::<u32>(0x030),
        registers.read_once::<u32>(0x040),
    ) else {
        ostd::warn!("ASTERINAS_DC_PROBE skipped=register_read_failed");
        return;
    };

    let Some(pool_addr) = pool.paddr else {
        ostd::warn!("ASTERINAS_DC_PROBE skipped=pool_not_physical");
        return;
    };
    ostd::info!(
        "ASTERINAS_DC_PROBE primary_addr={:#x} stride={} config={:#x} display_h={:#x} display_v={:#x} pool_addr={:#x} pool_size={}",
        primary_addr,
        stride,
        config,
        display_h,
        display_v,
        pool_addr,
        pool.size,
    );

    if !boot_info()
        .kernel_cmdline
        .split_whitespace()
        .any(|word| word == "asterinas.dc_dma_probe=1")
    {
        return;
    }

    let Some(segment) = pool.segment else {
        ostd::warn!("ASTERINAS_DC_DMA_PROBE skipped=no_contiguous_segment");
        return;
    };
    if FULL_HD_FRAME_BYTES > pool.size {
        ostd::warn!("ASTERINAS_DC_DMA_PROBE skipped=pool_too_small");
        return;
    };

    let started = aster_time::read_monotonic_time();
    let clean_result = (0..FULL_HD_FRAME_BYTES)
        .step_by(DMA_CLEAN_CHUNK_BYTES)
        .try_for_each(|start| {
            sync_segment_to_device(
                segment,
                start..FULL_HD_FRAME_BYTES.min(start.saturating_add(DMA_CLEAN_CHUNK_BYTES)),
            )
        });
    match clean_result {
        Ok(()) => {
            let elapsed_ns = aster_time::read_monotonic_time()
                .saturating_sub(started)
                .as_nanos();
            ostd::info!(
                "ASTERINAS_DC_DMA_PROBE clean_bytes={} clean_ns={} pool_addr={:#x}",
                FULL_HD_FRAME_BYTES,
                elapsed_ns,
                pool_addr,
            );
        }
        Err(error) => ostd::warn!("ASTERINAS_DC_DMA_PROBE skipped=sync_failed error={error:?}"),
    }
}

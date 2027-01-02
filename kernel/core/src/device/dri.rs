// SPDX-License-Identifier: MPL-2.0

//! DRM (Direct Rendering Manager) character device support.
#![expect(dead_code)]
//!
//! Exposes a single `/dev/dri/card0` node backed by the first discovered
//! virtio-gpu device. Beyond the M1 bring-up surface (`DRM_IOCTL_VERSION`), this
//! milestone adds the KMS ioctl set a real modesetting client needs:
//!
//! - capability discovery (`GET_CAP` / `SET_CLIENT_CAP`);
//! - resource and object enumeration (`MODE_GETRESOURCES`, `MODE_GETCONNECTOR`,
//!   `MODE_GETENCODER`, `MODE_GETCRTC`);
//! - mode setting (`MODE_SETCRTC`);
//! - dumb buffers for software rendering (`MODE_CREATE_DUMB`, `MODE_MAP_DUMB`,
//!   `MODE_DESTROY_DUMB`) plus `mmap`, and framebuffer registration
//!   (`MODE_ADDFB`, `MODE_RMFB`);
//! - legacy hardware-cursor set, move, and hide operations.
//!
//! Dumb buffers are carved out of a single physically-contiguous [`Vmo`] pool
//! so that (a) `mmap` can map any buffer via the standard `Mappable::Vmo` path
//! and (b) each buffer is backed by one contiguous guest-physical span that
//! virtio-gpu's `RESOURCE_ATTACH_BACKING` accepts.

mod atomic;
pub mod backend;
mod cursor;
#[expect(dead_code)]
mod fence;
mod prime;

pub use cursor::MAX_CURSOR_SIZE;

use core::{
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};

use align_ext::AlignExt;
use aster_device::{
    bus::{self, Bus, BusDevice, Driver},
    class::{self, Class, ClassDevice},
    common::{Attr, DevNode, DevNum},
    uevent::UeventVars,
};
use aster_framebuffer::framebuffer::{FRAMEBUFFER, FrameBuffer};
use aster_systree::SysObj;
use device_id::{DeviceId, MajorId, MinorId};
use ostd::{
    mm::{HasPaddr, Paddr, VmIo},
    sync::{Waiter, Waker},
    task::Task,
};

use self::{
    backend::{
        CursorBackend, CursorGeometry, CursorScanoutBuffer, DamageRect, FirmwareFramebufferBackend,
        ScanoutBackend, ScanoutBuffer, firmware_backend,
    },
    cursor::{
        CursorBuffer, CursorImage, CursorState, DrmModeCursor, DrmModeCursor2, MODE_CURSOR_BO,
        validate_cursor,
    },
};
use crate::{
    context::current_userspace,
    device::{Device, DeviceType, registry::char},
    dispatch_ioctl,
    events::IoEvents,
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{
            FileLike, MappableObject, PerOpenFileOps, StatusFlags,
            file_table::{FdFlags, FileTableInsert},
            mkmod,
        },
        vfs::{inode::FileOps, path::Path},
    },
    prelude::*,
    process::signal::{PollHandle, Pollable, Pollee},
    time::clocks::MonotonicClock,
    util::ioctl::RawIoctl,
    vm::{
        page_cache::{VmoFlags, VmoHandle, VmoOptions},
        vmar::FileMmapRequest,
    },
};

/// Linux DRM character-device major number.
pub(super) const DRM_MAJOR: u16 = 226;

/// The DRM driver name, which is load-bearing rather than descriptive.
///
/// Mesa picks the DRI driver for a device that is not on the PCI bus from
/// this string and nothing else: `loader_get_kernel_driver_name()` reads it
/// back out of `DRM_IOCTL_VERSION`, the pipe loader matches it with `strcmp`
/// against the `virtio_gpu` descriptor, and a miss there does not fail loudly
/// -- it quietly selects the `kmsro` descriptor, which cannot create a screen,
/// and Mesa then falls back to `kms_swrast` (llvmpipe).
///
/// So the underscore is the ABI: Linux's virtio-gpu driver reports
/// `"virtio_gpu"`, and anything else makes accelerated rendering silently
/// unavailable.
pub(super) const DRIVER_NAME: &str = "virtio_gpu";

/// The driver name reported when nothing but a firmware framebuffer is present.
///
/// `simpledrm` is what Linux calls its DRM driver for exactly this situation —
/// a display a bootloader programmed and left running, which the kernel can
/// only copy into. Matching that name is deliberate: a client that recognizes
/// it is looking at the same hardware situation and will do the right thing
/// for it.
///
/// Deliberately not `virtio_gpu`, for the reason above: this name is how a
/// client decides which driver to use, and claiming a device that is not there
/// would send it to a 3D path that cannot exist on this machine.
const FIRMWARE_DRIVER_NAME: &str = "simpledrm";
const DRIVER_DATE: &str = "20260815";
const DRIVER_DESC: &str = "Asterinas virtio-gpu driver";

/// KMS object ids (globally unique across the DRM mode object ID space,
/// required by Atomic KMS where `objs_ptr` passes raw IDs without object types).
const CRTC_ID: u32 = 1;
const ENCODER_ID: u32 = 2;
const CONNECTOR_ID: u32 = 3;
/// The primary plane the single scanout is driven through.
const PLANE_ID: u32 = 4;
const CURSOR_PLANE_ID: u32 = 5;

/// `DRM_MODE_CONNECTOR_VIRTUAL`, the connector type Linux's virtio-gpu reports.
const DRM_MODE_CONNECTOR_VIRTUAL: u32 = 15;
/// `DRM_MODE_CONNECTOR_Unknown`, for a display whose connector cannot be named.
const DRM_MODE_CONNECTOR_UNKNOWN: u32 = 0;
/// `DRM_MODE_ENCODER_VIRTUAL`.
const DRM_MODE_ENCODER_VIRTUAL: u32 = 5;
/// `DRM_MODE_CONNECTED`.
const DRM_MODE_CONNECTED: u32 = 1;
/// `DRM_MODE_TYPE_PREFERRED`.
const DRM_MODE_TYPE_PREFERRED: u32 = 8;

/// `DRM_CAP_DUMB_BUFFER` etc. (include/uapi/drm/drm.h).
const DRM_CAP_DUMB_BUFFER: u64 = 1;
const DRM_CAP_DUMB_PREFERRED_DEPTH: u64 = 3;
const DRM_CAP_DUMB_PREFER_SHADOW: u64 = 4;
const DRM_CAP_PRIME: u64 = 5;
const DRM_CAP_TIMESTAMP_MONOTONIC: u64 = 6;
const DRM_CAP_CURSOR_WIDTH: u64 = 8;
const DRM_CAP_CURSOR_HEIGHT: u64 = 9;
const DRM_CAP_ADDFB2_MODIFIERS: u64 = 0x10;
const DRM_CAP_CRTC_IN_VBLANK_EVENT: u64 = 0x12;

/// `DRM_PRIME_CAP_*`: which directions of buffer sharing this device offers.
///
/// This is not a free-standing claim — Mesa reads it as the answer to "can
/// this device hand a buffer out at all", and takes its `create_dumb()` path
/// for every buffer when the answer is no. The two bits are backed by
/// `PRIME_HANDLE_TO_FD` and `PRIME_FD_TO_HANDLE` below; advertising a bit
/// whose ioctl is missing would move a client onto a path that then fails
/// further along, which is harder to diagnose than never being offered it.
const DRM_PRIME_CAP_IMPORT: u64 = 0x1;
const DRM_PRIME_CAP_EXPORT: u64 = 0x2;

/// `DRM_CLIENT_CAP_*` values accepted by `SET_CLIENT_CAP`.
const DRM_CLIENT_CAP_STEREO_3D: u64 = 1;
const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;
const DRM_CLIENT_CAP_ASPECT_RATIO: u64 = 4;
const DRM_CLIENT_CAP_WRITEBACK_CONNECTORS: u64 = 5;
const DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT: u64 = 6;

/// Size of the single contiguous dumb-buffer pool, in bytes.
///
/// A single pool is required because the mmap path maps one `Mappable::Vmo`
/// per file and selects a buffer by its byte offset within it.
///
/// The size is set by the 3D path, not the 2D one. A single scanout is 4 MiB
/// at 1280x800, but a client that renders allocates several buffers at once —
/// glamor alone holds more than one. 16 MiB ran out during a probe that asked
/// for five buffers in a row, which surfaces as `ENOMEM` from `gbm_bo_create`
/// and, at the desktop, as a renderer that never appears. 64 MiB is the size
/// the frozen branch ran virgl with.
///
/// **The bump allocator is load-bearing, not laziness.** A freed span cannot be
/// handed out again while any client might still be mapping it, and on this
/// branch one always might: `Mappable::mappable()` returns the *whole pool*
/// rather than the object's window — see the note on `DmaBufFile::mappable`,
/// which is the same limitation seen from the PRIME side. So a client that
/// mapped a buffer and then released it would find the bytes it still has
/// mapped reassigned to someone else's buffer, and the corruption would show up
/// in whichever process wrote last. Reclaiming the pool therefore requires a
/// windowed `Mappable` first; until there is one, the cursor is a high-water
/// mark and `next_offset` only ever grows.
///
/// The consequence to keep in mind: the ceiling is on **cumulative** allocation
/// for the device's lifetime, not on what is live at once. Seven 1920x1080
/// buffers exhaust it whether or not their handles were closed.
const DUMB_POOL_SIZE: usize = 64 * 1024 * 1024;

/// Maximum scanout width/height reported by `MODE_GETRESOURCES`.
const MAX_RESOLUTION: u32 = 8192;

/// Which node an open file reached the device through.
///
/// Linux exposes one GPU twice: `card0` for clients that modeset, and
/// `renderD128` for clients that only render. The two differ in what they
/// permit, not in what they reach — both resolve handles to the same
/// device-wide GEM objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriNode {
    Card,
    Render,
    #[cfg(target_arch = "riscv64")]
    PowerVrRender,
}

impl DriNode {
    /// The minor number Linux assigns this node.
    const fn minor(self) -> u32 {
        match self {
            DriNode::Card => 0,
            DriNode::Render => 128,
            #[cfg(target_arch = "riscv64")]
            DriNode::PowerVrRender => 129,
        }
    }

    const fn devtmpfs_name(self) -> &'static str {
        match self {
            DriNode::Card => "dri/card0",
            DriNode::Render => "dri/renderD128",
            #[cfg(target_arch = "riscv64")]
            DriNode::PowerVrRender => "dri/renderD129",
        }
    }

    /// The device-node name by itself, without the `/dev` directory it lives
    /// in. sysfs names the same node this way under `device/drm/`.
    const fn node_name(self) -> &'static str {
        match self {
            DriNode::Card => "card0",
            DriNode::Render => "renderD128",
            #[cfg(target_arch = "riscv64")]
            DriNode::PowerVrRender => "renderD129",
        }
    }
}

/// Every DRM node this kernel exposes, as `(name, minor)` pairs, or an empty
/// slice when this machine has no display to drive.
///
/// The sysfs view of these nodes is built from this list, so it appears only
/// once the character devices themselves do.
pub(super) fn exposed_nodes() -> &'static [(&'static str, u32)] {
    const NODES: [(&str, u32); 2] = [
        (DriNode::Card.node_name(), DriNode::Card.minor()),
        (DriNode::Render.node_name(), DriNode::Render.minor()),
    ];

    // A firmware framebuffer is a display like any other: a machine that has
    // only that one still gets a card node, which is the whole point of the
    // firmware backend. Only a machine with neither has nothing to expose.
    if display_source().is_none() {
        return &[];
    }
    &NODES
}

/// A GEM object: a page-aligned span of the device-wide buffer pool.
#[derive(Debug, Clone, Copy)]
struct GemObject {
    offset: usize,
    size: usize,
    pitch: u32,
    width: u32,
    height: u32,
    bpp: u32,
    /// The id the host's renderer knows this object by, once it has been
    /// created as a 3D resource. `None` for 2D-only buffers, which the host
    /// never receives as resources.
    resource_id: Option<u32>,
    /// Open handles naming this object, counted across every file. The object
    /// is dropped when the last one goes away.
    refs: u32,
    /// True once imported into PowerVR for direct GPU rendering to DRAM.
    gpu_rendered: bool,
}

/// The device-wide GEM object space, shared by every open file.
///
/// Objects cannot belong to a single file: `GEM_FLINK` gives one a name so
/// that another file can open it by name, and the render node shares buffers
/// with the card node. Handles stay per-file — each open file maps its own
/// handle numbers onto these objects.
#[derive(Debug)]
struct GemObjects {
    /// The contiguous pool every object is carved out of.
    pool: Option<VmoHandle>,
    /// Bump-allocator cursor into the pool (page-aligned).
    next_offset: usize,
    /// Reclaimed `(offset -> page-aligned length)` spans available for reuse
    /// once the bump cursor reaches [`DUMB_POOL_SIZE`].
    free_spans: BTreeMap<usize, usize>,
    objects: BTreeMap<u32, GemObject>,
    next_object_id: u32,
    /// Names created by `GEM_FLINK`, each mapping to the object it names.
    names: BTreeMap<u32, u32>,
    next_name: u32,
}

impl GemObjects {
    const fn new() -> Self {
        Self {
            pool: None,
            next_offset: 0,
            free_spans: BTreeMap::new(),
            objects: BTreeMap::new(),
            next_object_id: 1,
            names: BTreeMap::new(),
            next_name: 1,
        }
    }
}

/// Diagnostic switch, on with `asterinas.dri_trace=1`: print every DRM ioctl
/// command as it is dispatched.
///
/// A client that gives up on this device before issuing anything is a
/// different problem from one that is refused part-way, and nothing else
/// distinguishes them: Mesa's own debug output is compiled out of Debian's
/// release build, and `LD_DEBUG` only shows the objects it ended up
/// loading, not the ioctls it chose not to send.
static DRI_TRACE: AtomicBool = AtomicBool::new(false);
aster_cmdline::define_flag_param!("asterinas.dri_trace", DRI_TRACE);

/// The one object space. Lock ordering: take a file's `DriInner` first, then
/// this, never the other way round.
static GEM_OBJECTS: SpinLock<GemObjects> = SpinLock::new(GemObjects::new());

#[derive(Debug)]
struct Dri {
    node: DriNode,
    /// What presents pixels, chosen once and shared by every open file.
    display: Arc<DisplayDevice>,
}

/// Everything that turns pixels into a visible image on this machine.
///
/// Selected once, when the nodes are registered, rather than per open file.
/// The choice cannot change while the machine runs — a virtio-gpu device does
/// not appear later, and the firmware framebuffer is fixed at boot — and every
/// open file has to reach the same scanout regardless.
struct DisplayDevice {
    /// Presents framebuffers on the active scanout.
    scanout: Arc<dyn ScanoutBackend>,
    /// Hardware-cursor operations, absent for a backend that has no hardware
    /// cursor to program.
    cursor: Option<Arc<dyn CursorBackend>>,
    /// The driver name `DRM_IOCTL_VERSION` reports.
    name: &'static str,
    /// The connector type `MODE_GETCONNECTOR` reports.
    connector_type: u32,
}

impl DisplayDevice {
    fn max_mode(&self) -> (u32, u32) {
        self.scanout
            .fixed_mode()
            .unwrap_or((MAX_RESOLUTION, MAX_RESOLUTION))
    }
}

impl Debug for DisplayDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let hardware_cursor = self.cursor.is_some();
        f.debug_struct("DisplayDevice")
            .field("driver", &self.name)
            .field("hardware_cursor", &hardware_cursor)
            .finish()
    }
}

enum DisplaySource {
    VirtioGpu(Arc<aster_virtio::device::gpu::device::GpuDevice>),
    Firmware(Arc<FrameBuffer>),
}

impl DisplaySource {
    fn driver_name(&self) -> &'static str {
        match self {
            DisplaySource::VirtioGpu(_) => DRIVER_NAME,
            DisplaySource::Firmware(_) => FIRMWARE_DRIVER_NAME,
        }
    }
}

struct VirtioGpuScanoutBackend(Arc<aster_virtio::device::gpu::device::GpuDevice>);

impl ScanoutBackend for VirtioGpuScanoutBackend {
    fn dimensions(&self) -> (u32, u32) {
        self.0.dimensions()
    }

    fn present_framebuffer(&self, buffer: ScanoutBuffer) -> Result<()> {
        let paddr = buffer.paddr()?;
        let (width, height) = buffer.dimensions();
        let size = buffer.size_bytes() as u32;
        self.0
            .present_2d(paddr, size, width, height)
            .map_err(|_| errno!(EIO, "virtio-gpu 2D present failed"))
    }

    fn dirty_framebuffer(&self, buffer: ScanoutBuffer, damage: &[DamageRect]) -> Result<()> {
        if damage.is_empty() {
            return self.present_framebuffer(buffer);
        }
        let paddr = buffer.paddr()?;
        let (width, height) = buffer.dimensions();
        let size = buffer.size_bytes() as u32;
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        for rect in damage {
            let (x1, y1, x2, y2) = rect.bounds();
            min_x = min_x.min(x1);
            min_y = min_y.min(y1);
            max_x = max_x.max(x2);
            max_y = max_y.max(y2);
        }
        if min_x >= max_x || min_y >= max_y {
            return Ok(());
        }
        self.0
            .present_2d_rect(
                paddr,
                size,
                width,
                height,
                min_x,
                min_y,
                max_x - min_x,
                max_y - min_y,
            )
            .map_err(|_| errno!(EIO, "virtio-gpu 2D dirty present failed"))
    }
}

fn display_source() -> Option<DisplaySource> {
    if let Some((_, gpu)) = aster_virtio::device::gpu::all_devices().into_iter().next() {
        return Some(DisplaySource::VirtioGpu(gpu));
    }
    let framebuffer = FRAMEBUFFER.get()?;
    FirmwareFramebufferBackend::accepts(framebuffer)
        .then(|| DisplaySource::Firmware(Arc::clone(framebuffer)))
}

#[expect(dead_code)]
#[cfg(target_arch = "riscv64")]
pub(super) fn prime_object_backing(
    object_id: u32,
) -> Result<(usize, Vec<ostd::mm::UFrame>, Vec<usize>)> {
    let (offset, size, pool) = {
        let mut objects = GEM_OBJECTS.lock();
        let object = objects
            .objects
            .get_mut(&object_id)
            .ok_or_else(|| errno!(EINVAL, "unknown GEM object for PowerVR DMA-BUF import"))?;
        object.gpu_rendered = true;
        let offset = object.offset;
        let size = object.size;
        let pool = ensure_pool(&mut objects)?;
        (offset, size, pool)
    };
    let start_page = offset / PAGE_SIZE;
    let num_pages = size.max(PAGE_SIZE).div_ceil(PAGE_SIZE);
    let mut frames = Vec::with_capacity(num_pages);
    let mut paddrs = Vec::with_capacity(num_pages);
    for page_idx in start_page..start_page + num_pages {
        let page = pool.commit_page(page_idx)?;
        paddrs.push(page.paddr());
        frames.push(page.into());
    }
    Ok((num_pages * PAGE_SIZE, frames, paddrs))
}

pub(super) fn driver_name() -> &'static str {
    display_source().map_or(FIRMWARE_DRIVER_NAME, |source| source.driver_name())
}

/// Physical-memory metadata of the contiguous DRM GEM dumb-buffer pool passed
/// to a Layer 2 [`NativeDisplayProvider`] during native scanout bring-up.
pub struct NativePoolInfo<'a> {
    pub paddr: Option<usize>,
    pub size: usize,
    pub segment: Option<&'a ostd::mm::USegment>,
}

/// Hardware-agnostic native display controller provider registered by a Layer 2
/// display crate (e.g., `aster-display-eic7700` for VeriSilicon DC8000 + DW-HDMI)
/// during `#[init_component(kthread)]`.
pub trait NativeDisplayProvider: Send + Sync + 'static {
    /// Returns `true` if native display scanout should be preferred over the
    /// boot firmware framebuffer.
    fn native_scanout_requested(&self) -> bool;

    /// Constructs the native scanout and optional hardware cursor backends.
    fn native_backend(
        &self,
        framebuffer: &Arc<FrameBuffer>,
        pool: NativePoolInfo<'_>,
    ) -> Result<(Arc<dyn ScanoutBackend>, Option<Arc<dyn CursorBackend>>)>;

    /// Returns a diagnostic snapshot line for `/proc/asterinas_drm_scanout`.
    fn native_snapshot_line(&self) -> Option<String>;

    /// Logs optional handoff probe diagnostics once the GEM pool is allocated.
    fn log_handoff_probe(&self, pool: NativePoolInfo<'_>);

    /// Optional DRM driver name override (e.g., `"es_drm"` when paired with a
    /// discrete GPU render node).
    fn driver_name_override(&self, has_gpu_render: bool) -> Option<&'static str>;
}

/// Hardware-agnostic GPU render node provider registered by a Layer 2 GPU crate
/// (e.g., `aster-gpu-powervr` for PowerVR AXM-8-256 `/dev/dri/renderD129`)
/// during `#[init_component(kthread)]`.
pub trait GpuRenderProvider: Send + Sync + 'static {
    /// Runs optional hardware discovery/bring-up during DRM initialization.
    fn probe_on_request(&self);

    /// Returns `true` if the GPU render node (`/dev/dri/renderD129`) should be
    /// exposed to userspace.
    fn is_enabled(&self) -> bool;

    /// Sysfs platform bus device name (e.g., `"powervr-gpu"`).
    fn bus_device_name(&self) -> &'static str;

    /// Log line emitted once `/dev/dri/renderD129` is registered.
    fn register_log_line(&self) -> &'static str;

    /// Opens a new per-file session on `/dev/dri/renderD129`.
    fn open_render_file(&self) -> Box<dyn PerOpenFileOps>;

    /// Drains any in-flight GPU work before display scanout or CPU readback.
    fn drain_pending_work(&self);
}

static NATIVE_DISPLAY_PROVIDER: Mutex<Option<Arc<dyn NativeDisplayProvider>>> = Mutex::new(None);
static GPU_RENDER_PROVIDER: Mutex<Option<Arc<dyn GpuRenderProvider>>> = Mutex::new(None);

/// Registers the platform's [`NativeDisplayProvider`].
pub fn register_native_display_provider(provider: Arc<dyn NativeDisplayProvider>) {
    *NATIVE_DISPLAY_PROVIDER.lock() = Some(provider);
}

/// Registers the platform's [`GpuRenderProvider`].
pub fn register_gpu_render_provider(provider: Arc<dyn GpuRenderProvider>) {
    *GPU_RENDER_PROVIDER.lock() = Some(provider);
}

/// Drains pending asynchronous GPU render work via the registered
/// [`GpuRenderProvider`], if any.
pub fn drain_gpu_render_work() {
    if let Some(provider) = GPU_RENDER_PROVIDER.lock().clone() {
        provider.drain_pending_work();
    }
}

fn native_display_provider() -> Option<Arc<dyn NativeDisplayProvider>> {
    NATIVE_DISPLAY_PROVIDER.lock().clone()
}

fn gpu_render_provider() -> Option<Arc<dyn GpuRenderProvider>> {
    GPU_RENDER_PROVIDER.lock().clone()
}

pub(super) fn firmware_snapshot_line() -> Option<String> {
    if let Some(provider) = native_display_provider()
        && let Some(line) = provider.native_snapshot_line()
    {
        return Some(line);
    }
    backend::firmware_snapshot_line()
}

/// Builds the presentation devices for a source.
fn display_device(source: DisplaySource) -> Result<DisplayDevice> {
    let name = source.driver_name();
    Ok(match source {
        DisplaySource::VirtioGpu(gpu) => DisplayDevice {
            scanout: Arc::new(VirtioGpuScanoutBackend(gpu)),
            cursor: None,
            name,
            connector_type: DRM_MODE_CONNECTOR_VIRTUAL,
        },
        DisplaySource::Firmware(framebuffer) => {
            let mut name = name;
            let (scanout, cursor): (Arc<dyn ScanoutBackend>, Option<Arc<dyn CursorBackend>>) = {
                if let Some(provider) = native_display_provider()
                    && provider.native_scanout_requested()
                {
                    let native = prepare_native_pool().and_then(|pool| {
                        let seg = pool.contiguous_segment();
                        let info = NativePoolInfo {
                            paddr: pool.paddr(),
                            size: pool.size(),
                            segment: seg,
                        };
                        provider.native_backend(&framebuffer, info)
                    });
                    match native {
                        Ok((scanout, cursor)) => {
                            let has_gpu = gpu_render_provider()
                                .map(|gpu| gpu.is_enabled())
                                .unwrap_or(false);
                            if let Some(override_name) = provider.driver_name_override(has_gpu) {
                                name = override_name;
                            }
                            (scanout, cursor)
                        }
                        Err(error) => {
                            ostd::warn!("ASTERINAS_DC_NATIVE fallback=firmware error={error:?}");
                            (firmware_backend(framebuffer)?, None)
                        }
                    }
                } else {
                    (firmware_backend(framebuffer)?, None)
                }
            };
            DisplayDevice {
                scanout,
                cursor,
                name,
                connector_type: DRM_MODE_CONNECTOR_UNKNOWN,
            }
        }
    })
}

/// Reserves the entire GEM pool in the DC's 32-bit DMA aperture before
/// selecting native scanout. A failed bounded allocation leaves the default
/// firmware presenter available instead of failing Xorg's first mode set.
#[cfg(target_arch = "riscv64")]
fn prepare_native_pool() -> Result<VmoHandle> {
    const DC_DMA_LIMIT: usize = 1usize << 32;

    // Display selection precedes DRM-node registration, so no client can have
    // created a pool yet. Keep the expensive zeroing outside the spin lock.
    let pool = VmoOptions::new(DUMB_POOL_SIZE).alloc_contiguous_in(0..DC_DMA_LIMIT)?;
    let address = pool
        .paddr()
        .ok_or_else(|| errno!(ENOMEM, "native GEM pool has no memory"))?;
    let pool_clone = pool.clone_handle();
    let mut objects = GEM_OBJECTS.lock();
    debug_assert!(objects.pool.is_none());
    objects.pool = Some(pool);
    drop(objects);
    ostd::info!(
        "ASTERINAS_DC_NATIVE pool_addr={:#x} pool_size={:#x}",
        address,
        DUMB_POOL_SIZE,
    );
    Ok(pool_clone)
}

/// Per-open-file DRM state.
///
/// Handles and framebuffer ids are namespaced per file, matching Linux's
/// per-`drm_file` handle space. The objects those handles name live in the
/// device-wide [`GEM_OBJECTS`] space instead, so a buffer can outlive the file
/// that created it and be reached from another one.
struct DriHandle {
    /// The node this file was opened through, which decides what it may do.
    node: DriNode,
    /// What presents pixels, shared with every other open file of this node.
    display: Arc<DisplayDevice>,
    /// Serializes implicit context creation for this file.
    context_operation: Mutex<()>,
    cursor_operation: Mutex<()>,
    inner: SpinLock<DriInner>,
    /// Readiness for `poll` and `epoll`.
    ///
    /// A DRM descriptor becomes readable when the driver has an event queued
    /// for this file, such as a completed page flip. This driver queues none,
    /// so it is never readable — but the poller still has to be registered, so
    /// that adding one later does not mean revisiting every call site.
    events: Pollee,
    /// Events queued for this file, already encoded as the bytes `read(2)`
    /// returns.
    event_queue: SpinLock<VecDeque<u8>>,
}

#[derive(Debug)]
struct DriInner {
    /// This file's handles, each naming a device-wide GEM object.
    handles: BTreeMap<u32, u32>,
    next_handle: u32,
    framebuffers: BTreeMap<u32, Framebuffer>,
    next_fb_id: u32,
    current_fb_id: Option<u32>,
    current_width: u32,
    current_height: u32,
    cursor: CursorState,
    /// The magic token this file was given by `DRM_IOCTL_GET_MAGIC`.
    ///
    /// Linux allocates these per master file for the legacy authentication
    /// handshake. Nothing on this device consults authentication, so the value
    /// only has to be unique across the device and stable for the file that
    /// asked, which is what the counter it is drawn from provides.
    magic: Option<u32>,
    /// The 3D context this file created, if it has created one.
    ///
    /// Linux allows one context per file and refuses a second, so the field
    /// doubles as the "already created" flag.
    context_id: Option<u32>,
    /// Atomic KMS property state for CRTC/Connector/Primary Plane.
    atomic: atomic::AtomicState,
    /// Property blobs created via `DRM_IOCTL_MODE_CREATEPROPBLOB`.
    prop_blobs: BTreeMap<u32, Vec<u8>>,
    next_blob_id: u32,
}

/// A registered framebuffer referencing a GEM object.
#[derive(Debug, Clone, Copy)]
struct Framebuffer {
    object_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    pixel_format: u32,
    flags: u32,
}

/// `struct drm_version`; `size_t` is 8 bytes on RISC-V.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/drm/drm.h#L634>.
#[padding_struct]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVersion {
    version_major: i32,
    version_minor: i32,
    version_patchlevel: i32,
    name_len: usize,
    name: usize,
    date_len: usize,
    date: usize,
    desc_len: usize,
    desc: usize,
}

/// `struct drm_get_cap` (also used for `drm_set_client_cap`, same layout).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmGetCap {
    capability: u64,
    value: u64,
}

/// `struct drm_set_client_cap`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmSetClientCap {
    capability: u64,
    value: u64,
}

/// Accept only the client modes whose corresponding KMS interface exists.
/// In particular, accepting ATOMIC would send clients to property and commit
/// ioctls that this driver has not implemented.
fn validate_client_cap(cap: DrmSetClientCap) -> Result<()> {
    match cap.capability {
        DRM_CLIENT_CAP_STEREO_3D
        | DRM_CLIENT_CAP_UNIVERSAL_PLANES
        | DRM_CLIENT_CAP_ATOMIC
        | DRM_CLIENT_CAP_ASPECT_RATIO => {
            if cap.value > 1 {
                return Err(errno!(EINVAL, "invalid DRM client cap value"));
            }
            Ok(())
        }
        DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT => {
            return Err(errno!(EOPNOTSUPP, "DRM client cap is not implemented"));
        }
        DRM_CLIENT_CAP_WRITEBACK_CONNECTORS => {
            return Err(errno!(EINVAL, "writeback requires atomic KMS"));
        }
        _ => return Err(errno!(EINVAL, "unsupported DRM client cap")),
    }
}

/// `struct drm_auth`; the magic token alone.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmAuth {
    magic: u32,
}

/// `struct drm_mode_card_res`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeCardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

/// `struct drm_mode_modeinfo`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    type_: u32,
    name: [u8; 32],
}

/// `struct drm_mode_crtc`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeCrtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: DrmModeModeInfo,
}

/// `struct drm_mode_get_encoder`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeGetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

/// `struct drm_mode_get_connector`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeGetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

/// `struct drm_mode_fb_cmd`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeFbCmd {
    fb_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}

/// `struct drm_mode_fb_cmd2` (104 bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeFbCmd2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    _pad: u32,
    modifier: [u64; 4],
}

/// `struct drm_mode_create_dumb`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeCreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

/// `struct drm_gem_close`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

/// `struct drm_gem_flink`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmGemFlink {
    handle: u32,
    name: u32,
}

/// `struct drm_gem_open`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmGemOpen {
    name: u32,
    handle: u32,
    size: u64,
}

/// `struct drm_prime_handle`, shared by both PRIME ioctls.
///
/// The same layout carries a handle out (`HANDLE_TO_FD`) and in
/// (`FD_TO_HANDLE`); which field the caller fills in is what the command
/// selects.
///
/// Twelve bytes, and there is no padding field to add: the struct's size is
/// part of the ioctl's command number, so a fourth field makes this a
/// definition of a different command. A client's request then arrives as an
/// unknown ioctl and is refused with `ENOTTY`, which reads like a permission
/// problem and is not one. The guest confirmed the size directly — the trace
/// shows the client sending `0xc00c642d` (size `0x0c`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmPrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

/// `struct drm_mode_get_plane_res`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeGetPlaneRes {
    plane_id_ptr: u64,
    count_planes: u32,
    pad: u32,
}

/// `struct drm_mode_get_plane`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeGetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    count_format_types: u32,
    format_type_ptr: u64,
}

/// `struct drm_virtgpu_getparam`.
///
/// `value` is a userspace pointer the kernel writes one `u64` to, matching
/// Linux's `copy_to_user` of the answer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuGetparam {
    param: u64,
    value: u64,
}

/// `struct drm_virtgpu_get_caps`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuGetCaps {
    cap_set_id: u32,
    cap_set_ver: u32,
    /// Userspace address the capability blob is copied out to.
    addr: u64,
    size: u32,
    pad: u32,
}

/// `struct drm_virtgpu_context_set_param`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuContextSetParam {
    param: u64,
    value: u64,
}

/// `struct drm_virtgpu_context_init`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuContextInit {
    num_params: u32,
    pad: u32,
    /// Userspace address of a `DrmVirtgpuContextSetParam` array.
    ctx_set_params: u64,
}

/// `struct drm_virtgpu_map`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuMap {
    /// Pool offset to pass to `mmap`, in bytes.
    offset: u64,
    handle: u32,
    pad: u32,
}

/// `struct drm_virtgpu_resource_create`.
///
/// `bo_handle` and `res_handle` are outputs: the first names the buffer in this
/// file, the second names it to the host's renderer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuResourceCreate {
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    stride: u32,
}

/// `struct drm_virtgpu_resource_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuResourceInfo {
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    blob_mem: u32,
}

/// `struct drm_virtgpu_execbuffer`.
///
/// The trailing fields describe sync objects this driver does not implement,
/// and are present for a reason that is easy to miss: they are part of the
/// struct, and the struct's *size* is part of the ioctl's command number. A
/// definition that stops at `fence_fd` is 32 bytes where a client sends 64, so
/// the request arrives as a different command and is refused as unknown before
/// it is ever decoded — which is what Mesa reports as "got error from kernel -
/// expect bad rendering".
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuExecbuffer {
    flags: u32,
    size: u32,
    /// Userspace address of the virgl command buffer.
    command: u64,
    /// Userspace address of a `u32` array of buffer handles.
    bo_handles: u64,
    num_bo_handles: u32,
    /// Out-fence, filled in when `VIRTGPU_EXECBUF_FENCE_FD_OUT` is set.
    fence_fd: i32,
    ring_idx: u32,
    syncobj_stride: u32,
    num_in_syncobjs: u32,
    num_out_syncobjs: u32,
    in_syncobjs: u64,
    out_syncobjs: u64,
}

/// `struct drm_virtgpu_3d_wait`, the argument of `VIRTGPU_WAIT`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuWait {
    handle: u32,
    flags: u32,
}

/// `struct drm_virtgpu_3d_box`: the region a 3D transfer covers.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuBox {
    x: u32,
    y: u32,
    z: u32,
    w: u32,
    h: u32,
    d: u32,
}

/// `struct drm_virtgpu_3d_transfer_to_host` and its `from_host` twin, which
/// have the same layout. 44 bytes; the size is part of the ioctl's command
/// number, so it has to match the client's definition exactly.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmVirtgpuTransfer3d {
    bo_handle: u32,
    box_: DrmVirtgpuBox,
    level: u32,
    offset: u32,
    stride: u32,
    layer_stride: u32,
}

/// `VIRTGPU_EXECBUF_*` flags.
const VIRTGPU_EXECBUF_FENCE_FD_OUT: u32 = 0x02;

/// Fence ids issued to the host, which it echoes back when the work retires.
static NEXT_FENCE_ID: AtomicU32 = AtomicU32::new(1);

/// `VIRTGPU_PARAM_*` query ids (include/uapi/drm/virtgpu_drm.h).
const VIRTGPU_PARAM_3D_FEATURES: u64 = 1;
const VIRTGPU_PARAM_CAPSET_QUERY_FIX: u64 = 2;
const VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS: u64 = 7;

/// `VIRTGPU_CONTEXT_PARAM_*` ids accepted by `CONTEXT_INIT`.
const VIRTGPU_CONTEXT_PARAM_CAPSET_ID: u64 = 1;
const VIRTGPU_CONTEXT_PARAM_NUM_RINGS: u64 = 2;
const VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK: u64 = 3;
const VIRTGPU_CONTEXT_PARAM_DEBUG_NAME: u64 = 4;

/// How many context parameters `CONTEXT_INIT` accepts, matching Linux's
/// `VIRTGPU_MAX_CTX_PARAMS`.
const VIRTGPU_MAX_CTX_PARAMS: u32 = 4;

/// The number of rings this driver supports on a context.
///
/// A context is created with the one default ring: the multi-ring submission
/// the parameter exists to enable is not implemented, so asking for more is
/// refused rather than accepted and quietly ignored.
const SUPPORTED_RING_COUNT: u64 = 1;

/// Ids for the 3D contexts this driver hands out.
///
/// The host keys contexts by id across every open file, so these cannot be
/// per-file numbers: two clients each starting at 1 would collide.
static NEXT_CONTEXT_ID: AtomicU32 = AtomicU32::new(1);

/// `struct drm_mode_map_dumb`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeMapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

/// `struct drm_mode_destroy_dumb`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeDestroyDumb {
    handle: u32,
}

/// `struct drm_mode_obj_get_properties`.
///
/// The three `__u32` fields after two `__u64`s leave 4 bytes of implicit
/// trailing padding (the C `sizeof` is 32, not 28); model that explicitly so the
/// struct stays `Pod`.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/drm/drm_mode.h#L1069>.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeObjGetProperties {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    obj_id: u32,
    obj_type: u32,
    pad: u32,
}

/// `struct drm_mode_crtc_page_flip`.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/drm/drm_mode.h#L1424>.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeCrtcPageFlip {
    crtc_id: u32,
    fb_id: u32,
    flags: u32,
    reserved: u32,
    user_data: u64,
}

/// `DRM_MODE_PAGE_FLIP_EVENT`: queue a completion event for this flip.
const PAGE_FLIP_EVENT: u32 = 0x01;
/// `DRM_MODE_PAGE_FLIP_ASYNC`: schedule the flip without waiting for vblank.
const PAGE_FLIP_ASYNC: u32 = 0x02;
/// `DRM_EVENT_VBLANK`.
const DRM_EVENT_VBLANK: u32 = 0x01;
/// `DRM_EVENT_FLIP_COMPLETE`.
const DRM_EVENT_FLIP_COMPLETE: u32 = 0x02;
/// `DRM_VBLANK_ABSOLUTE`.
const VBLANK_ABSOLUTE: u32 = 1 << 0;
/// `DRM_VBLANK_EVENT`.
const VBLANK_EVENT: u32 = 1 << 26;

/// `struct drm_event_vblank`, the record `read(2)` returns for a completed
/// page flip or a requested vblank event.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/drm/drm.h#L1151-L1158>.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct DrmEventVblank {
    event_type: u32,
    length: u32,
    user_data: u64,
    tv_sec: u32,
    tv_usec: u32,
    sequence: u32,
    crtc_id: u32,
}

impl DrmEventVblank {
    fn new(event_type: u32, user_data: u64, time: Duration, sequence: u32) -> Self {
        Self {
            event_type,
            length: size_of::<Self>() as u32,
            user_data,
            tv_sec: time.as_secs() as u32,
            tv_usec: time.subsec_micros(),
            sequence,
            crtc_id: CRTC_ID,
        }
    }

    /// Encodes the record the way Linux lays it out, without taking a raw
    /// pointer to the struct (`deny(unsafe_code)`).
    fn encode(self) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        bytes[0..4].copy_from_slice(&self.event_type.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.length.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.user_data.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.tv_sec.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.tv_usec.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.sequence.to_le_bytes());
        bytes[28..32].copy_from_slice(&self.crtc_id.to_le_bytes());
        bytes
    }
}

/// `union drm_wait_vblank` in Linux, as a 24-byte payload.
///
/// The request form is `{ type, sequence, signal }` and the reply form is
/// `{ type, sequence, tval_sec, tval_usec }`.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/drm/drm.h#L1268-L1287>.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmWaitVblank {
    type_: u32,
    sequence: u32,
    value1: u64,
    value2: u64,
}

/// The scanout's vblank clock.
///
/// virtio-gpu has no refresh interrupt here, so a completed present (a
/// modeset, page flip, or dirty update that transferred and flushed the
/// framebuffer) advances the sequence and is the point a waiter is released.
struct VblankState {
    sequence: u32,
    time: Duration,
    waiters: Vec<Arc<Waker>>,
}

static VBLANK: SpinLock<VblankState> = SpinLock::new(VblankState {
    sequence: 0,
    time: Duration::ZERO,
    waiters: Vec::new(),
});

/// Advances the scanout sequence and releases everyone waiting on it.
fn note_vblank() {
    let now = MonotonicClock::get().read_time();
    let waiters = {
        let mut state = VBLANK.lock();
        state.sequence = state.sequence.wrapping_add(1);
        state.time = now;
        core::mem::take(&mut state.waiters)
    };
    for waker in waiters {
        waker.wake_up();
    }
}

fn vblank_now() -> (u32, Duration) {
    let state = VBLANK.lock();
    let time = if state.time.is_zero() {
        MonotonicClock::get().read_time()
    } else {
        state.time
    };
    (state.sequence, time)
}

/// Returns whether the sequence has reached `target` (wrap-safe).
fn vblank_reached(current: u32, target: u32) -> bool {
    target == 0 || current.wrapping_sub(target) < 0x8000_0000
}

fn wait_for_vblank(target: u32) {
    loop {
        let (current, _) = vblank_now();
        if vblank_reached(current, target) {
            return;
        }
        let (waiter, waker) = Waiter::new_pair();
        {
            let mut state = VBLANK.lock();
            if vblank_reached(state.sequence, target) {
                return;
            }
            state.waiters.push(waker);
        }
        waiter.wait();
    }
}

fn write_vblank_reply(args: &mut DrmWaitVblank, sequence: u32, time: Duration) {
    args.sequence = sequence;
    args.value1 = time.as_secs();
    args.value2 = u64::from(time.subsec_micros());
}

/// `struct drm_mode_fb_dirty_cmd`.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/drm/drm_mode.h#L1439>.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmModeFbDirtyCmd {
    fb_id: u32,
    flags: u32,
    color: u32,
    num_clips: u32,
    clips_ptr: u64,
}

/// `struct drm_clip_rect`: one damaged region in half-open coordinates.
///
/// Half-open as the kernel uses it — a rect from `(x1, y1)` to `(x2, y2)`
/// covers `x1` up to but not including `x2` — even though the X11 protocol
/// these usually come from draws both ends. A client that sends the closed
/// form damages one extra row and column, which is a repaint it did not need,
/// never a pixel it missed.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DrmClipRect {
    x1: u16,
    y1: u16,
    x2: u16,
    y2: u16,
}

/// The most damage regions one `MODE_DIRTYFB` may describe.
///
/// The count comes from userspace and names memory the kernel is about to
/// walk, so it is bounded rather than trusted. A client wanting more than this
/// is describing the whole frame, and an empty list already means that without
/// the copy.
const MAX_DIRTY_CLIPS: u32 = 256;

/// Reads the damage list a `MODE_DIRTYFB` names, or an empty one if it named none.
///
/// An empty list is not "nothing was damaged": it is the whole frame, which is
/// what a client passes when it cannot say. Returning an empty `Vec` here and
/// letting the backend read it that way keeps that meaning in one place.
fn read_dirty_clips(req: &DrmModeFbDirtyCmd) -> Result<Vec<DrmClipRect>> {
    if req.num_clips == 0 || req.clips_ptr == 0 {
        return Ok(Vec::new());
    }
    if req.num_clips > MAX_DIRTY_CLIPS {
        return Err(errno!(EINVAL, "too many damage clip rectangles"));
    }

    let mut clips = Vec::with_capacity(req.num_clips as usize);
    for index in 0..req.num_clips as usize {
        let offset = req.clips_ptr as usize + index * size_of::<DrmClipRect>();
        clips.push(
            current_userspace!()
                .read_val(offset)
                .map_err(|_| errno!(EFAULT, "bad damage clip rectangle"))?,
        );
    }
    Ok(clips)
}

/// The next magic token `DRM_IOCTL_GET_MAGIC` will hand out.
///
/// Device-wide and monotonic, so two files never share one. `DRM_IOCTL_AUTH_MAGIC`
/// only has to recognise a token this device issued, and a counter is enough to
/// answer that -- which is honest only because nothing here checks the result.
static NEXT_MAGIC: AtomicU32 = AtomicU32::new(1);

mod ioctl_defs {
    use super::{
        DrmAuth, DrmGemClose, DrmGemFlink, DrmGemOpen, DrmGetCap, DrmModeCardRes,
        DrmModeCreateDumb, DrmModeCrtc, DrmModeCrtcPageFlip, DrmModeCursor, DrmModeCursor2,
        DrmModeDestroyDumb, DrmModeFbCmd, DrmModeFbCmd2, DrmModeFbDirtyCmd, DrmModeGetConnector,
        DrmModeGetEncoder, DrmModeGetPlane, DrmModeGetPlaneRes, DrmModeMapDumb,
        DrmModeObjGetProperties, DrmPrimeHandle, DrmSetClientCap, DrmVersion,
        DrmVirtgpuContextInit, DrmVirtgpuExecbuffer, DrmVirtgpuGetCaps, DrmVirtgpuGetparam,
        DrmVirtgpuMap, DrmVirtgpuResourceCreate, DrmVirtgpuResourceInfo, DrmVirtgpuTransfer3d,
        DrmVirtgpuWait, DrmWaitVblank,
    };
    use crate::{
        ioc,
        util::ioctl::{InData, InOutData, NoData, OutData},
    };

    // Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/drm/drm.h>.
    pub(super) type GetVersion = ioc!(DRM_IOCTL_VERSION, b'd', 0x00, InOutData<DrmVersion>);
    pub(super) type GetCap = ioc!(DRM_IOCTL_GET_CAP, b'd', 0x0c, InOutData<DrmGetCap>);
    // The legacy authentication pair. Their absence was not harmless: glamor
    // answers `DRI3Open` by opening the device and then calling `drmGetMagic`
    // on it, and it treats exactly one errno as good news --
    //
    //     if (drmGetMagic(fd, &magic) < 0) {
    //         if (errno == EACCES) { *fdp = fd; return Success; }
    //         else { close(fd); return BadMatch; }
    //     }
    //
    // `EACCES` is not a failure there, it is how a caller learns the node
    // needs no authentication. Linux produces it by design: a render node
    // refuses any ioctl whose descriptor lacks `DRM_RENDER_ALLOW`, and
    // `GET_MAGIC` is one of those. An unimplemented request produces `ENOTTY`
    // instead, which glamor reads as a real error, closes the fd and answers
    // the client with `BadMatch`.
    // The directions are not incidental -- they are two of the four fields
    // that make up the command number. `GET_MAGIC` is `_IOR` and `AUTH_MAGIC`
    // is `_IOW`, and writing either as `InOutData` produces a *different
    // ioctl*: `0xc0046402` where libdrm sends `0x80046402`. The kernel then
    // answers `ENOTTY`, which is indistinguishable from not having implemented
    // the request at all -- the same failure this pair was added to fix, one
    // layer down. A struct's size and an ioctl's direction are both part of its
    // name.
    pub(super) type GetMagic = ioc!(DRM_IOCTL_GET_MAGIC, b'd', 0x02, OutData<DrmAuth>);
    pub(super) type AuthMagic = ioc!(DRM_IOCTL_AUTH_MAGIC, b'd', 0x11, InData<DrmAuth>);
    pub(super) type SetClientCap = ioc!(DRM_IOCTL_SET_CLIENT_CAP, b'd', 0x0d, InData<DrmSetClientCap>);
    // Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/drm/drm.h>.
    pub(super) type GemClose = ioc!(DRM_IOCTL_GEM_CLOSE, b'd', 0x09, InData<DrmGemClose>);
    pub(super) type GemFlink = ioc!(DRM_IOCTL_GEM_FLINK, b'd', 0x0a, InOutData<DrmGemFlink>);
    pub(super) type GemOpen = ioc!(DRM_IOCTL_GEM_OPEN, b'd', 0x0b, InOutData<DrmGemOpen>);
    // Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/drm/drm.h>.
    pub(super) type PrimeHandleToFd = ioc!(DRM_IOCTL_PRIME_HANDLE_TO_FD, b'd', 0x2d, InOutData<DrmPrimeHandle>);
    pub(super) type PrimeFdToHandle = ioc!(DRM_IOCTL_PRIME_FD_TO_HANDLE, b'd', 0x2e, InOutData<DrmPrimeHandle>);
    // The virtgpu ioctls live at `DRM_COMMAND_BASE` (0x40) plus their number.
    pub(super) type VirtgpuMap = ioc!(DRM_IOCTL_VIRTGPU_MAP, b'd', 0x41, InOutData<DrmVirtgpuMap>);
    pub(super) type VirtgpuExecbuffer = ioc!(DRM_IOCTL_VIRTGPU_EXECBUFFER, b'd', 0x42, InOutData<DrmVirtgpuExecbuffer>);
    pub(super) type VirtgpuGetparam = ioc!(DRM_IOCTL_VIRTGPU_GETPARAM, b'd', 0x43, InOutData<DrmVirtgpuGetparam>);
    pub(super) type VirtgpuResourceCreate = ioc!(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, b'd', 0x44, InOutData<DrmVirtgpuResourceCreate>);
    pub(super) type VirtgpuResourceInfo = ioc!(DRM_IOCTL_VIRTGPU_RESOURCE_INFO, b'd', 0x45, InOutData<DrmVirtgpuResourceInfo>);
    pub(super) type VirtgpuGetCaps = ioc!(DRM_IOCTL_VIRTGPU_GET_CAPS, b'd', 0x49, InOutData<DrmVirtgpuGetCaps>);
    pub(super) type VirtgpuTransferFromHost = ioc!(DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST, b'd', 0x46, InOutData<DrmVirtgpuTransfer3d>);
    pub(super) type VirtgpuTransferToHost = ioc!(DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST, b'd', 0x47, InOutData<DrmVirtgpuTransfer3d>);
    pub(super) type VirtgpuWait = ioc!(DRM_IOCTL_VIRTGPU_WAIT, b'd', 0x48, InOutData<DrmVirtgpuWait>);
    pub(super) type VirtgpuContextInit = ioc!(DRM_IOCTL_VIRTGPU_CONTEXT_INIT, b'd', 0x4b, InOutData<DrmVirtgpuContextInit>);
    pub(super) type SetMaster = ioc!(DRM_IOCTL_SET_MASTER, b'd', 0x1e, NoData);
    pub(super) type DropMaster = ioc!(DRM_IOCTL_DROP_MASTER, b'd', 0x1f, NoData);

    // Reference: <https://elixir.bootlin.com/linux/v6.18/source/include/uapi/drm/drm_mode.h>.
    pub(super) type ModeGetResources = ioc!(DRM_IOCTL_MODE_GETRESOURCES, b'd', 0xa0, InOutData<DrmModeCardRes>);
    pub(super) type ModeGetCrtc = ioc!(DRM_IOCTL_MODE_GETCRTC, b'd', 0xa1, InOutData<DrmModeCrtc>);
    pub(super) type ModeSetCrtc = ioc!(DRM_IOCTL_MODE_SETCRTC, b'd', 0xa2, InOutData<DrmModeCrtc>);
    pub(super) type ModeCursor = ioc!(DRM_IOCTL_MODE_CURSOR, b'd', 0xa3, InOutData<DrmModeCursor>);
    pub(super) type ModeGetEncoder = ioc!(DRM_IOCTL_MODE_GETENCODER, b'd', 0xa6, InOutData<DrmModeGetEncoder>);
    pub(super) type ModeGetConnector = ioc!(DRM_IOCTL_MODE_GETCONNECTOR, b'd', 0xa7, InOutData<DrmModeGetConnector>);
    pub(super) type ModeGetProperty = ioc!(DRM_IOCTL_MODE_GETPROPERTY, b'd', 0xaa, InOutData<super::atomic::DrmModeGetProperty>);
    pub(super) type ModeSetProperty = ioc!(DRM_IOCTL_MODE_SETPROPERTY, b'd', 0xab, InOutData<super::atomic::DrmModeConnectorSetProperty>);
    pub(super) type ModeGetPropBlob = ioc!(DRM_IOCTL_MODE_GETPROPBLOB, b'd', 0xac, InOutData<super::atomic::DrmModeGetBlob>);
    pub(super) type ModeAddFb = ioc!(DRM_IOCTL_MODE_ADDFB, b'd', 0xae, InOutData<DrmModeFbCmd>);
    pub(super) type ModeAddFb2 = ioc!(DRM_IOCTL_MODE_ADDFB2, b'd', 0xb8, InOutData<DrmModeFbCmd2>);
    pub(super) type ModeGetFb2 = ioc!(DRM_IOCTL_MODE_GETFB2, b'd', 0xce, InOutData<DrmModeFbCmd2>);
    pub(super) type ModePageFlip = ioc!(DRM_IOCTL_MODE_PAGE_FLIP, b'd', 0xb0, InOutData<DrmModeCrtcPageFlip>);
    pub(super) type WaitVblank = ioc!(DRM_IOCTL_WAIT_VBLANK, b'd', 0x3a, InOutData<DrmWaitVblank>);
    pub(super) type ModeDirtyFb = ioc!(DRM_IOCTL_MODE_DIRTYFB, b'd', 0xb1, InOutData<DrmModeFbDirtyCmd>);
    pub(super) type ModeCreateDumb = ioc!(DRM_IOCTL_MODE_CREATE_DUMB, b'd', 0xb2, InOutData<DrmModeCreateDumb>);
    pub(super) type ModeMapDumb = ioc!(DRM_IOCTL_MODE_MAP_DUMB, b'd', 0xb3, InOutData<DrmModeMapDumb>);
    pub(super) type ModeDestroyDumb = ioc!(DRM_IOCTL_MODE_DESTROY_DUMB, b'd', 0xb4, InOutData<DrmModeDestroyDumb>);
    pub(super) type ModeObjGetProperties = ioc!(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, b'd', 0xb9, InOutData<DrmModeObjGetProperties>);
    pub(super) type ModeObjSetProperty = ioc!(DRM_IOCTL_MODE_OBJ_SETPROPERTY, b'd', 0xba, InOutData<super::atomic::DrmModeObjSetProperty>);
    pub(super) type ModeGetPlaneResources = ioc!(DRM_IOCTL_MODE_GETPLANERESOURCES, b'd', 0xb5, InOutData<DrmModeGetPlaneRes>);
    pub(super) type ModeGetPlane = ioc!(DRM_IOCTL_MODE_GETPLANE, b'd', 0xb6, InOutData<DrmModeGetPlane>);
    pub(super) type ModeCursor2 = ioc!(DRM_IOCTL_MODE_CURSOR2, b'd', 0xbb, InOutData<DrmModeCursor2>);
    pub(super) type ModeAtomic = ioc!(DRM_IOCTL_MODE_ATOMIC, b'd', 0xbc, InOutData<super::atomic::DrmModeAtomic>);
    pub(super) type ModeCreatePropBlob = ioc!(DRM_IOCTL_MODE_CREATEPROPBLOB, b'd', 0xbd, InOutData<super::atomic::DrmModeCreateBlob>);
    pub(super) type ModeDestroyPropBlob = ioc!(DRM_IOCTL_MODE_DESTROYPROPBLOB, b'd', 0xbe, InOutData<super::atomic::DrmModeDestroyBlob>);
}

/// `DRM_IOCTL_MODE_RMFB` (`_IOWR('d', 0xaf, unsigned int)`).
///
/// Unlike the other mode ioctls, `RMFB` passes its argument by value rather than
/// by pointer, so it is dispatched by raw command instead of a typed `ioc!`.
const MODE_RMFB_CMD: u32 = 0xc00464af;

/// Whether an ioctl is reachable through the render node.
///
/// Mirrors the `DRM_RENDER_ALLOW` entries of Linux's `drm_ioctls[]`. A render
/// node exists for clients that only render, so it withholds everything that
/// acts on the display — modesetting, cursor, page flips — along with master.
///
/// `GEM_FLINK` and `GEM_OPEN` are withheld too, which is less obvious: Linux
/// marks them `DRM_AUTH` *without* `DRM_RENDER_ALLOW`, because a name is how a
/// legacy client hands a buffer to another file, and the render node serves
/// clients that have no use for that. Buffers reach a render client through
/// PRIME instead.
///
/// Comparing the typed ioctl rather than a raw command number keeps this table
/// from drifting away from the definitions above.
fn is_render_allowed(raw_ioctl: RawIoctl) -> bool {
    use ioctl_defs::*;

    GetVersion::try_from_raw(raw_ioctl).is_some()
        || GetCap::try_from_raw(raw_ioctl).is_some()
        || GemClose::try_from_raw(raw_ioctl).is_some()
        // The two PRIME ioctls are the pair the paragraph above says a render
        // client uses in place of a name; Linux marks them
        // `DRM_AUTH|DRM_RENDER_ALLOW`, so withholding them here would leave the
        // render node with no way to share a buffer at all.
        || PrimeHandleToFd::try_from_raw(raw_ioctl).is_some()
        || PrimeFdToHandle::try_from_raw(raw_ioctl).is_some()
        // A 3D client reaches the device through the render node, so the whole
        // sequence it runs to get rendering — ask what the host supports, read
        // the capability set, create a context — has to get through.
        || VirtgpuGetparam::try_from_raw(raw_ioctl).is_some()
        || VirtgpuGetCaps::try_from_raw(raw_ioctl).is_some()
        || VirtgpuContextInit::try_from_raw(raw_ioctl).is_some()
        || VirtgpuMap::try_from_raw(raw_ioctl).is_some()
        || VirtgpuExecbuffer::try_from_raw(raw_ioctl).is_some()
        || VirtgpuTransferFromHost::try_from_raw(raw_ioctl).is_some()
        || VirtgpuTransferToHost::try_from_raw(raw_ioctl).is_some()
        || VirtgpuWait::try_from_raw(raw_ioctl).is_some()
        || VirtgpuResourceCreate::try_from_raw(raw_ioctl).is_some()
        || VirtgpuResourceInfo::try_from_raw(raw_ioctl).is_some()
}

impl Dri {
    fn open_handle(&self) -> Result<Box<dyn PerOpenFileOps>> {
        if self.node == DriNode::PowerVrRender {
            return gpu_render_provider()
                .map(|gpu| gpu.open_render_file())
                .ok_or_else(|| errno!(ENODEV, "no GPU render provider registered"));
        }

        let (current_width, current_height) = self.display.scanout.dimensions();

        Ok(Box::new(DriHandle {
            node: self.node,
            display: Arc::clone(&self.display),
            context_operation: Mutex::new(()),
            cursor_operation: Mutex::new(()),
            events: Pollee::new(),
            event_queue: SpinLock::new(VecDeque::new()),
            inner: SpinLock::new(DriInner {
                handles: BTreeMap::new(),
                next_handle: 1,
                framebuffers: BTreeMap::new(),
                next_fb_id: 50,
                current_fb_id: None,
                current_width,
                current_height,
                cursor: CursorState::default(),
                magic: None,
                context_id: None,
                atomic: atomic::AtomicState::new(CRTC_ID, current_width, current_height),
                prop_blobs: BTreeMap::new(),
                next_blob_id: 100,
            }),
        }))
    }
}

struct PlatformBus;

impl Bus for PlatformBus {
    const NAME: &'static str = "platform";
    type Device = ();
    type MatchData = ();

    fn matches(&self, _dev: &Self::Device, _data: &Self::MatchData) -> bool {
        true
    }

    fn dev_attrs(&self) -> &'static [Attr<BusDevice<Self>>] {
        &[]
    }

    fn append_uevent_vars(
        &self,
        _dev: &BusDevice<Self>,
        vars: &mut UeventVars,
    ) -> aster_device::common::Result<()> {
        vars.add("MODALIAS", "platform:simple-framebuffer")
    }
}

struct SimpleDrmBusDriver;

impl Driver<PlatformBus> for SimpleDrmBusDriver {
    fn name(&self) -> &str {
        FIRMWARE_DRIVER_NAME
    }

    fn match_data(&self) -> &() {
        &()
    }

    fn suppress_bind_attrs(&self) -> bool {
        true
    }

    fn on_probe(&self, _dev: &Arc<BusDevice<PlatformBus>>) -> aster_device::common::Result<()> {
        Ok(())
    }

    fn dev_attrs(&self) -> &'static [Attr<BusDevice<PlatformBus>>] {
        &[]
    }
}

struct DrmClass;

impl Class for DrmClass {
    const NAME: &'static str = "drm";
    type Device = Dri;

    fn devnode(&self, dev: &ClassDevice<Self>) -> Option<DevNode> {
        Some(DevNode {
            path: Some(alloc::format!("dri/{}", dev.name()).into()),
            mode: Some(mkmod!(a+rw).bits()),
        })
    }

    fn dev_attrs(&self) -> &'static [Attr<ClassDevice<Self>>] {
        &[]
    }

    fn append_uevent_vars(
        &self,
        _dev: &ClassDevice<Self>,
        _vars: &mut UeventVars,
    ) -> aster_device::common::Result<()> {
        Ok(())
    }
}

type DrmClassDevice = ClassDevice<DrmClass>;

impl Device for DrmClassDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        DeviceId::new(
            MajorId::new(DRM_MAJOR),
            MinorId::new(self.payload().node.minor()),
        )
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        None
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        self.payload().open_handle()
    }
}

/// Installs a file the driver synthesized into the calling thread's file
/// table, returning the descriptor that names it.
fn install_file(file: Arc<dyn FileLike>, fd_flags: FdFlags) -> Result<i32> {
    let current_task = Task::current().ok_or_else(|| errno!(EAGAIN, "no current task"))?;
    let thread_local = current_task
        .as_thread_local()
        .ok_or_else(|| errno!(EAGAIN, "no thread-local storage"))?;
    let file_table = thread_local.borrow_file_table();
    Ok(file_table.lock_and_insert(file, fd_flags)?.into())
}

#[expect(dead_code)]
/// Creates a completed-fence descriptor in the calling thread's file table.
fn install_fence_file() -> Result<i32> {
    install_file(fence::new_signalled(), FdFlags::empty())
}

/// Reads a NUL-terminated debug name from userspace.
///
/// Bounded to the length the host's `CTX_CREATE` field can hold, so a client
/// cannot make the kernel walk an unbounded string.
fn read_user_debug_name(address: usize) -> Result<String> {
    const MAX_DEBUG_NAME: usize = 64;

    let mut buffer = [0u8; MAX_DEBUG_NAME];
    current_userspace!()
        .read_bytes(address, &mut buffer)
        .map_err(|_| errno!(EFAULT, "bad debug name pointer"))?;
    let length = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(MAX_DEBUG_NAME);
    Ok(String::from_utf8_lossy(&buffer[..length]).into_owned())
}

/// Returns the device-wide buffer pool, allocating it on first use.
///
/// The pool outlives any single file: buffers created through one open file
/// must stay valid when another file reaches them by name.
fn ensure_pool(objects: &mut GemObjects) -> Result<VmoHandle> {
    if let Some(pool) = objects.pool.as_ref() {
        return Ok(pool.clone_handle());
    }
    let pool = VmoOptions::new(DUMB_POOL_SIZE)
        .flags(VmoFlags::CONTIGUOUS)
        .alloc()?;
    if let Some(provider) = native_display_provider() {
        let seg = pool.contiguous_segment();
        provider.log_handoff_probe(NativePoolInfo {
            paddr: pool.paddr(),
            size: pool.size(),
            segment: seg,
        });
    }
    objects.pool = Some(pool.clone_handle());
    Ok(pool)
}

/// Base guest physical address of the device-wide pool.
fn pool_paddr(objects: &GemObjects) -> Result<Paddr> {
    objects
        .pool
        .as_ref()
        .and_then(|pool| pool.paddr())
        .ok_or_else(|| errno!(ENOMEM, "dumb buffer pool has no memory"))
}

/// Returns the object a handle in this file names.
fn object_for_handle(inner: &DriInner, handle: u32) -> Result<u32> {
    inner
        .handles
        .get(&handle)
        .copied()
        .ok_or_else(|| errno!(EINVAL, "unknown buffer handle"))
}

/// Drops one reference to an object, freeing it when the last one goes.
fn release_object(object_id: u32) {
    release_object_locked(&mut GEM_OBJECTS.lock(), object_id);
}

/// [`release_object`], against an object space the caller already holds.
///
/// Split out so the lifetime rules can be driven directly by a test: the
/// global is a `SpinLock` over exactly this type, and nothing in the rules
/// below needs a device, a pool or a file to be true.
fn release_object_locked(objects: &mut GemObjects, object_id: u32) {
    let Some(object) = objects.objects.get_mut(&object_id) else {
        return;
    };
    object.refs = object.refs.saturating_sub(1);
    if object.refs == 0 {
        let removed = objects.objects.remove(&object_id).unwrap();
        // A name is only a handle on an object that still exists.
        objects.names.retain(|_, named| *named != object_id);
        reclaim_span(objects, removed.offset, removed.size.align_up(PAGE_SIZE));
    }
}

/// Returns a freed page-aligned span `[offset, offset + len)` to the pool.
///
/// When no live GEM objects remain (e.g., after a compositor exits and drops
/// all its handles and framebuffers), the cursor resets to zero with zero
/// fragmentation. Otherwise, adjacent free spans are coalesced and only
/// reused once the bump cursor reaches [`DUMB_POOL_SIZE`], delaying reuse as
/// long as pool headroom remains.
fn reclaim_span(objects: &mut GemObjects, mut offset: usize, mut len: usize) {
    if objects.objects.is_empty() {
        objects.next_offset = 0;
        objects.free_spans.clear();
        return;
    }
    if len == 0 {
        return;
    }

    // Coalesce with an immediately preceding free span, if any.
    if let Some((&prev_off, &prev_len)) = objects.free_spans.range(..offset).next_back()
        && prev_off + prev_len == offset
    {
        objects.free_spans.remove(&prev_off);
        offset = prev_off;
        len += prev_len;
    }

    // Coalesce with an immediately following free span, if any.
    let next_off = offset + len;
    if let Some(next_len) = objects.free_spans.remove(&next_off) {
        len += next_len;
    }

    // If this coalesced span reaches the bump cursor, shrink the cursor back.
    if offset + len == objects.next_offset {
        objects.next_offset = offset;
    } else {
        objects.free_spans.insert(offset, len);
    }
}

/// Drops the reference every handle in `handles` holds.
///
/// This is the path a *closed file* takes, and it has to exist: a client is
/// entitled to name an object and let the descriptor's close be what gives the
/// reference back, which is what Linux's `drm_file_free()` does — it deletes
/// each handle through `drm_gem_handle_delete()`. `GEM_CLOSE` is the same
/// place by an explicit route. Without this, every object a client named
/// survives it for the device's lifetime, and since `GEM_OBJECTS` is
/// device-wide the next client pays for the last one's omission.
///
/// Takes the handle table rather than the file that owns it, because that is
/// all the rule needs: what makes it testable is that a handle table is a
/// `BTreeMap<u32, u32>` and a test can write one by hand.
fn release_handles_locked(objects: &mut GemObjects, handles: &BTreeMap<u32, u32>) {
    for object_id in handles.values() {
        release_object_locked(objects, *object_id);
    }
}

/// Drops the reference every framebuffer in `framebuffers` holds.
///
/// Framebuffers are per-file like handles, so a closed file owes them the same
/// accounting. They take their reference in `add_fb` and give it back in
/// `rm_fb`; a file that closes without calling `rm_fb` is not withdrawing
/// anything, so neither does this.
fn release_framebuffers_locked(
    objects: &mut GemObjects,
    framebuffers: &BTreeMap<u32, Framebuffer>,
) {
    for framebuffer in framebuffers.values() {
        release_object_locked(objects, framebuffer.object_id);
    }
}

/// Returns a copy of a GEM object by its device-wide id.
fn object_by_id(objects: &GemObjects, object_id: u32) -> Result<GemObject> {
    objects
        .objects
        .get(&object_id)
        .copied()
        .ok_or_else(|| errno!(EINVAL, "unknown GEM object"))
}

/// Carves a new object out of the device-wide pool, returning its id.
///
/// Shared by the 2D and 3D allocation paths so both reach the same pool and the
/// same id space. Handle numbering stays with the caller: a handle is a name
/// one open file gives an object, not a property of the object.
fn alloc_object(
    objects: &mut GemObjects,
    size: usize,
    pitch: u32,
    width: u32,
    height: u32,
    bpp: u32,
) -> Result<u32> {
    ensure_pool(objects)?;
    let offset = reserve_span(objects, size)?;

    let object_id = objects.next_object_id;
    objects.next_object_id += 1;
    objects.objects.insert(
        object_id,
        GemObject {
            offset,
            size,
            pitch,
            width,
            height,
            bpp,
            resource_id: None,
            refs: 1,
            gpu_rendered: false,
        },
    );
    Ok(object_id)
}

/// Reserves `size` page-aligned bytes at the pool cursor, returning the offset.
///
/// Split out of [`alloc_object`] so the accounting can be driven by a test:
/// `ensure_pool` allocates 64 MiB of contiguous memory, which is a lot to ask
/// of a test kernel, and none of the arithmetic here depends on the pool
/// existing. The cursor only ever grows — see [`DUMB_POOL_SIZE`] for why that
/// is a constraint rather than an oversight — so this is where the device's
/// cumulative-allocation ceiling is actually enforced.
fn reserve_span(objects: &mut GemObjects, size: usize) -> Result<usize> {
    let aligned_size = size
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n & !(PAGE_SIZE - 1))
        .ok_or_else(|| errno!(ENOMEM, "buffer size overflows"))?;
    if aligned_size > DUMB_POOL_SIZE {
        return Err(errno!(ENOMEM, "buffer pool is exhausted"));
    }

    let offset = objects.next_offset.align_up(PAGE_SIZE);
    if let Some(end) = offset.checked_add(aligned_size)
        && end <= DUMB_POOL_SIZE
    {
        objects.next_offset = end;
        return Ok(offset);
    }

    // Bump headroom exhausted: reuse the first coalesced free span that fits.
    let found = objects
        .free_spans
        .iter()
        .find(|&(_, &span_len)| span_len >= aligned_size)
        .map(|(&span_off, &span_len)| (span_off, span_len));
    if let Some((span_off, span_len)) = found {
        objects.free_spans.remove(&span_off);
        if span_len > aligned_size {
            objects
                .free_spans
                .insert(span_off + aligned_size, span_len - aligned_size);
        }
        return Ok(span_off);
    }

    Err(errno!(ENOMEM, "buffer pool is exhausted"))
}

/// Gives `object_id` a handle in this file, returning the handle.
fn name_object(inner: &mut DriInner, object_id: u32) -> u32 {
    let handle = inner.next_handle;
    inner.next_handle += 1;
    inner.handles.insert(handle, object_id);
    handle
}

impl DriHandle {
    fn no_virtgpu(&self) -> Result<()> {
        let _ = &self.context_operation;
        Err(errno!(ENODEV, "this DRM device has no virtio-gpu"))
    }

    fn create_dumb(&self, req: &DrmModeCreateDumb) -> Result<DrmModeCreateDumb> {
        if req.flags != 0 {
            return Err(errno!(EINVAL, "unsupported dumb buffer flags"));
        }
        let bytes_per_pixel = req.bpp.div_ceil(8);
        let pitch = req
            .width
            .checked_mul(bytes_per_pixel)
            .ok_or_else(|| errno!(EINVAL, "dumb buffer width overflows"))?;
        let size = (pitch as usize)
            .checked_mul(req.height as usize)
            .ok_or_else(|| errno!(EINVAL, "dumb buffer size overflows"))?;
        if size == 0 {
            return Err(errno!(EINVAL, "dumb buffer has zero size"));
        }

        let mut inner = self.inner.lock();
        let mut objects = GEM_OBJECTS.lock();
        let object_id = alloc_object(&mut objects, size, pitch, req.width, req.height, req.bpp)?;
        let handle = name_object(&mut inner, object_id);

        Ok(DrmModeCreateDumb {
            handle,
            pitch,
            size: size as u64,
            ..*req
        })
    }

    /// Drops this file's handle on an object.
    fn gem_close(&self, req: &DrmGemClose) -> Result<()> {
        let mut inner = self.inner.lock();
        if inner.cursor.uses_handle(req.handle) {
            return Err(errno!(EBUSY, "buffer is active as the cursor"));
        }
        let Some(object_id) = inner.handles.remove(&req.handle) else {
            return Err(errno!(EINVAL, "unknown GEM handle"));
        };
        drop(inner);
        release_object(object_id);
        Ok(())
    }

    fn virtgpu_getparam(&self, _req: &DrmVirtgpuGetparam) -> Result<()> {
        self.no_virtgpu()
    }

    fn virtgpu_get_caps(&self, _req: &DrmVirtgpuGetCaps) -> Result<()> {
        self.no_virtgpu()
    }

    fn virtgpu_context_init(&self, _req: &DrmVirtgpuContextInit) -> Result<()> {
        self.no_virtgpu()
    }

    fn virtgpu_map(&self, req: &DrmVirtgpuMap) -> Result<DrmVirtgpuMap> {
        let object_id = object_for_handle(&self.inner.lock(), req.handle)?;
        let object = object_by_id(&GEM_OBJECTS.lock(), object_id)?;
        Ok(DrmVirtgpuMap {
            offset: object.offset as u64,
            ..*req
        })
    }

    fn virtgpu_resource_create(
        &self,
        _req: &DrmVirtgpuResourceCreate,
    ) -> Result<DrmVirtgpuResourceCreate> {
        self.no_virtgpu()?;
        unreachable!()
    }

    fn virtgpu_resource_info(
        &self,
        req: &DrmVirtgpuResourceInfo,
    ) -> Result<DrmVirtgpuResourceInfo> {
        let inner = self.inner.lock();
        let objects = GEM_OBJECTS.lock();
        for (handle, object_id) in inner.handles.iter() {
            let Ok(object) = object_by_id(&objects, *object_id) else {
                continue;
            };
            if object.resource_id == Some(req.res_handle) {
                return Ok(DrmVirtgpuResourceInfo {
                    bo_handle: *handle,
                    res_handle: req.res_handle,
                    size: object.size as u32,
                    blob_mem: 0,
                });
            }
        }
        Err(errno!(EINVAL, "unknown 3D resource"))
    }

    fn virtgpu_transfer_3d(&self, _to_host: bool, _req: &DrmVirtgpuTransfer3d) -> Result<()> {
        self.no_virtgpu()
    }

    fn virtgpu_execbuffer(&self, _req: &DrmVirtgpuExecbuffer) -> Result<DrmVirtgpuExecbuffer> {
        self.no_virtgpu()?;
        unreachable!()
    }

    /// Names an object so another file can open it.
    fn gem_flink(&self, req: &DrmGemFlink) -> Result<DrmGemFlink> {
        let inner = self.inner.lock();
        let object_id = object_for_handle(&inner, req.handle)?;
        let mut objects = GEM_OBJECTS.lock();
        // An object already carrying a name keeps it, as in Linux: repeated
        // flinks of the same handle observe the same name.
        if let Some((name, _)) = objects.names.iter().find(|(_, named)| **named == object_id) {
            return Ok(DrmGemFlink {
                handle: req.handle,
                name: *name,
            });
        }
        let name = objects.next_name;
        objects.next_name = objects.next_name.saturating_add(1);
        objects.names.insert(name, object_id);
        Ok(DrmGemFlink {
            handle: req.handle,
            name,
        })
    }

    /// Takes a handle on a named object, which may have been created by
    /// another file.
    fn gem_open(&self, req: &DrmGemOpen) -> Result<DrmGemOpen> {
        let mut inner = self.inner.lock();
        let mut objects = GEM_OBJECTS.lock();
        let object_id = objects
            .names
            .get(&req.name)
            .copied()
            .ok_or_else(|| errno!(EINVAL, "unknown GEM name"))?;
        let object = objects
            .objects
            .get_mut(&object_id)
            .ok_or_else(|| errno!(EINVAL, "unknown GEM object"))?;
        object.refs = object.refs.saturating_add(1);
        let size = object.size;
        let handle = inner.next_handle;
        inner.next_handle = inner.next_handle.saturating_add(1);
        inner.handles.insert(handle, object_id);
        Ok(DrmGemOpen {
            name: req.name,
            handle,
            size: size as u64,
        })
    }

    /// Imports the dma-buf a descriptor names as a handle in this file.
    ///
    /// A descriptor that names anything else — a regular file, a socket, a
    /// dma-buf exported by some other device — is refused rather than
    /// reinterpreted. The only handle this driver can mint is one onto its own
    /// pool, so accepting a stranger's descriptor would produce a handle that
    /// resolves to bytes the caller never had.
    fn prime_fd_to_handle(&self, fd: i32) -> Result<u32> {
        let dmabuf = crate::device::dmabuf::import_fd(fd)?;
        prime::fd_to_handle(self, &dmabuf)
    }

    fn map_dumb(&self, req: &DrmModeMapDumb) -> Result<DrmModeMapDumb> {
        let object_id = object_for_handle(&self.inner.lock(), req.handle)?;
        let object = object_by_id(&GEM_OBJECTS.lock(), object_id)?;
        Ok(DrmModeMapDumb {
            offset: object.offset as u64,
            ..*req
        })
    }

    fn destroy_dumb(&self, req: &DrmModeDestroyDumb) -> Result<()> {
        let _cursor_operation = self.cursor_operation.lock();
        let mut inner = self.inner.lock();
        if inner.cursor.uses_handle(req.handle) {
            return Err(errno!(EBUSY, "dumb buffer is active as the cursor"));
        }
        let Some(object_id) = inner.handles.remove(&req.handle) else {
            return Err(errno!(EINVAL, "unknown dumb buffer handle"));
        };
        drop(inner);
        release_object(object_id);
        Ok(())
    }

    /// Registers a framebuffer, which is a *view* of a buffer rather than a
    /// restatement of how that buffer was allocated.
    ///
    /// This used to require the request's geometry to equal the buffer's, which
    /// only held while every buffer came from `MODE_CREATE_DUMB`. A buffer now
    /// also arrives through `VIRTGPU_RESOURCE_CREATE`, where there is no bpp to
    /// record — a 3D resource is described by a format, not by bits per pixel —
    /// so that object carries `bpp == 0` and an exact comparison rejects Xorg's
    /// `drmModeAddFB(..., depth 24, bpp 32, ...)` for a buffer that is in fact
    /// the right one. The client then retries forever: `glxinfo` issues the same
    /// `ADDFB` with the same argument hundreds of times and never reaches a
    /// renderer. Linux does not compare against the allocation either; it
    /// checks that the format is one the device can scan out and that the
    /// buffer is large enough for the geometry asked for. This is that check.
    fn add_fb(&self, req: &DrmModeFbCmd) -> Result<u32> {
        let mut inner = self.inner.lock();
        let object_id = object_for_handle(&inner, req.handle)?;
        let fb_id = inner.next_fb_id;

        // A row has to fit in the pitch, and the rows have to fit in the
        // buffer. Checked before the reference is taken, so a framebuffer that
        // is refused does not leave one behind.
        let mut objects = GEM_OBJECTS.lock();
        let object = objects
            .objects
            .get_mut(&object_id)
            .ok_or_else(|| errno!(EINVAL, "unknown GEM object"))?;
        let bytes_per_pixel = u64::from(req.bpp).div_ceil(8);
        let minimum_pitch = u64::from(req.width)
            .checked_mul(bytes_per_pixel)
            .ok_or_else(|| errno!(EINVAL, "framebuffer width overflows"))?;
        let span = u64::from(req.pitch)
            .checked_mul(u64::from(req.height))
            .ok_or_else(|| errno!(EINVAL, "framebuffer height overflows"))?;
        if u64::from(req.pitch) < minimum_pitch || span > object.size as u64 {
            return Err(errno!(EINVAL, "framebuffer does not fit its buffer"));
        }

        // The framebuffer takes its own reference, as Linux's `drm_framebuffer`
        // does. Without one it names an object that any later `GEM_CLOSE` or
        // `MODE_DESTROY_DUMB` on the same buffer silently retires, and the
        // client's next `SETCRTC` or page flip fails with `EINVAL` on a
        // framebuffer that still exists and was never withdrawn — a failure
        // that says nothing about what actually happened.
        object.refs = object.refs.saturating_add(1);

        let pixel_format = match (req.bpp, req.depth) {
            (16, _) => u32::from_le_bytes(*b"RG16"),
            (32, 32) => u32::from_le_bytes(*b"AR24"),
            _ => u32::from_le_bytes(*b"XR24"),
        };
        inner.next_fb_id += 1;
        inner.framebuffers.insert(
            fb_id,
            Framebuffer {
                object_id,
                width: req.width,
                height: req.height,
                pitch: req.pitch,
                pixel_format,
                flags: 0,
            },
        );
        Ok(fb_id)
    }

    fn add_fb2(&self, req: &DrmModeFbCmd2) -> Result<u32> {
        // Accept standard 32-bit RGBX/RGBA/BGRX/BGRA and 16-bit RGB565 FourCCs.
        const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
        const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
        const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
        const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
        const DRM_FORMAT_RGB565: u32 = u32::from_le_bytes(*b"RG16");
        const DRM_MODE_FB_MODIFIERS: u32 = 1 << 1;

        let (bpp, depth) = match req.pixel_format {
            DRM_FORMAT_XRGB8888 | DRM_FORMAT_XBGR8888 => (32, 24),
            DRM_FORMAT_ARGB8888 | DRM_FORMAT_ABGR8888 => (32, 32),
            DRM_FORMAT_RGB565 => (16, 16),
            _ => return Err(errno!(EINVAL, "unsupported DRM pixel_format FourCC")),
        };
        if (req.flags & DRM_MODE_FB_MODIFIERS) != 0 && req.modifier[0] != 0 {
            return Err(errno!(EINVAL, "unsupported DRM framebuffer modifier"));
        }
        if req.offsets[0] != 0 {
            return Err(errno!(
                EINVAL,
                "non-zero DRM framebuffer plane offset unsupported"
            ));
        }
        let legacy = DrmModeFbCmd {
            fb_id: 0,
            width: req.width,
            height: req.height,
            pitch: req.pitches[0],
            bpp,
            depth,
            handle: req.handles[0],
        };
        let fb_id = self.add_fb(&legacy)?;
        if let Some(fb) = self.inner.lock().framebuffers.get_mut(&fb_id) {
            fb.pixel_format = req.pixel_format;
            fb.flags = req.flags & DRM_MODE_FB_MODIFIERS;
        }
        Ok(fb_id)
    }

    fn get_fb2(&self, req: &DrmModeFbCmd2) -> Result<DrmModeFbCmd2> {
        let inner = self.inner.lock();
        let Some(fb) = inner.framebuffers.get(&req.fb_id) else {
            return Err(errno!(ENOENT, "unknown DRM framebuffer id"));
        };
        let handle = inner
            .handles
            .iter()
            .find_map(|(&h, &obj)| (obj == fb.object_id).then_some(h))
            .unwrap_or(0);
        let mut out = DrmModeFbCmd2::new_zeroed();
        out.fb_id = req.fb_id;
        out.width = fb.width;
        out.height = fb.height;
        out.pixel_format = fb.pixel_format;
        out.flags = fb.flags;
        out.handles[0] = handle;
        out.pitches[0] = fb.pitch;
        Ok(out)
    }

    fn rm_fb(&self, fb_id: u32) -> Result<()> {
        let mut inner = self.inner.lock();
        let Some(framebuffer) = inner.framebuffers.remove(&fb_id) else {
            return Err(errno!(EINVAL, "unknown framebuffer id"));
        };
        if inner.current_fb_id == Some(fb_id) {
            inner.current_fb_id = None;
        }
        drop(inner);
        // The reference `add_fb` took. Until this runs the buffer is alive
        // whether or not the handle it was made from still is, which is the
        // point of holding it.
        release_object(framebuffer.object_id);
        Ok(())
    }

    fn set_crtc(&self, req: &DrmModeCrtc) -> Result<()> {
        if req.crtc_id != CRTC_ID {
            return Err(errno!(EINVAL, "unknown crtc id"));
        }

        // fb_id == 0 disables the CRTC; we keep the current scanout.
        if req.fb_id == 0 {
            return Ok(());
        }

        self.present_fb(req.fb_id)
    }

    /// Presents a framebuffer on the scanout, making its pixels visible.
    ///
    /// Shared by `MODE_SETCRTC`, `MODE_PAGE_FLIP`, and `MODE_DIRTYFB`: all three
    /// ultimately make a framebuffer visible, and none of them can assume the
    /// display already has the pixels. On virtio-gpu the host only pulls fresh
    /// pixels during `TRANSFER_TO_HOST_2D` + `FLUSH`, so a guest-side mmap write
    /// alone is never seen; on the firmware framebuffer nothing reads the pool
    /// until it is copied into the scanout. Presenting in full is therefore the
    /// only correct default, and each backend decides what that costs.
    /// Builds the scanout buffer that a registered framebuffer names.
    fn scanout_buffer(&self, fb_id: u32) -> Result<(ScanoutBuffer, u32, u32)> {
        let inner = self.inner.lock();
        let fb = inner
            .framebuffers
            .get(&fb_id)
            .ok_or_else(|| errno!(EINVAL, "unknown framebuffer id"))?;
        let objects = GEM_OBJECTS.lock();
        let object = object_by_id(&objects, fb.object_id)?;
        // The pool itself is handed over, not its address: a backend that
        // copies pixels needs the memory, and only the virtio one can make do
        // with where it physically is.
        let pool = objects
            .pool
            .as_ref()
            .ok_or_else(|| errno!(ENOMEM, "no dumb buffer pool"))?;
        let pitch = if fb.pitch != 0 {
            fb.pitch
        } else {
            object.pitch
        };
        let buffer = ScanoutBuffer::new(
            pool.clone_handle(),
            object.offset,
            pitch as usize,
            object.size as u32,
            fb.width,
            fb.height,
        )
        .with_gpu_rendered(object.gpu_rendered);
        Ok((buffer, fb.width, fb.height))
    }

    /// Records which framebuffer the scanout is now showing.
    fn note_current_scanout(&self, fb_id: u32, width: u32, height: u32) {
        let mut inner = self.inner.lock();
        inner.current_fb_id = Some(fb_id);
        inner.current_width = width;
        inner.current_height = height;
    }

    /// Queues a DRM event for this file and marks it readable.
    fn queue_event(&self, event: DrmEventVblank) {
        self.event_queue.lock().extend(event.encode());
        self.events.notify(IoEvents::IN);
    }

    /// `DRM_IOCTL_WAIT_VBLANK`: report the scanout sequence, or wait for it to
    /// reach a target. `DRM_VBLANK_EVENT` turns the request into a queued
    /// `DRM_EVENT_VBLANK` instead of a wait.
    fn wait_vblank(&self, cmd: ioctl_defs::WaitVblank) -> Result<i32> {
        let mut req = cmd.read()?;
        if req.type_ & !(VBLANK_ABSOLUTE | VBLANK_EVENT) != 0 {
            return Err(errno!(
                EINVAL,
                "only CRTC 0 relative/absolute waits and event requests are supported"
            ));
        }

        let (current, time) = vblank_now();
        if req.type_ & VBLANK_EVENT != 0 {
            self.queue_event(DrmEventVblank::new(
                DRM_EVENT_VBLANK,
                req.value1,
                time,
                current,
            ));
            write_vblank_reply(&mut req, current, time);
            cmd.write(&req)?;
            return Ok(0);
        }

        let target = if req.type_ & VBLANK_ABSOLUTE != 0 {
            req.sequence
        } else {
            current.wrapping_add(req.sequence)
        };
        wait_for_vblank(target);

        let (sequence, time) = vblank_now();
        write_vblank_reply(&mut req, sequence, time);
        cmd.write(&req)?;
        Ok(0)
    }

    fn present_fb(&self, fb_id: u32) -> Result<()> {
        let (buffer, width, height) = self.scanout_buffer(fb_id)?;
        self.display.scanout.present_framebuffer(buffer)?;
        self.note_current_scanout(fb_id, width, height);
        note_vblank();
        Ok(())
    }

    fn get_property(
        &self,
        mut req: atomic::DrmModeGetProperty,
    ) -> Result<atomic::DrmModeGetProperty> {
        let Some(spec) = atomic::prop_spec(req.prop_id) else {
            return Err(errno!(ENOENT, "unknown DRM property id"));
        };
        let cap_values = req.count_values as usize;
        let cap_enums = req.count_enum_blobs as usize;
        req.flags = spec.flags;
        req.name = [0u8; 32];
        let name_len = spec.name.len().min(31);
        req.name[..name_len].copy_from_slice(&spec.name[..name_len]);
        req.count_values = spec.values.len() as u32;
        req.count_enum_blobs = spec.enums.len() as u32;
        if req.values_ptr != 0 && cap_values > 0 {
            let n = cap_values.min(spec.values.len());
            for (i, &val) in spec.values[..n].iter().enumerate() {
                current_userspace!()
                    .write_val(req.values_ptr as usize + i * size_of::<u64>(), &val)?;
            }
        }
        if req.enum_blob_ptr != 0 && cap_enums > 0 {
            let n = cap_enums.min(spec.enums.len());
            for (i, &(val, ename)) in spec.enums[..n].iter().enumerate() {
                let mut entry = atomic::DrmModePropertyEnum::default();
                entry.value = val;
                let elen = ename.len().min(31);
                entry.name[..elen].copy_from_slice(&ename[..elen]);
                current_userspace!().write_val(
                    req.enum_blob_ptr as usize + i * size_of::<atomic::DrmModePropertyEnum>(),
                    &entry,
                )?;
            }
        }
        Ok(req)
    }

    fn obj_get_properties(
        &self,
        mut req: DrmModeObjGetProperties,
    ) -> Result<DrmModeObjGetProperties> {
        let cursor_plane_id = self.display.cursor.as_ref().map(|_| CURSOR_PLANE_ID);
        let props = {
            let inner = self.inner.lock();
            inner
                .atomic
                .properties_for(
                    req.obj_type,
                    req.obj_id,
                    CRTC_ID,
                    CONNECTOR_ID,
                    PLANE_ID,
                    cursor_plane_id,
                    inner.current_fb_id,
                )
                .ok_or_else(|| errno!(ENOENT, "unknown KMS object"))?
        };
        let cap = req.count_props as usize;
        req.count_props = props.len() as u32;
        if req.props_ptr != 0 && req.prop_values_ptr != 0 && cap > 0 {
            let n = cap.min(props.len());
            for (i, &(pid, pval)) in props[..n].iter().enumerate() {
                current_userspace!()
                    .write_val(req.props_ptr as usize + i * size_of::<u32>(), &pid)?;
                current_userspace!()
                    .write_val(req.prop_values_ptr as usize + i * size_of::<u64>(), &pval)?;
            }
        }
        Ok(req)
    }

    fn set_object_property(&self, obj_id: u32, prop_id: u32, value: u64) -> Result<()> {
        let cursor_plane_id = self.display.cursor.as_ref().map(|_| CURSOR_PLANE_ID);
        let mut inner = self.inner.lock();
        let mut staged = inner.atomic;
        staged.stage_property(
            obj_id,
            prop_id,
            value,
            CRTC_ID,
            CONNECTOR_ID,
            PLANE_ID,
            cursor_plane_id,
            |fb_id| inner.framebuffers.contains_key(&fb_id),
            |blob_id| inner.prop_blobs.contains_key(&blob_id),
        )?;
        inner.atomic = staged;
        Ok(())
    }

    fn create_prop_blob(
        &self,
        mut req: atomic::DrmModeCreateBlob,
    ) -> Result<atomic::DrmModeCreateBlob> {
        let len = req.length as usize;
        if len == 0 || len > atomic::MAX_PROP_BLOB_LEN {
            return Err(errno!(EINVAL, "invalid DRM property blob length"));
        }
        let mut buf = vec![0u8; len];
        current_userspace!().read_bytes(req.data as usize, &mut buf)?;
        let mut inner = self.inner.lock();
        let blob_id = inner.next_blob_id;
        inner.next_blob_id += 1;
        inner.prop_blobs.insert(blob_id, buf);
        req.blob_id = blob_id;
        Ok(req)
    }

    fn get_prop_blob(&self, mut req: atomic::DrmModeGetBlob) -> Result<atomic::DrmModeGetBlob> {
        let data = {
            let inner = self.inner.lock();
            inner
                .prop_blobs
                .get(&req.blob_id)
                .cloned()
                .ok_or_else(|| errno!(ENOENT, "unknown DRM property blob"))?
        };
        let cap = req.length as usize;
        req.length = data.len() as u32;
        if req.data != 0 && cap >= data.len() {
            current_userspace!().write_bytes(req.data as usize, &data)?;
        }
        Ok(req)
    }

    fn destroy_prop_blob(&self, req: &atomic::DrmModeDestroyBlob) -> Result<()> {
        let mut inner = self.inner.lock();
        if inner.prop_blobs.remove(&req.blob_id).is_none() {
            return Err(errno!(ENOENT, "unknown DRM property blob"));
        }
        if inner.atomic.crtc_mode_id == u64::from(req.blob_id) {
            inner.atomic.crtc_mode_id = 0;
        }
        Ok(())
    }

    fn atomic_commit(&self, req: &atomic::DrmModeAtomic) -> Result<()> {
        let allowed_flags = atomic::DRM_MODE_ATOMIC_TEST_ONLY
            | atomic::DRM_MODE_ATOMIC_NONBLOCK
            | atomic::DRM_MODE_ATOMIC_ALLOW_MODESET
            | PAGE_FLIP_EVENT;
        if (req.flags & !allowed_flags) != 0 || req.reserved != 0 {
            return Err(errno!(EINVAL, "unsupported DRM atomic flags"));
        }
        let count_objs = req.count_objs as usize;
        if count_objs > atomic::MAX_ATOMIC_OBJS {
            return Err(errno!(EINVAL, "too many objects in DRM atomic commit"));
        }
        let mut objs = vec![0u32; count_objs];
        let mut counts = vec![0u32; count_objs];
        for i in 0..count_objs {
            objs[i] =
                current_userspace!().read_val(req.objs_ptr as usize + i * size_of::<u32>())?;
            counts[i] = current_userspace!()
                .read_val(req.count_props_ptr as usize + i * size_of::<u32>())?;
        }
        let total_props: usize = counts.iter().map(|&c| c as usize).sum();
        if total_props > atomic::MAX_ATOMIC_PROPS {
            return Err(errno!(EINVAL, "too many properties in DRM atomic commit"));
        }
        let mut updates = Vec::with_capacity(total_props);
        let mut prop_idx = 0usize;
        for (obj_i, &obj_id) in objs.iter().enumerate() {
            for _ in 0..counts[obj_i] {
                let prop_id: u32 = current_userspace!()
                    .read_val(req.props_ptr as usize + prop_idx * size_of::<u32>())?;
                let prop_val: u64 = current_userspace!()
                    .read_val(req.prop_values_ptr as usize + prop_idx * size_of::<u64>())?;
                updates.push((obj_id, prop_id, prop_val));
                prop_idx += 1;
            }
        }

        let cursor_plane_id = self.display.cursor.as_ref().map(|_| CURSOR_PLANE_ID);
        let (mut staged, prev_atomic, damage_blob, had_scanout) = {
            let inner = self.inner.lock();
            let prev = inner.atomic;
            let mut st = prev;
            st.plane_fb_damage_clips = 0;
            for &(obj_id, prop_id, prop_val) in &updates {
                st.stage_property(
                    obj_id,
                    prop_id,
                    prop_val,
                    CRTC_ID,
                    CONNECTOR_ID,
                    PLANE_ID,
                    cursor_plane_id,
                    |fb_id| inner.framebuffers.contains_key(&fb_id),
                    |blob_id| inner.prop_blobs.contains_key(&blob_id),
                )?;
            }
            let damage_blob = if st.plane_fb_damage_clips != 0 {
                inner
                    .prop_blobs
                    .get(&(st.plane_fb_damage_clips as u32))
                    .cloned()
            } else {
                None
            };
            let had_scanout = inner.current_fb_id.is_some();
            (st, prev, damage_blob, had_scanout)
        };

        if (req.flags & atomic::DRM_MODE_ATOMIC_TEST_ONLY) != 0 {
            return Ok(());
        }

        // Apply atomic cursor plane updates directly via EIC7700 hardware cursor.
        let cursor_changed = staged.cursor_fb_id != prev_atomic.cursor_fb_id
            || staged.cursor_crtc_x != prev_atomic.cursor_crtc_x
            || staged.cursor_crtc_y != prev_atomic.cursor_crtc_y
            || staged.cursor_crtc_id != prev_atomic.cursor_crtc_id;
        if cursor_changed && self.display.cursor.is_some() {
            let x = staged.cursor_crtc_x as i32;
            let y = staged.cursor_crtc_y as i32;
            let cursor_req = if staged.cursor_fb_id != 0 && staged.cursor_crtc_id != 0 {
                let handle = {
                    let inner = self.inner.lock();
                    inner
                        .framebuffers
                        .get(&(staged.cursor_fb_id as u32))
                        .and_then(|fb| {
                            inner
                                .handles
                                .iter()
                                .find(|&(_, &oid)| oid == fb.object_id)
                                .map(|(&h, _)| h)
                        })
                        .unwrap_or(0)
                };
                if handle != 0 {
                    const MODE_CURSOR_MOVE: u32 = 0x02;
                    Some(DrmModeCursor2 {
                        flags: MODE_CURSOR_BO | MODE_CURSOR_MOVE,
                        crtc_id: CRTC_ID,
                        x,
                        y,
                        width: 64,
                        height: 64,
                        handle,
                        hot_x: 0,
                        hot_y: 0,
                    })
                } else {
                    None
                }
            } else {
                Some(DrmModeCursor2 {
                    flags: MODE_CURSOR_BO,
                    crtc_id: CRTC_ID,
                    x,
                    y,
                    width: 64,
                    height: 64,
                    handle: 0,
                    hot_x: 0,
                    hot_y: 0,
                })
            };
            if let Some(creq) = cursor_req {
                let _ = self.update_cursor(creq);
            }
        }

        let primary_changed = staged.plane_fb_id != prev_atomic.plane_fb_id
            || staged.crtc_active != prev_atomic.crtc_active
            || damage_blob.is_some()
            || !cursor_changed;
        if primary_changed && staged.crtc_active != 0 && staged.plane_fb_id != 0 {
            let fb_id = staged.plane_fb_id as u32;
            let mut used_damage = false;
            if had_scanout
                && let Some(blob) = damage_blob.as_ref()
                && !blob.is_empty()
                && blob.len().is_multiple_of(size_of::<atomic::DrmModeRect>())
            {
                let (buffer, width, height) = self.scanout_buffer(fb_id)?;
                let mut damage = Vec::new();
                for chunk in blob.chunks_exact(size_of::<atomic::DrmModeRect>()) {
                    let rect = atomic::DrmModeRect::from_bytes(chunk);
                    let x1 = rect.x1.clamp(0, width as i32) as u32;
                    let y1 = rect.y1.clamp(0, height as i32) as u32;
                    let x2 = rect.x2.clamp(0, width as i32) as u32;
                    let y2 = rect.y2.clamp(0, height as i32) as u32;
                    if x1 < x2 && y1 < y2 {
                        damage.push(DamageRect::new(x1, y1, x2, y2, width, height)?);
                    }
                }
                if !damage.is_empty() {
                    self.display.scanout.dirty_framebuffer(buffer, &damage)?;
                    self.note_current_scanout(fb_id, width, height);
                    note_vblank();
                    used_damage = true;
                }
            }
            if !used_damage {
                self.present_fb(fb_id)?;
            }
        }
        // Linux DRM resets FB_DAMAGE_CLIPS to 0 after each atomic commit.
        staged.plane_fb_damage_clips = 0;
        self.inner.lock().atomic = staged;

        if (req.flags & PAGE_FLIP_EVENT) != 0 {
            let (sequence, time) = vblank_now();
            self.queue_event(DrmEventVblank::new(
                DRM_EVENT_FLIP_COMPLETE,
                req.user_data,
                time,
                sequence,
            ));
        }
        Ok(())
    }

    /// Re-presents only the regions the client says it changed.
    ///
    /// `MODE_DIRTYFB` is how a client that has already presented a frame says
    /// "this part of it moved". On virtio-gpu that is the same full transfer
    /// either way — the host command has no sub-rectangle form — so the
    /// backend's default re-presents everything. On the firmware backend the
    /// copy is the CPU's, and one cursor-sized rectangle against a whole
    /// 1920x1080 frame is the difference between a pointer that moves freely
    /// and one that visibly lags.
    fn dirty_fb(&self, fb_id: u32, clips: &[DrmClipRect]) -> Result<()> {
        let (buffer, width, height) = self.scanout_buffer(fb_id)?;
        // Validated against the framebuffer they address, because the backends
        // index with these: a rectangle reaching past the buffer would be an
        // out-of-range slice, not a wrong picture.
        let mut damage = Vec::with_capacity(clips.len());
        for clip in clips {
            damage.push(DamageRect::new(
                u32::from(clip.x1),
                u32::from(clip.y1),
                u32::from(clip.x2),
                u32::from(clip.y2),
                width,
                height,
            )?);
        }

        self.display.scanout.dirty_framebuffer(buffer, &damage)?;
        self.note_current_scanout(fb_id, width, height);
        note_vblank();
        Ok(())
    }

    fn update_cursor(&self, request: DrmModeCursor2) -> Result<()> {
        // Refused before anything else, because there is no cursor to program
        // and no honest way to report success. A client that is told the
        // hardware accepted a cursor will not draw one itself, so the pointer
        // would simply vanish; an error is what lets it fall back to a software
        // cursor. The firmware backend is the case this exists for.
        let Some(cursor) = self.display.cursor.as_ref() else {
            return Err(errno!(EOPNOTSUPP, "this display has no hardware cursor"));
        };

        let _cursor_operation = self.cursor_operation.lock();
        let (update, position, backing) = {
            let inner = self.inner.lock();
            let buffer = if request.flags & MODE_CURSOR_BO != 0 && request.handle != 0 {
                object_for_handle(&inner, request.handle)
                    .ok()
                    .and_then(|object_id| object_by_id(&GEM_OBJECTS.lock(), object_id).ok())
                    .map(|object| CursorBuffer {
                        width: object.width,
                        height: object.height,
                        pitch: object.pitch,
                        bpp: object.bpp,
                        size: object.size,
                    })
            } else {
                None
            };
            let update = validate_cursor(request, buffer, CRTC_ID)
                .map_err(|_| errno!(EINVAL, "invalid cursor request"))?;
            let position = inner.cursor.position_for(update);
            let backing = match update.image {
                Some(CursorImage::Buffer {
                    handle,
                    width,
                    height,
                    hot_x,
                    hot_y,
                }) => {
                    let object_id = object_for_handle(&inner, handle)?;
                    let objects = GEM_OBJECTS.lock();
                    let object = object_by_id(&objects, object_id)?;
                    let pool = objects
                        .pool
                        .as_ref()
                        .ok_or_else(|| errno!(ENOMEM, "no dumb buffer pool"))?;
                    let size = u32::try_from(object.size)
                        .map_err(|_| errno!(EINVAL, "cursor buffer is too large"))?;
                    Some(CursorScanoutBuffer::new(
                        pool.clone_handle(),
                        object.offset,
                        size,
                        CursorGeometry {
                            width,
                            height,
                            hot_x,
                            hot_y,
                        },
                        position,
                    ))
                }
                _ => None,
            };
            (update, position, backing)
        };

        let resource_id = match update.image {
            Some(CursorImage::Buffer { .. }) => {
                let buffer =
                    backing.ok_or_else(|| errno!(EINVAL, "cursor buffer has no backing"))?;
                Some(cursor.update_cursor(buffer)?)
            }
            Some(CursorImage::Hide) => {
                cursor.hide_cursor(position.x, position.y)?;
                None
            }
            None => {
                cursor.move_cursor(position.x, position.y)?;
                None
            }
        };

        self.inner.lock().cursor.commit(update, resource_id);
        Ok(())
    }

    fn get_crtc(&self, req: &DrmModeCrtc) -> Result<DrmModeCrtc> {
        if req.crtc_id != CRTC_ID {
            return Err(errno!(EINVAL, "unknown crtc id"));
        }
        let inner = self.inner.lock();
        Ok(DrmModeCrtc {
            crtc_id: CRTC_ID,
            fb_id: inner.current_fb_id.unwrap_or(0),
            mode_valid: 1,
            mode: build_mode(inner.current_width, inner.current_height),
            ..Default::default()
        })
    }
}

impl Drop for DriHandle {
    fn drop(&mut self) {
        let _ = self.inner.lock().context_id.take();

        let _cursor_operation = self.cursor_operation.lock();
        let (resource_id, position) = {
            let inner = self.inner.lock();
            (inner.cursor.resource_id, inner.cursor.position)
        };
        if let (Some(resource_id), Some(cursor)) = (resource_id, self.display.cursor.as_ref()) {
            let _ = cursor.clear_cursor(resource_id, position.x, position.y);
        }

        // Every handle this file named drops its reference, the way Linux's
        // `drm_file_free()` does for each of them. `GEM_CLOSE` reaches the same
        // place by an explicit route; this is the implicit one, and a client
        // that never calls it has not leaked by intent — a descriptor's close
        // is a legitimate way to give the references back. Skipping it left
        // every object the file named alive for the device's lifetime, and
        // `GEM_OBJECTS` is device-wide, so the next client inherited it.
        //
        // Lock order is the documented one: `cursor_operation` is still held,
        // then `inner`, then `GEM_OBJECTS` — the same order `MODE_CURSOR` takes
        // them in, so this cannot invert against it.
        let inner = self.inner.lock();
        let mut objects = GEM_OBJECTS.lock();
        release_handles_locked(&mut objects, &inner.handles);
        release_framebuffers_locked(&mut objects, &inner.framebuffers);
    }
}

impl Pollable for DriHandle {
    /// Reports this descriptor ready only when the driver has an event for it.
    ///
    /// Linux's `drm_poll` returns `EPOLLIN | EPOLLRDNORM` for a file with a
    /// queued event and nothing otherwise — never `EPOLLOUT`. Saying
    /// `mask & IoEvents::OUT` instead, as this did, claims the descriptor is
    /// writable at all times, and `epoll` always requests `EPOLLOUT` when the
    /// caller asks for it. A level-triggered readiness that can never be
    /// cleared makes `epoll_wait` return immediately, every time: the caller
    /// is not waiting, it is spinning, and it never gets to the work it was
    /// woken to do.
    ///
    /// That is what the X server does here. It watches this descriptor for
    /// display events, spins on the always-writable answer, and never services
    /// its clients again — a `glxinfo` left blocked on the X socket with the
    /// server apparently alive.
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.events.poll_with(mask, poller, || {
            if self.event_queue.lock().is_empty() {
                IoEvents::empty()
            } else {
                IoEvents::IN
            }
        })
    }
}

impl FileOps for DriHandle {
    fn read_at(
        &self,
        _offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let mut queue = self.event_queue.lock();
        if queue.is_empty() {
            return Err(errno!(EAGAIN, "no DRM events are pending"));
        }
        let count = writer.avail().min(queue.len());
        let mut bytes = Vec::with_capacity(count);
        for _ in 0..count {
            bytes.push(queue.pop_front().unwrap());
        }
        drop(queue);
        writer.write_fallible(&mut VmReader::from(bytes.as_slice()))?;
        Ok(count)
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Ok(0)
    }
}

impl PerOpenFileOps for DriHandle {
    /// Declares that this per-open object is an audited SCM_RIGHTS leaf.
    ///
    /// The default is `false` and must stay that way: a per-open device object
    /// may retain another [`FileLike`], and passing its descriptor to another
    /// process would then keep a file description alive behind the sender's
    /// back. So the default is overridden only where the fields have been
    /// checked, and here they have:
    ///
    /// - `node`, `DriNode` -- an enum, no ownership
    /// - `gpu`, `Arc<GpuDevice>` -- the device, not a file
    /// - `context_operation`, `cursor_operation`, `Mutex<()>`
    /// - `events`, `Pollee`
    /// - `inner`, `SpinLock<DriInner>`, whose fields are `BTreeMap<u32, u32>`,
    ///   `BTreeMap<u32, Framebuffer>` (`Framebuffer` is three `u32`s), two
    ///   `Option<u32>` and a `CursorState` (`Option<u32>`, `Option<u32>`,
    ///   `CursorPosition` -- the type is `Copy`).
    ///
    /// Nothing can hold a file description, so a client that receives this
    /// descriptor holds exactly what it was handed.
    ///
    /// This matters because it is how a GL client is given the DRM device at
    /// all: `glamor_dri3_open_client` opens the node and the reply carries the
    /// descriptor over the X socket. A DRM *dma-buf* was given the same
    /// treatment for the same reason; the device node itself was not, so a
    /// descriptor for it classified as `Unsupported` and the whole `sendmsg`
    /// was refused.
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn mappable(&self, _request: FileMmapRequest) -> Result<MappableObject<'_>> {
        let objects = GEM_OBJECTS.lock();
        let pool = objects
            .pool
            .as_ref()
            .ok_or_else(|| errno!(ENODEV, "no dumb buffer has been created yet"))?;
        Ok(MappableObject::Vmo(pool.clone_handle()))
    }

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        use ioctl_defs::*;

        // A render node withholds everything that acts on the display, so the
        // check comes before the request is decoded: a refused ioctl must not
        // be able to reach the handlers at all.
        if self.node == DriNode::Render && !is_render_allowed(raw_ioctl) {
            return Err(errno!(EACCES, "ioctl is not permitted on the render node"));
        }

        // `RMFB` passes its argument by value, so it cannot go through the typed
        // dispatch below.
        if raw_ioctl.cmd() == MODE_RMFB_CMD {
            self.rm_fb(raw_ioctl.arg() as u32)?;
            return Ok(0);
        }

        let traced_command = raw_ioctl.cmd();
        if DRI_TRACE.load(Ordering::Relaxed) {
            ostd::error!(
                "DRI_IOCTL cmd={:#010x} arg={:#x}",
                raw_ioctl.cmd(),
                raw_ioctl.arg()
            );
        }

        let result: Result<i32> = dispatch_ioctl!(match raw_ioctl {
            cmd @ GetVersion => {
                let mut version = cmd.read()?;
                version.version_major = 0;
                version.version_minor = 1;
                version.version_patchlevel = 0;
                copy_field(version.name, &mut version.name_len, self.display.name)?;
                copy_field(version.date, &mut version.date_len, DRIVER_DATE)?;
                copy_field(version.desc, &mut version.desc_len, DRIVER_DESC)?;
                cmd.write(&version)?;
                Ok(0)
            }
            cmd @ GetCap => {
                let mut cap = cmd.read()?;
                cap.value = match cap.capability {
                    DRM_CAP_DUMB_BUFFER => 1,
                    DRM_CAP_DUMB_PREFERRED_DEPTH => 24,
                    DRM_CAP_DUMB_PREFER_SHADOW => 0,
                    DRM_CAP_PRIME => DRM_PRIME_CAP_IMPORT | DRM_PRIME_CAP_EXPORT,
                    DRM_CAP_TIMESTAMP_MONOTONIC => 1,
                    DRM_CAP_CURSOR_WIDTH | DRM_CAP_CURSOR_HEIGHT => {
                        u64::from(MAX_CURSOR_SIZE)
                    }
                    DRM_CAP_ADDFB2_MODIFIERS => 1,
                    DRM_CAP_CRTC_IN_VBLANK_EVENT => 1,
                    _ => return Err(errno!(EINVAL, "unsupported DRM capability")),
                };
                cmd.write(&cap)?;
                Ok(0)
            }
            cmd @ GetMagic => {
                // `_IOR`: nothing comes in, the token goes out.
                let magic = {
                    let mut inner = self.inner.lock();
                    *inner
                        .magic
                        .get_or_insert_with(|| NEXT_MAGIC.fetch_add(1, Ordering::Relaxed))
                };
                cmd.write(&DrmAuth { magic })?;
                Ok(0)
            }
            cmd @ AuthMagic => {
                let auth = cmd.read()?;
                // Linux looks the token up in the master's map and marks that
                // file authenticated. No ioctl on this device reads an
                // authenticated flag, so the half that does work is the
                // recognition -- a token this device issued is accepted and
                // anything else is refused, rather than the request quietly
                // succeeding on a value nothing produced.
                if auth.magic == 0 || auth.magic >= NEXT_MAGIC.load(Ordering::Relaxed) {
                    return Err(errno!(EINVAL, "unknown magic"));
                }
                Ok(0)
            }
            cmd @ SetClientCap => {
                let cap = cmd.read()?;
                validate_client_cap(cap)?;
                Ok(0)
            }
            cmd @ ModeGetResources => {
                let mut res = cmd.read()?;
                res.count_fbs = 0;
                res.count_crtcs = 1;
                res.count_connectors = 1;
                res.count_encoders = 1;
                let (max_width, max_height) = self.display.max_mode();
                res.min_width = 0;
                res.max_width = max_width;
                res.min_height = 0;
                res.max_height = max_height;
                if res.crtc_id_ptr != 0 {
                    current_userspace!().write_val(res.crtc_id_ptr as usize, &CRTC_ID)?;
                }
                if res.connector_id_ptr != 0 {
                    current_userspace!().write_val(res.connector_id_ptr as usize, &CONNECTOR_ID)?;
                }
                if res.encoder_id_ptr != 0 {
                    current_userspace!().write_val(res.encoder_id_ptr as usize, &ENCODER_ID)?;
                }
                cmd.write(&res)?;
                Ok(0)
            }
            cmd @ ModeGetPlaneResources => {
                let mut res = cmd.read()?;
                let has_cursor = self.display.cursor.is_some();
                let planes: &[u32] = if has_cursor {
                    &[PLANE_ID, CURSOR_PLANE_ID]
                } else {
                    &[PLANE_ID]
                };
                let cap = res.count_planes as usize;
                res.count_planes = planes.len() as u32;
                if res.plane_id_ptr != 0 && cap > 0 {
                    for (i, &pid) in planes[..cap.min(planes.len())].iter().enumerate() {
                        current_userspace!()
                            .write_val(res.plane_id_ptr as usize + i * size_of::<u32>(), &pid)?;
                    }
                }
                cmd.write(&res)?;
                Ok(0)
            }
            cmd @ ModeGetPlane => {
                let mut plane = cmd.read()?;
                let is_cursor = self.display.cursor.is_some() && plane.plane_id == CURSOR_PLANE_ID;
                if plane.plane_id != PLANE_ID && !is_cursor {
                    return Err(errno!(EINVAL, "unknown plane id"));
                }
                let fb_id = if is_cursor {
                    self.inner.lock().atomic.cursor_fb_id as u32
                } else {
                    self.inner.lock().current_fb_id.unwrap_or(0)
                };
                let cap_formats = plane.count_format_types as usize;
                plane.crtc_id = if is_cursor && fb_id == 0 { 0 } else { CRTC_ID };
                plane.fb_id = fb_id;
                plane.possible_crtcs = 1;
                plane.gamma_size = 0;
                plane.count_format_types = atomic::SUPPORTED_PLANE_FORMATS.len() as u32;
                if plane.format_type_ptr != 0 && cap_formats > 0 {
                    let n = cap_formats.min(atomic::SUPPORTED_PLANE_FORMATS.len());
                    for (i, &fmt) in atomic::SUPPORTED_PLANE_FORMATS[..n].iter().enumerate() {
                        current_userspace!().write_val(
                            plane.format_type_ptr as usize + i * size_of::<u32>(),
                            &fmt,
                        )?;
                    }
                }
                cmd.write(&plane)?;
                Ok(0)
            }
            cmd @ ModeGetConnector => {
                let mut conn = cmd.read()?;
                if conn.connector_id != CONNECTOR_ID {
                    return Err(errno!(EINVAL, "unknown connector id"));
                }
                let capacity = conn.count_modes;
                let cap_props = conn.count_props as usize;
                let conn_props = {
                    let inner = self.inner.lock();
                    inner
                        .atomic
                        .properties_for(
                            atomic::DRM_MODE_OBJECT_CONNECTOR,
                            CONNECTOR_ID,
                            CRTC_ID,
                            CONNECTOR_ID,
                            PLANE_ID,
                            None,
                            inner.current_fb_id,
                        )
                        .unwrap_or_default()
                };
                conn.count_modes = 1;
                conn.count_props = conn_props.len() as u32;
                conn.count_encoders = 1;
                conn.encoder_id = ENCODER_ID;
                conn.connector_type = self.display.connector_type;
                conn.connector_type_id = 1;
                conn.connection = DRM_MODE_CONNECTED;
                conn.mm_width = 0;
                conn.mm_height = 0;
                conn.subpixel = 0;
                conn.pad = 0;
                if conn.modes_ptr != 0 && capacity >= 1 {
                    // The mode comes from the scanout, not from the GPU: a
                    // firmware framebuffer has a mode the GPU knows nothing
                    // about, and on a virtio-gpu machine the two agree.
                    let (width, height) = self.display.scanout.dimensions();
                    let mode = build_mode(width, height);
                    current_userspace!().write_val(conn.modes_ptr as usize, &mode)?;
                }
                if conn.props_ptr != 0 && conn.prop_values_ptr != 0 && cap_props > 0 {
                    let n = cap_props.min(conn_props.len());
                    for (i, &(pid, pval)) in conn_props[..n].iter().enumerate() {
                        current_userspace!()
                            .write_val(conn.props_ptr as usize + i * size_of::<u32>(), &pid)?;
                        current_userspace!().write_val(
                            conn.prop_values_ptr as usize + i * size_of::<u64>(),
                            &pval,
                        )?;
                    }
                }
                if conn.encoders_ptr != 0 {
                    current_userspace!().write_val(conn.encoders_ptr as usize, &ENCODER_ID)?;
                }
                cmd.write(&conn)?;
                Ok(0)
            }
            cmd @ ModeGetEncoder => {
                let mut enc = cmd.read()?;
                if enc.encoder_id != ENCODER_ID {
                    return Err(errno!(EINVAL, "unknown encoder id"));
                }
                enc.encoder_type = DRM_MODE_ENCODER_VIRTUAL;
                enc.crtc_id = CRTC_ID;
                enc.possible_crtcs = 1;
                enc.possible_clones = 0;
                cmd.write(&enc)?;
                Ok(0)
            }
            cmd @ ModeGetCrtc => {
                let req = cmd.read()?;
                cmd.write(&self.get_crtc(&req)?)?;
                Ok(0)
            }
            cmd @ ModeSetCrtc => {
                let req = cmd.read()?;
                self.set_crtc(&req)?;
                Ok(0)
            }
            cmd @ ModeCursor => {
                let req = cmd.read()?;
                self.update_cursor(req.into())?;
                Ok(0)
            }
            cmd @ ModeCursor2 => {
                let req = cmd.read()?;
                self.update_cursor(req)?;
                Ok(0)
            }
            cmd @ GemClose => {
                let req = cmd.read()?;
                self.gem_close(&req)?;
                Ok(0)
            }
            cmd @ GemFlink => {
                let req = cmd.read()?;
                cmd.write(&self.gem_flink(&req)?)?;
                Ok(0)
            }
            cmd @ GemOpen => {
                let req = cmd.read()?;
                cmd.write(&self.gem_open(&req)?)?;
                Ok(0)
            }
            cmd @ PrimeHandleToFd => {
                let mut req = cmd.read()?;
                let (file, fd_flags) = prime::handle_to_fd(self, req.handle, req.flags)?;
                req.fd = install_file(file, fd_flags)?;
                cmd.write(&req)?;
                Ok(0)
            }
            cmd @ PrimeFdToHandle => {
                let mut req = cmd.read()?;
                // The command carries no size field: Linux reports the handle
                // and leaves the rest as the caller sent it.
                req.handle = self.prime_fd_to_handle(req.fd)?;
                cmd.write(&req)?;
                Ok(0)
            }
            cmd @ VirtgpuGetparam => {
                let req = cmd.read()?;
                self.virtgpu_getparam(&req)?;
                Ok(0)
            }
            cmd @ VirtgpuGetCaps => {
                let req = cmd.read()?;
                self.virtgpu_get_caps(&req)?;
                Ok(0)
            }
            cmd @ VirtgpuContextInit => {
                let req = cmd.read()?;
                self.virtgpu_context_init(&req)?;
                Ok(0)
            }
            cmd @ VirtgpuExecbuffer => {
                let req = cmd.read()?;
                cmd.write(&self.virtgpu_execbuffer(&req)?)?;
                Ok(0)
            }
            cmd @ VirtgpuTransferToHost => {
                let req = cmd.read()?;
                self.virtgpu_transfer_3d(true, &req)?;
                Ok(0)
            }
            cmd @ VirtgpuTransferFromHost => {
                let req = cmd.read()?;
                self.virtgpu_transfer_3d(false, &req)?;
                Ok(0)
            }
            cmd @ VirtgpuWait => {
                let _req = cmd.read()?;
                // Nothing to wait for: `submit_3d` does not return until the
                // host has retired the work, so a resource is never still in
                // flight by the time a client can ask about it. Reporting that
                // as a no-op is the honest answer — the alternative is to
                // refuse a call that Linux serves, and Mesa prints the refusal
                // as "slow gpu or hang?" on every submission.
                Ok(0)
            }
            cmd @ VirtgpuMap => {
                let req = cmd.read()?;
                cmd.write(&self.virtgpu_map(&req)?)?;
                Ok(0)
            }
            cmd @ VirtgpuResourceCreate => {
                let req = cmd.read()?;
                cmd.write(&self.virtgpu_resource_create(&req)?)?;
                Ok(0)
            }
            cmd @ VirtgpuResourceInfo => {
                let req = cmd.read()?;
                cmd.write(&self.virtgpu_resource_info(&req)?)?;
                Ok(0)
            }
            cmd @ ModeCreateDumb => {
                let req = cmd.read()?;
                cmd.write(&self.create_dumb(&req)?)?;
                Ok(0)
            }
            cmd @ ModeMapDumb => {
                let req = cmd.read()?;
                cmd.write(&self.map_dumb(&req)?)?;
                Ok(0)
            }
            cmd @ ModeDestroyDumb => {
                let req = cmd.read()?;
                self.destroy_dumb(&req)?;
                Ok(0)
            }
            cmd @ ModeAddFb => {
                let mut req = cmd.read()?;
                req.fb_id = self.add_fb(&req)?;
                cmd.write(&req)?;
                Ok(0)
            }
            cmd @ ModeAddFb2 => {
                let mut req = cmd.read()?;
                req.fb_id = self.add_fb2(&req)?;
                cmd.write(&req)?;
                Ok(0)
            }
            cmd @ ModeGetFb2 => {
                let req = cmd.read()?;
                cmd.write(&self.get_fb2(&req)?)?;
                Ok(0)
            }
            _cmd @ SetMaster => {
                // We always grant DRM master to the first opener. There is no
                // legacy DRI authentication to gate, so the only observable
                // effect of master is that `SET_MASTER` succeeds, which the
                // modesetting driver requires at startup.
                Ok(0)
            }
            _cmd @ DropMaster => {
                Ok(0)
            }
            cmd @ ModeGetProperty => {
                let req = cmd.read()?;
                cmd.write(&self.get_property(req)?)?;
                Ok(0)
            }
            cmd @ ModeSetProperty => {
                let req = cmd.read()?;
                self.set_object_property(req.connector_id, req.prop_id, req.value)?;
                Ok(0)
            }
            cmd @ ModeGetPropBlob => {
                let req = cmd.read()?;
                cmd.write(&self.get_prop_blob(req)?)?;
                Ok(0)
            }
            cmd @ ModeCreatePropBlob => {
                let req = cmd.read()?;
                cmd.write(&self.create_prop_blob(req)?)?;
                Ok(0)
            }
            cmd @ ModeDestroyPropBlob => {
                let req = cmd.read()?;
                self.destroy_prop_blob(&req)?;
                Ok(0)
            }
            cmd @ ModeObjGetProperties => {
                let req = cmd.read()?;
                cmd.write(&self.obj_get_properties(req)?)?;
                Ok(0)
            }
            cmd @ ModeObjSetProperty => {
                let req = cmd.read()?;
                self.set_object_property(req.obj_id, req.prop_id, req.value)?;
                Ok(0)
            }
            cmd @ ModeAtomic => {
                let req = cmd.read()?;
                self.atomic_commit(&req)?;
                Ok(0)
            }
            cmd @ ModePageFlip => {
                let req = cmd.read()?;
                if req.crtc_id != CRTC_ID {
                    return Err(errno!(EINVAL, "unknown crtc id"));
                }
                if req.fb_id == 0 {
                    return Err(errno!(EINVAL, "page flip to no framebuffer"));
                }
                if req.flags & !(PAGE_FLIP_EVENT | PAGE_FLIP_ASYNC) != 0 || req.reserved != 0 {
                    return Err(errno!(EINVAL, "the page-flip flags are invalid"));
                }
                // Presenting is synchronous on this driver, so the flip is
                // complete when the ioctl returns; the event it promised is
                // queued right after the pixels are visible.
                self.present_fb(req.fb_id)?;
                if req.flags & PAGE_FLIP_EVENT != 0 {
                    let (sequence, time) = vblank_now();
                    self.queue_event(DrmEventVblank::new(
                        DRM_EVENT_FLIP_COMPLETE,
                        req.user_data,
                        time,
                        sequence,
                    ));
                }
                Ok(0)
            }
            cmd @ WaitVblank => {
                self.wait_vblank(cmd)
            }
            cmd @ ModeDirtyFb => {
                let req = cmd.read()?;
                // `fb_id == 0` is the modesetting driver's *capability probe*
                // (it calls `drmModeDirtyFB(fd, fb_id, NULL, 0)` before the first
                // framebuffer exists). Returning success there keeps it on the
                // dirty-update path; the real presents carry a valid id.
                if req.fb_id == 0 {
                    return Ok(0);
                }
                // The clip rectangles decide how much is re-presented, and they
                // are read before the framebuffer is looked up so that a client
                // naming one that does not exist still gets EFAULT for its bad
                // pointer rather than EINVAL for the id it cannot fix first.
                let clips = read_dirty_clips(&req)?;
                self.dirty_fb(req.fb_id, &clips)?;
                Ok(0)
            }
            _ => {
                ostd::debug!(
                    "the ioctl command {:#x} is unknown for DRM devices",
                    raw_ioctl.cmd()
                );
                return Err(errno!(ENOTTY, "the ioctl command is unknown"));
            }
        });

        // Only the refusals, and only after the fact: the line above already
        // records the sequence, and a client that stops early stops because of
        // one call the driver would not serve. `Errno` alone does not say
        // which.
        if DRI_TRACE.load(Ordering::Relaxed)
            && let Err(error) = &result
        {
            ostd::error!(
                "DRI_IOCTL REFUSED cmd={:#010x} errno={:?}",
                traced_command,
                error.error()
            );
        }
        result
    }
}

/// Builds a `DRM_MODE_TYPE_PREFERRED` mode for the given resolution.
fn build_mode(width: u32, height: u32) -> DrmModeModeInfo {
    let mut name = [0u8; 32];
    let name_bytes = alloc::format!("{}x{}", width, height).into_bytes();
    let n = name_bytes.len().min(name.len() - 1);
    name[..n].copy_from_slice(&name_bytes[..n]);

    DrmModeModeInfo {
        clock: width.saturating_mul(height).saturating_mul(60) / 1000,
        hdisplay: width as u16,
        hsync_start: (width + 16) as u16,
        hsync_end: (width + 32) as u16,
        htotal: (width + 48) as u16,
        hskew: 0,
        vdisplay: height as u16,
        vsync_start: (height + 1) as u16,
        vsync_end: (height + 2) as u16,
        vtotal: (height + 4) as u16,
        vscan: 0,
        vrefresh: 60,
        flags: 0,
        type_: DRM_MODE_TYPE_PREFERRED,
        name,
    }
}

/// Copies a driver string into a userspace buffer and updates the length field,
/// following Linux's `DRM_COPY` in `drm_version()`.
///
/// Two phases, driven by the caller. A null buffer (or a zero length) only
/// reports the length the string needs. A real buffer receives
/// `min(strlen + 1, len)` bytes of the string: the whole thing *and* its
/// terminator when there is room for both, and a bare truncation when there is
/// not.
///
/// The detail that matters is what happens when the buffer is exactly
/// `strlen` bytes. libdrm's `drmGetVersion()` allocates `name_len + 1` bytes
/// and writes `name[name_len] = '\0'` itself, so it hands the kernel a length
/// one *less* than the buffer. A kernel that treats `len` as the buffer size
/// and reserves a byte for the terminator therefore hands back a name one
/// character short: libdrm asks for ten bytes and gets `"virtio_gp"`. Mesa
/// reads that with `strndup(version->name, version->name_len)`, tries to load
/// `virtio_gp_dri.so`, fails, and falls back to software rendering -- which is
/// exactly what an accelerated guest looks like when the name loses its last
/// letter.
fn copy_field(dst: usize, len: &mut usize, src: &str) -> Result<()> {
    let src_bytes = src.as_bytes();
    if dst != 0 && *len > 0 {
        let copy = (src_bytes.len() + 1).min(*len);
        if copy > src_bytes.len() {
            current_userspace!().write_bytes(dst, src_bytes)?;
            current_userspace!().write_val(dst + src_bytes.len(), &0u8)?;
        } else {
            current_userspace!().write_bytes(dst, &src_bytes[..copy])?;
        }
    }
    *len = src_bytes.len();
    Ok(())
}

pub(super) fn init_in_first_kthread() {
    let Some(source) = display_source() else {
        return;
    };
    let display = match display_device(source) {
        Ok(display) => Arc::new(display),
        Err(error) => {
            ostd::error!("Not registering DRM nodes: {:?}", error);
            return;
        }
    };

    let platform_bus = bus::register(PlatformBus).expect("failed to register platform bus");
    let _driver = platform_bus
        .register_driver(Box::new(SimpleDrmBusDriver))
        .expect("failed to register simpledrm bus driver");
    let parent = BusDevice::builder(&platform_bus, "simple-framebuffer", ()).build();
    aster_device::add_device(&parent).expect("failed to register DRM parent device");

    let drm_class = class::register(DrmClass).expect("failed to register drm class");
    let card = DrmClassDevice::builder(
        &drm_class,
        "card0",
        Dri {
            node: DriNode::Card,
            display: Arc::clone(&display),
        },
    )
    .parent(parent.clone())
    .devnum(DevNum::char(DeviceId::new(
        MajorId::new(DRM_MAJOR),
        MinorId::new(DriNode::Card.minor()),
    )))
    .build();
    aster_device::add_device(&card).expect("failed to register DRM card0 device");
    char::register(card).expect("failed to register DRM card0 char device");

    let render = DrmClassDevice::builder(
        &drm_class,
        "renderD128",
        Dri {
            node: DriNode::Render,
            display: Arc::clone(&display),
        },
    )
    .parent(parent)
    .devnum(DevNum::char(DeviceId::new(
        MajorId::new(DRM_MAJOR),
        MinorId::new(DriNode::Render.minor()),
    )))
    .build();
    aster_device::add_device(&render).expect("failed to register DRM renderD128 device");
    char::register(render).expect("failed to register DRM renderD128 char device");

    if let Some(gpu) = gpu_render_provider() {
        gpu.probe_on_request();
        if gpu.is_enabled() {
            let pvr_parent = BusDevice::builder(&platform_bus, gpu.bus_device_name(), ()).build();
            let _ = aster_device::add_device(&pvr_parent);
            let pvr_render = DrmClassDevice::builder(
                &drm_class,
                "renderD129",
                Dri {
                    node: DriNode::PowerVrRender,
                    display,
                },
            )
            .parent(pvr_parent)
            .devnum(DevNum::char(DeviceId::new(
                MajorId::new(DRM_MAJOR),
                MinorId::new(DriNode::PowerVrRender.minor()),
            )))
            .build();
            let _ = aster_device::add_device(&pvr_render);
            if char::register(pvr_render).is_ok() {
                aster_logger::println!("{}", gpu.register_log_line());
            }
        }
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::{ioctl_defs::*, *};
    use crate::util::ioctl::NoData;

    /// The event record `read(2)` returns must be Linux's
    /// `struct drm_event_vblank`, field for field.
    #[ktest]
    fn page_flip_event_encoding_matches_drm_event_vblank() {
        let event = DrmEventVblank::new(
            DRM_EVENT_FLIP_COMPLETE,
            0x1122_3344_5566_7788,
            Duration::new(3, 456_000_000),
            7,
        );
        let bytes = event.encode();
        assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), 0x02);
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 32);
        assert_eq!(
            u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            0x1122_3344_5566_7788
        );
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 3);
        assert_eq!(
            u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
            456_000
        );
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 7);
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            CRTC_ID
        );
        assert_eq!(size_of::<DrmWaitVblank>(), 24);
    }

    /// The sequence comparison has to survive the counter wrapping at `u32`.
    #[ktest]
    fn vblank_sequence_comparison_is_wrap_safe() {
        assert!(vblank_reached(0, 0));
        assert!(vblank_reached(5, 5));
        assert!(!vblank_reached(4, 5));
        // The counter wrapped past `u32::MAX`.
        assert!(vblank_reached(2, u32::MAX - 1));
        assert!(!vblank_reached(2, 10));
    }

    /// A vblank reply carries the sequence and the timestamp of the present
    /// that advanced it.
    #[ktest]
    fn vblank_reply_carries_sequence_and_time() {
        let mut args = DrmWaitVblank::default();
        write_vblank_reply(&mut args, 42, Duration::new(5, 250_000_000));
        assert_eq!(args.sequence, 42);
        assert_eq!(args.value1, 5);
        assert_eq!(args.value2, 250_000);
    }

    /// Linux requires an unsupported atomic KMS client cap to fail so clients
    /// keep using the legacy ioctls this driver actually implements.
    #[ktest]
    fn atomic_client_cap_requires_atomic_kms_support() {
        assert!(
            validate_client_cap(DrmSetClientCap {
                capability: DRM_CLIENT_CAP_ATOMIC,
                value: 1,
            })
            .is_ok()
        );
        assert!(
            validate_client_cap(DrmSetClientCap {
                capability: DRM_CLIENT_CAP_UNIVERSAL_PLANES,
                value: 1,
            })
            .is_ok()
        );
    }

    /// The command number and argument size the Linux uapi gives each ioctl
    /// this driver serves.
    ///
    /// These are not transcribed by hand. They are the output of
    /// `tools/riscv/perf/drm-uapi-contract.c`, which obtains them by including
    /// the real `<drm/drm.h>` / `<drm/virtgpu_drm.h>` and evaluating the
    /// `DRM_IOCTL_*` and `sizeof()` expressions those headers define -- so the
    /// expected values come from the uapi, not from the driver, and the test
    /// is not a mirror of the thing it checks.
    ///
    /// `tools/riscv/tests/test_drm_uapi_contract.py` re-derives the same table
    /// from the same headers and compares it against this one, so a constant
    /// here cannot drift from the uapi without a test saying so.
    ///
    /// The reason this matters is a defect class that has cost this tree four
    /// separate debugging cycles. An ioctl command number is not a name: it is
    /// `direction | size | type | number` packed into 32 bits. `ioc!`'s first
    /// argument is a label the macro never reads, so a declaration whose label
    /// says one ioctl and whose number says another compiles cleanly and then
    /// answers `ENOTTY` -- indistinguishable from not implementing it. That is
    /// how `DRM_IOCTL_GET_MAGIC` was silently missing for a whole cycle, and
    /// how `DRM_IOCTL_GEM_OPEN` came to be declared as `DRM_IOCTL_RM_MAP`.
    macro_rules! uapi_contract {
        ($( $name:ident : $number:expr, $argument:ty, $size:expr; )*) => {
            /// `(ioctl, command number, argument size)`.
            const CONTRACT: &[(&str, u32, u32)] = &[
                $( (stringify!($name), $number, $size), )*
            ];

            /// The declaration answers to the number libdrm actually sends.
            /// This is the whole contract: a caller does
            /// `ioctl(fd, DRM_IOCTL_X, ...)`, and the number in that call is
            /// built from the uapi's own definition of `DRM_IOCTL_X`.
            #[ktest]
            fn every_ioctl_answers_to_the_command_number_the_uapi_gives_it() {
                $(
                    assert!(
                        $name::try_from_raw(RawIoctl::new($number, 0)).is_some(),
                        concat!(
                            stringify!($name),
                            " does not answer to its uapi command number"
                        ),
                    );
                )*
            }

            /// The check above would also pass if the encoding ignored fields.
            /// Flipping the low bit of the number lands on a different `nr`
            /// (or, for the master pair, on its twin), and every one of those
            /// must be refused -- which is what makes the assertion above mean
            /// something.
            #[ktest]
            fn no_ioctl_answers_to_a_neighbouring_command_number() {
                $(
                    assert!(
                        $name::try_from_raw(RawIoctl::new($number ^ 0x01, 0)).is_none(),
                        concat!(
                            stringify!($name),
                            " also answers to a command number it does not own"
                        ),
                    );
                )*
            }

            /// The number encodes the argument size, so a struct that is not
            /// the uapi's size is not a cosmetic difference -- it changes the
            /// number the driver accepts. Asserting the size separately names
            /// the cause when that happens.
            #[ktest]
            fn every_argument_struct_is_the_size_the_uapi_declares() {
                $(
                    assert_eq!(
                        size_of::<$argument>(),
                        $size,
                        concat!(
                            stringify!($argument),
                            " does not match the uapi layout"
                        ),
                    );
                )*
            }
        };
    }

    uapi_contract! {
        GetVersion: 0xc0406400, DrmVersion, 64;
        GetCap: 0xc010640c, DrmGetCap, 16;
        GetMagic: 0x80046402, DrmAuth, 4;
        AuthMagic: 0x40046411, DrmAuth, 4;
        SetClientCap: 0x4010640d, DrmSetClientCap, 16;
        GemClose: 0x40086409, DrmGemClose, 8;
        GemFlink: 0xc008640a, DrmGemFlink, 8;
        GemOpen: 0xc010640b, DrmGemOpen, 16;
        PrimeHandleToFd: 0xc00c642d, DrmPrimeHandle, 12;
        PrimeFdToHandle: 0xc00c642e, DrmPrimeHandle, 12;
        SetMaster: 0x0000641e, NoData, 0;
        DropMaster: 0x0000641f, NoData, 0;
        WaitVblank: 0xc018643a, DrmWaitVblank, 24;
        VirtgpuMap: 0xc0106441, DrmVirtgpuMap, 16;
        VirtgpuExecbuffer: 0xc0406442, DrmVirtgpuExecbuffer, 64;
        VirtgpuGetparam: 0xc0106443, DrmVirtgpuGetparam, 16;
        VirtgpuResourceCreate: 0xc0386444, DrmVirtgpuResourceCreate, 56;
        VirtgpuResourceInfo: 0xc0106445, DrmVirtgpuResourceInfo, 16;
        VirtgpuGetCaps: 0xc0186449, DrmVirtgpuGetCaps, 24;
        VirtgpuTransferFromHost: 0xc02c6446, DrmVirtgpuTransfer3d, 44;
        VirtgpuTransferToHost: 0xc02c6447, DrmVirtgpuTransfer3d, 44;
        VirtgpuWait: 0xc0086448, DrmVirtgpuWait, 8;
        VirtgpuContextInit: 0xc010644b, DrmVirtgpuContextInit, 16;
        ModeGetResources: 0xc04064a0, DrmModeCardRes, 64;
        ModeGetCrtc: 0xc06864a1, DrmModeCrtc, 104;
        ModeSetCrtc: 0xc06864a2, DrmModeCrtc, 104;
        ModeCursor: 0xc01c64a3, DrmModeCursor, 28;
        ModeGetEncoder: 0xc01464a6, DrmModeGetEncoder, 20;
        ModeGetConnector: 0xc05064a7, DrmModeGetConnector, 80;
        ModeGetProperty: 0xc04064aa, atomic::DrmModeGetProperty, 64;
        ModeSetProperty: 0xc01064ab, atomic::DrmModeConnectorSetProperty, 16;
        ModeGetPropBlob: 0xc01064ac, atomic::DrmModeGetBlob, 16;
        ModeAddFb: 0xc01c64ae, DrmModeFbCmd, 28;
        ModeAddFb2: 0xc06864b8, DrmModeFbCmd2, 104;
        ModeGetFb2: 0xc06864ce, DrmModeFbCmd2, 104;
        ModePageFlip: 0xc01864b0, DrmModeCrtcPageFlip, 24;
        ModeDirtyFb: 0xc01864b1, DrmModeFbDirtyCmd, 24;
        ModeCreateDumb: 0xc02064b2, DrmModeCreateDumb, 32;
        ModeMapDumb: 0xc01064b3, DrmModeMapDumb, 16;
        ModeDestroyDumb: 0xc00464b4, DrmModeDestroyDumb, 4;
        ModeObjGetProperties: 0xc02064b9, DrmModeObjGetProperties, 32;
        ModeObjSetProperty: 0xc01864ba, atomic::DrmModeObjSetProperty, 24;
        ModeGetPlaneResources: 0xc01064b5, DrmModeGetPlaneRes, 16;
        ModeGetPlane: 0xc02064b6, DrmModeGetPlane, 32;
        ModeCursor2: 0xc02464bb, DrmModeCursor2, 36;
        ModeAtomic: 0xc03864bc, atomic::DrmModeAtomic, 56;
        ModeCreatePropBlob: 0xc01064bd, atomic::DrmModeCreateBlob, 16;
        ModeDestroyPropBlob: 0xc00464be, atomic::DrmModeDestroyBlob, 4;
    }

    /// Two ioctls sharing a number would mean one of them is unreachable, and
    /// which one depends on dispatch order.
    #[ktest]
    fn no_two_ioctls_share_a_command_number() {
        for (index, (name, number, _)) in CONTRACT.iter().enumerate() {
            for (other_name, other_number, _) in &CONTRACT[index + 1..] {
                assert_ne!(
                    number, other_number,
                    "{name} and {other_name} declare the same command number"
                );
            }
        }
    }

    /// The four command numbers this driver has actually got wrong, pinned so
    /// they cannot come back.
    ///
    /// Each is a real defect that shipped, and each is a number that differs
    /// from the correct one by a single field. They are asserted here rather
    /// than described in a comment because the failures were all silent:
    /// libdrm's call returned `ENOTTY`, which reads as "not implemented"
    /// rather than "declared wrong".
    #[ktest]
    fn historically_mistaken_command_numbers_stay_rejected() {
        // Declared with `InOutData` where the uapi says `DRM_IOR`: the
        // direction is part of the number, so libdrm's GET_MAGIC did not
        // match. This is what made glamor answer DRI3Open with BadMatch.
        assert!(GetMagic::try_from_raw(RawIoctl::new(0xc0046402, 0)).is_none());
        // The same, for `DRM_IOW`.
        assert!(AuthMagic::try_from_raw(RawIoctl::new(0xc0046411, 0)).is_none());
        // Declared as `0x1b`, which is `DRM_IOCTL_RM_MAP` -- a removed legacy
        // ioctl -- rather than GEM_OPEN's `0x0b`, leaving `gem_open` and its
        // dispatch arm unreachable from userspace.
        assert!(GemOpen::try_from_raw(RawIoctl::new(0xc010641b, 0)).is_none());
        // Declared with the 16-byte size where `struct drm_prime_handle` is
        // 12 bytes.
        assert!(PrimeHandleToFd::try_from_raw(RawIoctl::new(0xc010642d, 0)).is_none());
    }

    /// The object space's lifetime rules, driven directly.
    ///
    /// `GemObjects` is what `GEM_OBJECTS` guards, and none of the rules below
    /// need a device, a pool or an open file to hold — which is the point of
    /// the split. Before it, the only route to these rules was through a live
    /// `/dev/dri/card0`, so they had no unit tests at all: the three that
    /// existed here were about command numbers, and every rule about who owns
    /// an object was reachable only by booting a guest and watching.
    mod object_lifetime {
        use super::*;

        /// An object of `size` bytes in a space of its own.
        fn allocate(objects: &mut GemObjects, size: usize) -> u32 {
            alloc_object(objects, size, 4, 1, 1, 32).expect("allocation")
        }

        /// Stands in for one of the paths that takes a second reference:
        /// `gem_open`, `prime_fd_to_handle`, or `prime_handle_to_fd`.
        fn take_a_second_reference(objects: &mut GemObjects, object_id: u32) {
            let object = objects.objects.get_mut(&object_id).expect("object");
            object.refs = object.refs.saturating_add(1);
        }

        #[ktest]
        fn a_new_object_holds_exactly_one_reference() {
            let mut objects = GemObjects::new();
            let id = allocate(&mut objects, PAGE_SIZE);
            assert_eq!(objects.objects[&id].refs, 1);
        }

        #[ktest]
        fn the_last_release_frees_the_object_and_its_name() {
            let mut objects = GemObjects::new();
            let id = allocate(&mut objects, PAGE_SIZE);
            objects.names.insert(7, id);

            release_object_locked(&mut objects, id);

            assert!(
                !objects.objects.contains_key(&id),
                "object outlived its last reference"
            );
            assert!(
                !objects.names.contains_key(&7),
                "a name outlived the object it named, so GEM_OPEN would hand out \
                 a handle to memory that is no longer anybody's",
            );
        }

        #[ktest]
        fn a_second_reference_keeps_the_object_alive() {
            let mut objects = GemObjects::new();
            let id = allocate(&mut objects, PAGE_SIZE);
            take_a_second_reference(&mut objects, id);

            release_object_locked(&mut objects, id);
            assert!(
                objects.objects.contains_key(&id),
                "the object died while a handle still named it",
            );

            release_object_locked(&mut objects, id);
            assert!(!objects.objects.contains_key(&id));
        }

        #[ktest]
        fn two_handles_onto_one_object_release_it_twice() {
            // `gem_open` and `prime_fd_to_handle` both mint a handle *and* take
            // a reference, so the count has to track the handle count rather
            // than the object count. One release per handle is what makes the
            // bookkeeping balanced; releasing once for two handles would leave
            // a reference held forever.
            let mut objects = GemObjects::new();
            let id = allocate(&mut objects, PAGE_SIZE);
            take_a_second_reference(&mut objects, id);

            let handles = BTreeMap::from([(1, id), (2, id)]);
            release_handles_locked(&mut objects, &handles);
            assert!(!objects.objects.contains_key(&id));
        }

        #[ktest]
        fn releasing_a_handle_table_drops_every_reference_in_it() {
            // The rule Linux's `drm_file_free()` provides: it deletes each
            // handle through `drm_gem_handle_delete()`, so a client may name an
            // object and let the descriptor's close be what gives the reference
            // back. This driver did not, and every object a client named
            // outlived it — device-wide, so the next client paid for it.
            //
            // Scoped honestly: this drives the rule, not the call site. What
            // calls it is `DriHandle::drop`, which needs a `DisplayDevice` and
            // so is out of reach of a ktest — the wiring is checked by the
            // guest gates instead, and this is the half that can be checked
            // here. The test name says which half.
            let mut objects = GemObjects::new();
            let first = allocate(&mut objects, PAGE_SIZE);
            let second = allocate(&mut objects, PAGE_SIZE);
            let handles = BTreeMap::from([(1, first), (2, second)]);

            release_handles_locked(&mut objects, &handles);

            assert!(
                objects.objects.is_empty(),
                "releasing a handle table left {} object(s) alive; a client that \
                 names an object and closes without GEM_CLOSE is not leaking by \
                 intent",
                objects.objects.len(),
            );
        }

        fn a_framebuffer_for(object_id: u32) -> BTreeMap<u32, Framebuffer> {
            BTreeMap::from([(
                1,
                Framebuffer {
                    object_id,
                    width: 1,
                    height: 1,
                    pitch: 4,
                    pixel_format: u32::from_le_bytes(*b"XR24"),
                    flags: 0,
                },
            )])
        }

        #[ktest]
        fn a_framebuffer_keeps_its_buffer_alive_after_the_handle_is_gone() {
            // A client may `MODE_ADDFB` a buffer and then close or destroy the
            // handle it used — `MODE_DESTROY_DUMB` is an explicit way to do
            // exactly that. Linux's framebuffer holds its own reference, so the
            // buffer survives until `RM_FB`; without one the client's next
            // `SETCRTC` fails with `EINVAL` on a framebuffer that still exists
            // and was never withdrawn.
            let mut objects = GemObjects::new();
            let id = allocate(&mut objects, PAGE_SIZE);
            take_a_second_reference(&mut objects, id); // `add_fb`
            let framebuffers = a_framebuffer_for(id);

            release_object_locked(&mut objects, id); // `GEM_CLOSE`
            assert!(
                objects.objects.contains_key(&id),
                "the framebuffer's buffer died with the handle it was made from",
            );

            release_framebuffers_locked(&mut objects, &framebuffers); // `RM_FB`
            assert!(!objects.objects.contains_key(&id));
        }

        #[ktest]
        fn both_tables_together_release_everything_a_file_held() {
            // What a closed file owes, once: one reference per handle and one
            // per framebuffer. Driving them together is the point — a file that
            // gets one of the two right still leaks, and the leak is the other
            // client's problem because the space is device-wide.
            let mut objects = GemObjects::new();
            let id = allocate(&mut objects, PAGE_SIZE);
            take_a_second_reference(&mut objects, id); // `add_fb`
            let handles = BTreeMap::from([(1, id)]);
            let framebuffers = a_framebuffer_for(id);

            release_handles_locked(&mut objects, &handles);
            release_framebuffers_locked(&mut objects, &framebuffers);

            assert!(
                objects.objects.is_empty(),
                "a file's tables left {} object(s) alive",
                objects.objects.len(),
            );
        }

        #[ktest]
        fn releasing_an_object_that_is_already_gone_is_not_a_failure() {
            // `drop` cannot report an error, and a handle released twice — once
            // by `GEM_CLOSE` and again by the file's close — is the ordinary
            // case rather than a mistake.
            let mut objects = GemObjects::new();
            let id = allocate(&mut objects, PAGE_SIZE);
            release_object_locked(&mut objects, id);
            release_object_locked(&mut objects, id);
        }

        #[ktest]
        fn every_span_is_page_aligned_and_does_not_overlap() {
            let mut objects = GemObjects::new();
            let mut spans = Vec::new();
            for _ in 0..8 {
                let id = allocate(&mut objects, 3 * PAGE_SIZE + 17);
                let object = &objects.objects[&id];
                assert_eq!(object.offset % PAGE_SIZE, 0, "span is not page-aligned");
                spans.push((object.offset, object.offset + object.size));
            }
            spans.sort_unstable();
            for pair in spans.windows(2) {
                assert!(
                    pair[0].1 <= pair[1].0,
                    "spans {:?} and {:?} overlap, so two buffers share memory",
                    pair[0],
                    pair[1],
                );
            }
        }

        #[ktest]
        fn live_allocations_are_bounded_and_released_spans_are_reclaimed() {
            let mut objects = GemObjects::new();
            let span = 8 * 1024 * 1024;
            let expected = DUMB_POOL_SIZE / span;

            let mut live = Vec::new();
            for _ in 0..expected {
                live.push(allocate(&mut objects, span));
            }
            assert!(
                reserve_span(&mut objects, span).is_err(),
                "live allocations must not exceed DUMB_POOL_SIZE",
            );

            // Releasing every live object resets the pool so another
            // compositor session (e.g., switching Xorg <-> Weston) succeeds.
            for id in live.drain(..) {
                release_object_locked(&mut objects, id);
            }
            assert_eq!(objects.next_offset, 0);
            assert!(objects.free_spans.is_empty());

            // Partial release + reuse also works without leaking the pool.
            let a = allocate(&mut objects, span);
            let b = allocate(&mut objects, span);
            release_object_locked(&mut objects, a);
            let mut rest = Vec::new();
            for _ in 0..(expected - 1) {
                rest.push(allocate(&mut objects, span));
            }
            assert!(reserve_span(&mut objects, span).is_err());
            release_object_locked(&mut objects, b);
            for id in rest {
                release_object_locked(&mut objects, id);
            }
            assert!(objects.objects.is_empty());
            assert_eq!(objects.next_offset, 0);
        }

        #[ktest]
        fn an_allocation_larger_than_the_pool_is_refused() {
            let mut objects = GemObjects::new();
            assert!(reserve_span(&mut objects, DUMB_POOL_SIZE + 1).is_err());
            assert!(reserve_span(&mut objects, usize::MAX).is_err());
            // And the refusal did not consume the cursor, so an ordinary
            // allocation still fits afterwards.
            assert!(reserve_span(&mut objects, PAGE_SIZE).is_ok());
        }
    }
}

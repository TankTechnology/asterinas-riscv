// SPDX-License-Identifier: MPL-2.0

//! Unified Linux `dma-buf` & `dma_heap` VFS adapter over [`aster_dmabuf::DmaBuf`].
//!
//! Every hardware producer (DMA-Heap, DRM GEM/PRIME, PowerVR PMR/BO, VPU, NPU,
//! DSP, G2D, ISP) exports buffers through this single [`DmaBufFile`] type, and
//! every consumer imports buffers via [`import_fd`] / [`lookup_file`] without
//! knowing the producer's concrete driver type.

use core::fmt::{self, Display};

use aster_dmabuf::{
    DmaAccess, DmaBuf, DmaBufError, DmaBufMmapPlan, DmaHeap, SystemContiguousHeap,
    alloc_contiguous_with_cache, find_heap, register_heap,
};
use aster_sync::DmaResvUsage;
use device_id::{DeviceId, MajorId, MinorId};
use ostd::{mm::VmIo, task::Task};
use spin::Once;

use super::{Device, DeviceType, DevtmpfsNodeMeta, registry::char, sync_file};
use crate::{
    context::current_userspace,
    events::IoEvents,
    fs::{
        file::{
            AccessMode, CreationFlags, FileCommon, FileLike, Mappable, MappableObject,
            MappedObject, PerOpenFileOps, SeekFrom, StatusFlags,
            file_table::{FdFlags, FileTableInsert},
            mkmod,
        },
        pseudofs::AnonInodeFs,
        vfs::inode::FileOps,
    },
    prelude::*,
    process::signal::{PollHandle, Pollable, Pollee},
    util::ioctl::RawIoctl,
    vm::{
        page_cache::VmoHandle,
        vmar::{FileMmapRequest, MapHandle},
    },
};

/// Shared character major number for `/dev/dma_heap/*` (and legacy board aliases).
pub const DMA_HEAP_MAJOR: u16 = 241;

// Linux UAPI `<linux/dma-heap.h>`
const DMA_HEAP_IOCTL_ALLOC: u32 = 0xc018_4800;

// Linux UAPI `<linux/dma-buf.h>`
const DMA_BUF_IOCTL_SYNC: u32 = 0x4008_6200;
const DMA_BUF_SET_NAME_A: u32 = 0x4004_6201;
const DMA_BUF_SET_NAME_B: u32 = 0x4008_6201;
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: u32 = 0xc008_6202;
const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: u32 = 0x4008_6203;

// `DMA_BUF_SYNC_*` flags
const DMA_BUF_SYNC_READ: u64 = 1 << 0;
const DMA_BUF_SYNC_WRITE: u64 = 1 << 1;
const DMA_BUF_SYNC_END: u64 = 1 << 2;

// Linux UAPI `O_DSYNC | O_SYNC` on RISC-V / Linux (`SYS_CACHE_MODE_NOCACHE`)
const O_SYNC_MASK: u32 = 0x0010_1000;
const O_CLOEXEC_BIT: u32 = CreationFlags::O_CLOEXEC.bits();

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DmaHeapAllocationData {
    len: u64,
    fd: u32,
    fd_flags: u32,
    heap_flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DmaBufExportSyncFile {
    flags: u32,
    fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct DmaBufImportSyncFile {
    flags: u32,
    fd: i32,
}

/// Converts a hardware-agnostic [`DmaBufError`] into a kernel [`Error`].
pub fn dmabuf_error_to_errno(err: DmaBufError) -> Error {
    match err {
        DmaBufError::InvalidArgument => errno!(EINVAL, "invalid dma-buf argument"),
        DmaBufError::OutOfMemory => errno!(ENOMEM, "dma-buf out of memory"),
        DmaBufError::OutOfBounds => errno!(EFAULT, "dma-buf access out of bounds"),
        DmaBufError::IoFault => errno!(EFAULT, "dma-buf I/O fault"),
        DmaBufError::Unsupported => errno!(EOPNOTSUPP, "unsupported dma-buf operation"),
        DmaBufError::AliasConflict => errno!(EBUSY, "dma-buf cacheability alias conflict"),
    }
}

impl From<DmaBufError> for Error {
    fn from(err: DmaBufError) -> Self {
        dmabuf_error_to_errno(err)
    }
}

#[derive(Debug)]
struct DmaBufMapHandle(Arc<DmaBuf>);

impl MappedObject for DmaBufMapHandle {
    fn dup_at_offset(&self, _offset: usize) -> Box<dyn MappedObject> {
        Box::new(Self(Arc::clone(&self.0)))
    }
}

/// The single unified `dma-buf` anonymous file descriptor across the kernel.
pub struct DmaBufFile {
    common: FileCommon,
    buf: Arc<DmaBuf>,
    vmo: Option<VmoHandle>,
    pollee: Arc<Pollee>,
}

impl DmaBufFile {
    /// Creates a new `DmaBufFile` wrapping `buf` with device-backed `mmap`.
    pub(crate) fn new(buf: Arc<DmaBuf>, access_mode: AccessMode) -> Arc<Self> {
        Self::new_inner(buf, access_mode, None)
    }

    /// Creates a new `DmaBufFile` whose CPU `mmap` delegates to `vmo` (e.g. a
    /// shared DRM GEM pool VMO) while still exposing full [`DmaBuf`] metadata,
    /// `DmaResv` fences, and `export_frames()` for zero-copy cross-driver import.
    pub(crate) fn new_with_vmo(
        buf: Arc<DmaBuf>,
        access_mode: AccessMode,
        vmo: VmoHandle,
    ) -> Arc<Self> {
        Self::new_inner(buf, access_mode, Some(vmo))
    }

    fn new_inner(buf: Arc<DmaBuf>, access_mode: AccessMode, vmo: Option<VmoHandle>) -> Arc<Self> {
        Arc::new(Self {
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "anon_inode:dmabuf".to_string()),
                access_mode,
                StatusFlags::empty(),
            ),
            buf,
            vmo,
            pollee: Arc::new(Pollee::new()),
        })
    }

    /// Returns a cloned handle to the underlying [`DmaBuf`].
    pub fn dmabuf(&self) -> Arc<DmaBuf> {
        Arc::clone(&self.buf)
    }

    fn poll_events(&self, mask: IoEvents) -> IoEvents {
        let mut ready = IoEvents::empty();
        let resv = self.buf.resv();
        if mask.contains(IoEvents::IN) && !resv.has_unsignalled(false) {
            ready |= IoEvents::IN;
        }
        if mask.contains(IoEvents::OUT) && !resv.has_unsignalled(true) {
            ready |= IoEvents::OUT;
        }
        ready
    }
}

impl Debug for DmaBufFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaBufFile")
            .field("buf", &self.buf)
            .finish()
    }
}

impl Mappable for DmaBufFile {
    fn map(&self, offset: usize, mut handle: MapHandle) -> Result<Box<dyn MappedObject>> {
        let plan = self
            .buf
            .mmap_plan(offset, handle.size())
            .map_err(dmabuf_error_to_errno)?;
        match plan {
            DmaBufMmapPlan::IoMemRuns(runs) => {
                for (byte_offset, io_mem) in runs {
                    handle.map_iomem(byte_offset, io_mem);
                }
            }
            DmaBufMmapPlan::Frames(frames) => {
                for (i, frame) in frames.into_iter().enumerate() {
                    handle.map_frame(i * PAGE_SIZE, frame);
                }
            }
            DmaBufMmapPlan::Delegated => {
                return Err(errno!(EINVAL, "dma-buf backing requires delegated mmap"));
            }
        }
        Ok(Box::new(DmaBufMapHandle(Arc::clone(&self.buf))))
    }
}

impl Pollable for DmaBufFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        let requested = mask & (IoEvents::IN | IoEvents::OUT);
        if requested.is_empty() {
            return IoEvents::empty();
        }
        let immediate = self.poll_events(requested);
        if !immediate.is_empty() {
            return immediate;
        }
        // Attach a one-shot wake callback to the currently blocking reservation
        // fence(s) before sleeping on `self.pollee`.
        let include_reads = requested.contains(IoEvents::OUT);
        let blocking = self.buf.resv().snapshot_fence(include_reads);
        if !blocking.is_signalled() {
            let weak_pollee: Weak<Pollee> = Arc::downgrade(&self.pollee);
            blocking.add_callback(move |_status| {
                if let Some(p) = weak_pollee.upgrade() {
                    p.notify(IoEvents::IN | IoEvents::OUT);
                }
            });
        }
        self.pollee
            .poll_with(requested, poller, || self.poll_events(requested))
    }
}

impl FileLike for DmaBufFile {
    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn mappable(&self, _request: FileMmapRequest) -> Result<MappableObject<'_>> {
        if let Some(ref vmo) = self.vmo {
            return Ok(MappableObject::Vmo(vmo.clone_handle()));
        }
        Ok(MappableObject::Device(self))
    }

    fn seek(&self, seek_from: SeekFrom) -> Result<usize> {
        match seek_from {
            SeekFrom::Start(0) | SeekFrom::Current(0) => Ok(0),
            SeekFrom::End(0) => Ok(self.buf.size()),
            _ => Err(errno!(EINVAL, "unsupported dma-buf seek")),
        }
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            DMA_BUF_IOCTL_SYNC => {
                let flags = current_userspace!()
                    .read_val::<u64>(raw_ioctl.arg())
                    .unwrap_or(DMA_BUF_SYNC_READ | DMA_BUF_SYNC_WRITE | DMA_BUF_SYNC_END);
                let is_end = (flags & DMA_BUF_SYNC_END) != 0;
                let is_read = (flags & DMA_BUF_SYNC_READ) != 0;
                let is_write = (flags & DMA_BUF_SYNC_WRITE) != 0;

                if !is_end {
                    // Wait for in-flight hardware fences before CPU touches the buffer.
                    if self.buf.resv().has_unsignalled(is_write) {
                        let _ = self.buf.resv().wait(is_write);
                    }
                    if is_read {
                        let access = if is_write {
                            DmaAccess::ReadWrite
                        } else {
                            DmaAccess::Read
                        };
                        self.buf.begin_cpu_access(access);
                    } else if is_write {
                        self.buf.prepare_cpu_write();
                        self.buf.begin_cpu_access(DmaAccess::Write);
                    }
                } else if is_write {
                    self.buf.end_cpu_access(DmaAccess::Write, true);
                }
                Ok(0)
            }
            DMA_BUF_SET_NAME_A | DMA_BUF_SET_NAME_B => {
                if let Ok(cstring) = current_userspace!().read_cstring(raw_ioctl.arg(), 64)
                    && let Ok(s) = cstring.to_str()
                {
                    self.buf.set_name(s.to_string());
                }
                Ok(0)
            }
            DMA_BUF_IOCTL_EXPORT_SYNC_FILE => {
                let mut req: DmaBufExportSyncFile =
                    current_userspace!().read_val(raw_ioctl.arg())?;
                let wants_write = (req.flags as u64 & DMA_BUF_SYNC_WRITE) != 0;
                let wants_read = (req.flags as u64 & DMA_BUF_SYNC_READ) != 0;
                if !wants_read && !wants_write {
                    return Err(errno!(EINVAL, "dma-buf export sync file flags empty"));
                }
                let fence = self.buf.resv().snapshot_fence(wants_write);
                let fd = sync_file::export_fd(fence, FdFlags::CLOEXEC)?;
                req.fd = fd;
                current_userspace!().write_val(raw_ioctl.arg(), &req)?;
                Ok(0)
            }
            DMA_BUF_IOCTL_IMPORT_SYNC_FILE => {
                let req: DmaBufImportSyncFile = current_userspace!().read_val(raw_ioctl.arg())?;
                let wants_write = (req.flags as u64 & DMA_BUF_SYNC_WRITE) != 0;
                let wants_read = (req.flags as u64 & DMA_BUF_SYNC_READ) != 0;
                if !wants_read && !wants_write {
                    return Err(errno!(EINVAL, "dma-buf import sync file flags empty"));
                }
                let fence = sync_file::import_fd(req.fd)?;
                let usage = if wants_write {
                    DmaResvUsage::Write
                } else {
                    DmaResvUsage::Read
                };
                self.buf.resv().add_fence(fence, usage);
                Ok(0)
            }
            _ => Err(errno!(ENOTTY)),
        }
    }

    fn dump_proc_fdinfo(self: Arc<Self>, fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo {
            inner: Arc<DmaBufFile>,
            fd_flags: FdFlags,
        }

        impl Display for FdInfo {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut flags = self.inner.common.status_flags().bits()
                    | self.inner.common.access_mode() as u32;
                if self.fd_flags.contains(FdFlags::CLOEXEC) {
                    flags |= CreationFlags::O_CLOEXEC.bits();
                }
                writeln!(f, "pos:\t0")?;
                writeln!(f, "flags:\t0{:o}", flags)?;
                writeln!(f, "size:\t{}", self.inner.buf.size())?;
                writeln!(f, "mnt_id:\t{}", AnonInodeFs::mount_node().id())?;
                writeln!(f, "ino:\t{}", AnonInodeFs::shared_inode().ino())?;
                if let Some(name) = self.inner.buf.name() {
                    writeln!(f, "name:\t{}", name)?;
                }
                write!(f, "exp_name:\t{}", self.inner.buf.exporter_name())
            }
        }

        Box::new(FdInfo {
            inner: self,
            fd_flags,
        })
    }
}

/// Wraps `buf` in a unified [`DmaBufFile`].
pub(crate) fn new_file(buf: Arc<DmaBuf>, access_mode: AccessMode) -> Arc<DmaBufFile> {
    DmaBufFile::new(buf, access_mode)
}

/// Wraps `buf` in a unified [`DmaBufFile`] with a delegated VMO mapping.
pub(crate) fn new_file_with_vmo(
    buf: Arc<DmaBuf>,
    access_mode: AccessMode,
    vmo: VmoHandle,
) -> Arc<DmaBufFile> {
    DmaBufFile::new_with_vmo(buf, access_mode, vmo)
}

/// Installs `buf` as a new `dma-buf` file descriptor in the current process.
pub(crate) fn export_fd(
    buf: Arc<DmaBuf>,
    access_mode: AccessMode,
    fd_flags: FdFlags,
) -> Result<i32> {
    let current_task = Task::current().ok_or_else(|| errno!(ESRCH, "no current task"))?;
    let thread_local = current_task
        .as_thread_local()
        .ok_or_else(|| errno!(ESRCH, "no thread-local storage"))?;
    let file_table = thread_local.borrow_file_table();
    let fd = file_table.lock_and_insert(DmaBufFile::new(buf, access_mode), fd_flags)?;
    Ok(fd.into())
}

/// Installs `buf` as a new read/write `dma-buf` file descriptor (public API for
/// external Layer 2 component crates).
pub fn export_fd_rw(buf: Arc<DmaBuf>, cloexec: bool) -> Result<i32> {
    let fd_flags = if cloexec {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    export_fd(buf, AccessMode::O_RDWR, fd_flags)
}

/// Installs `buf` with a delegated VMO mapping as a new `dma-buf` file
/// descriptor in the current process (public API for external Layer 2 crates
/// such as `aster-drm` PRIME export).
pub fn export_fd_with_vmo(
    buf: Arc<DmaBuf>,
    vmo: VmoHandle,
    writable: bool,
    cloexec: bool,
) -> Result<i32> {
    let access_mode = if writable {
        AccessMode::O_RDWR
    } else {
        AccessMode::O_RDONLY
    };
    let fd_flags = if cloexec {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    let current_task = Task::current().ok_or_else(|| errno!(ESRCH, "no current task"))?;
    let thread_local = current_task
        .as_thread_local()
        .ok_or_else(|| errno!(ESRCH, "no thread-local storage"))?;
    let file_table = thread_local.borrow_file_table();
    let fd =
        file_table.lock_and_insert(DmaBufFile::new_with_vmo(buf, access_mode, vmo), fd_flags)?;
    Ok(fd.into())
}

#[derive(Debug)]
struct IoMemDmaBufMapHandle;

impl MappedObject for IoMemDmaBufMapHandle {
    fn dup_at_offset(&self, _offset: usize) -> Box<dyn MappedObject> {
        Box::new(Self)
    }
}

struct IoMemDmaBufFile {
    common: FileCommon,
    exp_name: &'static str,
    iomem: ostd::io::IoMem,
    size: usize,
}

impl Debug for IoMemDmaBufFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IoMemDmaBufFile")
            .field("exp_name", &self.exp_name)
            .field("size", &self.size)
            .finish()
    }
}

impl Mappable for IoMemDmaBufFile {
    fn map(&self, offset: usize, mut handle: MapHandle) -> Result<Box<dyn MappedObject>> {
        if offset >= self.size {
            return Err(errno!(EINVAL, "iomem dmabuf mmap offset out of range"));
        }
        let len = self.size - offset;
        let sliced = self.iomem.slice(offset..offset + len);
        handle.map_iomem(0, sliced);
        Ok(Box::new(IoMemDmaBufMapHandle))
    }
}

impl Pollable for IoMemDmaBufFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileLike for IoMemDmaBufFile {
    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn mappable(&self, _request: FileMmapRequest) -> Result<MappableObject<'_>> {
        Ok(MappableObject::Device(self))
    }

    fn seek(&self, seek_from: SeekFrom) -> Result<usize> {
        match seek_from {
            SeekFrom::Start(0) | SeekFrom::Current(0) => Ok(0),
            SeekFrom::End(0) => Ok(self.size),
            _ => Err(errno!(EINVAL)),
        }
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            DMA_BUF_IOCTL_SYNC | DMA_BUF_SET_NAME_A | DMA_BUF_SET_NAME_B => Ok(0),
            _ => Err(errno!(ENOTTY)),
        }
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _fd_flags: FdFlags) -> Box<dyn Display> {
        struct Info {
            size: usize,
            exp_name: &'static str,
        }
        impl Display for Info {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                writeln!(f, "size:\t{}", self.size)?;
                writeln!(f, "exp_name:\t{}", self.exp_name)
            }
        }
        Box::new(Info {
            size: self.size,
            exp_name: self.exp_name,
        })
    }
}

/// Installs an mmap-able `IoMem` region as an anonymous `dma-buf`-compatible
/// file descriptor in the current process (e.g. NPU on-chip SRAM).
pub fn export_iomem_fd(
    exp_name: &'static str,
    iomem: ostd::io::IoMem,
    size: usize,
    cloexec: bool,
) -> Result<i32> {
    let file = Arc::new(IoMemDmaBufFile {
        common: FileCommon::new(
            AnonInodeFs::new_path(|_| "dmabuf:[iomem]".to_string()),
            AccessMode::O_RDWR,
            StatusFlags::empty(),
        ),
        exp_name,
        iomem,
        size,
    });
    let fd_flags = if cloexec {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    let current_task = Task::current().ok_or_else(|| errno!(ESRCH, "no current task"))?;
    let thread_local = current_task
        .as_thread_local()
        .ok_or_else(|| errno!(ESRCH, "no thread-local storage"))?;
    let file_table = thread_local.borrow_file_table();
    let fd = file_table.lock_and_insert(file, fd_flags)?;
    Ok(fd.into())
}

/// Extracts the underlying [`DmaBuf`] from a `FileLike` if it is a [`DmaBufFile`].
pub(crate) fn lookup_file(file: &dyn FileLike) -> Option<Arc<DmaBuf>> {
    file.downcast_ref::<DmaBufFile>().map(DmaBufFile::dmabuf)
}

/// Resolves a userspace file descriptor into its underlying [`DmaBuf`].
pub fn import_fd(fd: i32) -> Result<Arc<DmaBuf>> {
    let current_task = Task::current().ok_or_else(|| errno!(ESRCH, "no current task"))?;
    let thread_local = current_task
        .as_thread_local()
        .ok_or_else(|| errno!(ESRCH, "no thread-local storage"))?;
    let file_table = thread_local.borrow_file_table();
    let file_table_locked = file_table.read();
    let file = file_table_locked.get_file(fd.try_into().map_err(|_| errno!(EBADF))?)?;
    lookup_file(&**file).ok_or_else(|| errno!(EINVAL, "fd is not a dma-buf"))
}

// ---------------------------------------------------------------------------
// Generic `/dev/dma_heap/<name>` character device framework
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct DmaHeapOpenFile {
    heap_name: &'static str,
}

impl Pollable for DmaHeapOpenFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for DmaHeapOpenFile {
    fn read_at(
        &self,
        _offset: usize,
        _writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Ok(0)
    }

    fn write_at(
        &self,
        _offset: usize,
        reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Ok(reader.remain())
    }
}

impl PerOpenFileOps for DmaHeapOpenFile {
    fn check_seekable(&self) -> Result<()> {
        Err(errno!(ESPIPE))
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl(&self, _path: &crate::fs::vfs::path::Path, raw_ioctl: RawIoctl) -> Result<i32> {
        if raw_ioctl.cmd() != DMA_HEAP_IOCTL_ALLOC {
            return Err(errno!(ENOTTY, "unsupported dma_heap ioctl"));
        }
        let mut req: DmaHeapAllocationData = current_userspace!().read_val(raw_ioctl.arg())?;
        let uncached = (req.fd_flags & O_SYNC_MASK) != 0;
        let buf = if let Some(heap) = find_heap(self.heap_name) {
            heap.alloc(req.len as usize, uncached)
        } else {
            alloc_contiguous_with_cache(req.len as usize, uncached)
        }
        .map_err(dmabuf_error_to_errno)?;

        let fd_flags = if (req.fd_flags & O_CLOEXEC_BIT) != 0 {
            FdFlags::CLOEXEC
        } else {
            FdFlags::empty()
        };
        let fd = export_fd(buf, AccessMode::O_RDWR, fd_flags)?;
        req.fd = fd as u32;
        current_userspace!().write_val(raw_ioctl.arg(), &req)?;
        Ok(0)
    }
}

#[derive(Debug)]
struct DmaHeapCharDevice {
    id: DeviceId,
    node_name: &'static str,
    heap_name: &'static str,
}

impl Device for DmaHeapCharDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::with_mode(self.node_name, mkmod!(a+rw)).ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(DmaHeapOpenFile {
            heap_name: self.heap_name,
        }))
    }
}

/// Registers a [`DmaHeap`] in the global `aster-dmabuf` registry and exposes it
/// as a `/dev/<node_name>` character device (e.g. `"dma_heap/system"`).
pub fn register_dma_heap_device(
    minor: u32,
    node_name: &'static str,
    heap: Arc<dyn DmaHeap>,
) -> Result<()> {
    let heap_name = heap.name();
    register_heap(heap);
    let dev = Arc::new(DmaHeapCharDevice {
        id: DeviceId::new(MajorId::new(DMA_HEAP_MAJOR), MinorId::new(minor)),
        node_name,
        heap_name,
    });
    char::register(dev)
}

static SYSTEM_HEAP_REGISTERED: Once<()> = Once::new();
static DEFAULT_SYSTEM_DOMAIN: Once<Arc<dyn aster_iommu::DmaDomain>> = Once::new();

/// Formats live heterogeneous DMA and coherency telemetry for `/proc/asterinas_dma`.
pub(crate) fn dma_snapshot_line() -> String {
    let stats = aster_dmabuf::global_coherency_snapshot();
    let domain = default_system_domain();
    let caps = domain.capabilities();
    alloc::format!(
        "raw_paddr_escape_hatches=0 buffers_created={} uncached_buffers_created={} coherency_flushes_executed={} coherency_flushes_elided={} alias_rejections={} default_domain={} domain_coherent={} domain_requires_contiguous={} domain_min={:#x} domain_max={:#x}\n",
        stats.buffers_created,
        stats.uncached_buffers_created,
        stats.flushes_executed,
        stats.flushes_elided,
        stats.alias_rejections,
        domain.name(),
        u8::from(caps.is_cache_coherent),
        u8::from(caps.requires_contiguous),
        caps.min_device_addr,
        caps.max_device_addr,
    )
}

/// Returns the platform's default direct-addressing [`aster_iommu::DmaDomain`].
///
/// Platforms that register a preferred DRAM window (such as EIC7700X Die-0
/// `0x8000_0000..0x1_0000_0000`) receive a bounded non-coherent
/// [`aster_iommu::WindowDomain`]; cache-coherent platforms (such as `x86_64`)
/// receive a full-64-bit [`aster_iommu::IdentityDomain`].
pub fn default_system_domain() -> Arc<dyn aster_iommu::DmaDomain> {
    Arc::clone(DEFAULT_SYSTEM_DOMAIN.call_once(|| {
        if let Some(range) =
            aster_dmabuf::platform_dma_ops().and_then(|ops| ops.preferred_dram_range())
            && range.start < range.end
        {
            Arc::new(aster_iommu::WindowDomain::new(
                aster_iommu::DomainId(0),
                "platform-dram-window",
                range.start as u64,
                (range.end - 1) as u64,
                false,
            ))
        } else if aster_iommu::X86VtdDomain::is_available() {
            Arc::new(aster_iommu::X86VtdDomain::new(
                aster_iommu::DomainId(0),
                "x86-vtd",
            ))
        } else {
            Arc::new(aster_iommu::IdentityDomain::new(
                aster_iommu::DomainId(0),
                "system-identity",
                cfg!(target_arch = "x86_64"),
            ))
        }
    }))
}

/// Ensures the default hardware-agnostic `/dev/dma_heap/system` node exists.
///
/// Platform/SoC providers may later override the `"system"` heap backing in
/// `aster_dmabuf::register_heap(...)` (for example with a boot-reserved CMA/MMZ
/// pool) and `/dev/dma_heap/system` will automatically dispatch to it.
pub fn init_in_first_kthread() {
    SYSTEM_HEAP_REGISTERED.call_once(|| {
        let _ = register_dma_heap_device(0, "dma_heap/system", Arc::new(SystemContiguousHeap));
    });
}

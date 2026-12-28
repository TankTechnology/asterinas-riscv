// SPDX-License-Identifier: MPL-2.0

//! File-backed block devices. File descriptions and mounts pin the binding.
//! The state lock protects configuration only. Never perform I/O, copy user
//! memory, drop a backing file or complete a bio while holding it.

use aster_block::{
    BlockDevice, BlockDeviceMeta, SECTOR_SIZE,
    bio::{BioEnqueueError, BioStatus, BioType, SubmittedBio},
};
use aster_systree::{
    Error as SysTreeError, NormalNodeFields, Result as SysTreeResult, SysAttrSetBuilder, SysObj,
    SysPerms, SysStr, inherit_sys_leaf_node,
};
use aster_util::printer::VmPrinter;
use device_id::{DeviceId, MajorId, MinorId};
use ostd::{mm::VmIo, task::Task};

use crate::{
    context::current_userspace,
    device::{
        Device, DeviceType,
        registry::{block::handle_common_block_ioctl, char},
    },
    events::IoEvents,
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{FileLike, InodeType, PerOpenFileOps, StatusFlags, SyncMode},
        vfs::{inode::FileOps, path::Path},
    },
    prelude::*,
    process::{
        UserNamespace,
        credentials::capabilities::CapSet,
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable},
    },
    security::lsm::hooks as lsm_hooks,
    util::ioctl::RawIoctl,
};

mod sysfs;

/// Number of loop devices to pre-create.
const NUM_LOOP_DEVICES: u32 = 8;

/// Linux magic byte for loop ioctls is 'L' = 0x4C.
const LOOP_MAGIC: u8 = 0x4C;

/// ioctl command numbers (from linux/loop.h).
const LOOP_SET_FD: u32 = 0x4C00;
const LOOP_CLR_FD: u32 = 0x4C01;
const LOOP_SET_STATUS: u32 = 0x4C02;
const LOOP_GET_STATUS: u32 = 0x4C03;
const LOOP_SET_STATUS64: u32 = 0x4C04;
const LOOP_GET_STATUS64: u32 = 0x4C05;
const LOOP_CHANGE_FD: u32 = 0x4C06;
const LOOP_SET_CAPACITY: u32 = 0x4C07;
const LOOP_SET_DIRECT_IO: u32 = 0x4C08;
const LOOP_SET_BLOCK_SIZE: u32 = 0x4C09;
const LOOP_CONFIGURE: u32 = 0x4C0A;
const LOOP_CTL_GET_FREE: u32 = 0x4C82;

/// `lo_flags` bits (from linux/loop.h).
const LO_FLAGS_READ_ONLY: u32 = 1;
const LO_FLAGS_AUTOCLEAR: u32 = 4;
const LO_FLAGS_PARTSCAN: u32 = 8;
const LO_FLAGS_DIRECT_IO: u32 = 16;
/// Field offsets in `struct loop_info` (the legacy ioctl ABI, 160 bytes on
/// 64-bit; see `linux/loop.h`).
mod loop_info {
    pub(super) const SIZE: usize = 160;
    pub(super) const LO_FLAGS: usize = 32;
    pub(super) const LO_NAME: usize = 36;
}

/// Field offsets in `struct loop_info64` (232 bytes on 64-bit).
mod loop_info64 {
    pub(super) const SIZE: usize = 232;
    pub(super) const LO_SIZELIMIT: usize = 32;
    pub(super) const LO_FLAGS: usize = 52;
    pub(super) const LO_FILE_NAME: usize = 56;
}

/// Field offsets in `struct loop_config` (304 bytes on 64-bit).
mod loop_config {
    pub(super) const SIZE: usize = 304;
    pub(super) const FD: usize = 0;
    pub(super) const BLOCK_SIZE: usize = 4;
    pub(super) const INFO: usize = 8;
}

/// Size of the `lo_name`/`lo_file_name` field in `struct loop_info{,64}`.
const LO_NAME_SIZE: usize = 64;

/// The maximum block size accepted by `LOOP_SET_BLOCK_SIZE`/`LOOP_CONFIGURE`
/// (one page, matching Linux's `BLOCK_MAX_BLOCK_SIZE`).
const MAX_LOOP_BLOCK_SIZE: usize = 4096;
/// Reads a `u32` field from an ioctl struct buffer.
fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap())
}

/// Reads a `u64` field from an ioctl struct buffer.
fn read_u64(buf: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(buf[offset..offset + 8].try_into().unwrap())
}

/// Writes a `u32` field into an ioctl struct buffer.
fn write_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Writes a `u64` field into an ioctl struct buffer.
fn write_u64(buf: &mut [u8], offset: usize, value: u64) {
    buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

/// Checks that a loop block size is valid (a power of two within
/// `[512, MAX_LOOP_BLOCK_SIZE]`), matching Linux's `loop_validate_block_size`.
fn is_valid_block_size(block_size: usize) -> bool {
    (512..=MAX_LOOP_BLOCK_SIZE).contains(&block_size) && block_size.is_power_of_two()
}

#[derive(Clone)]
struct Binding {
    file: Arc<dyn FileLike>,
    path: String,
    flags: u32,
    name: [u8; LO_NAME_SIZE],
    offset: usize,
    limit: u64,
    size: usize,
    block_size: usize,
}

impl Binding {
    fn new(fd: i32) -> Result<Self> {
        let task = Task::current().ok_or_else(|| Error::new(Errno::ESRCH))?;
        let local = task
            .as_thread_local()
            .ok_or_else(|| Error::new(Errno::ESRCH))?;
        let file = local
            .borrow_file_table()
            .read()
            .get_file(fd.try_into()?)?
            .clone();
        file.check_not_path_only()?;
        let inode = file.as_inode_handle_or_err()?;
        let path = inode.path();
        if path.type_() != InodeType::File || !file.access_mode().is_readable() {
            return Err(errno!(EINVAL, "expected a readable regular file"));
        }
        // A loop-backed filesystem cannot itself supply backing storage. Avoid
        // recursive block submissions and filesystem reference cycles.
        match path.fs().name() {
            "ramfs" | "tmpfs" => {}
            "ext2" if path.fs().sb().container_dev_id.major() != MajorId::new(7) => {}
            _ => return Err(errno!(EOPNOTSUPP, "unsupported loop backing filesystem")),
        }
        let path = local
            .borrow_fs()
            .resolver()
            .read()
            .make_abs_path(path)
            .into_string();
        let flags = if file.access_mode().is_writable() {
            0
        } else {
            LO_FLAGS_READ_ONLY
        };
        let mut b = Self {
            file,
            path,
            flags,
            name: [0; LO_NAME_SIZE],
            offset: 0,
            limit: 0,
            size: 0,
            block_size: SECTOR_SIZE,
        };
        b.refresh();
        Ok(b)
    }

    fn refresh(&mut self) {
        let available = self.file.path().size().saturating_sub(self.offset);
        self.size = if self.limit == 0 {
            available
        } else {
            available.min(self.limit as usize)
        } / SECTOR_SIZE
            * SECTOR_SIZE;
    }

    fn set_info(&mut self, buf: &[u8], legacy: bool, configure: bool) -> Result<()> {
        let (offset, limit, flags, name) = if legacy {
            (
                u64::from(read_u32(buf, 24)),
                0,
                read_u32(buf, loop_info::LO_FLAGS),
                loop_info::LO_NAME,
            )
        } else {
            (
                read_u64(buf, 24),
                read_u64(buf, loop_info64::LO_SIZELIMIT),
                read_u32(buf, loop_info64::LO_FLAGS),
                loop_info64::LO_FILE_NAME,
            )
        };
        if offset > i64::MAX as u64 || limit > i64::MAX as u64 {
            return Err(Error::new(Errno::EOVERFLOW));
        }
        if configure {
            if flags
                & !(LO_FLAGS_READ_ONLY
                    | LO_FLAGS_AUTOCLEAR
                    | LO_FLAGS_PARTSCAN
                    | LO_FLAGS_DIRECT_IO)
                != 0
            {
                return Err(Error::new(Errno::EINVAL));
            }
            self.flags |= flags & (LO_FLAGS_READ_ONLY | LO_FLAGS_DIRECT_IO);
        }
        self.flags = (self.flags & !LO_FLAGS_AUTOCLEAR) | (flags & LO_FLAGS_AUTOCLEAR);
        self.offset = offset as usize;
        self.limit = limit;
        self.name.copy_from_slice(&buf[name..name + LO_NAME_SIZE]);
        self.name[LO_NAME_SIZE - 1] = 0;
        self.refresh();
        self.check_direct()?;
        if (flags | self.flags) & LO_FLAGS_PARTSCAN != 0 {
            self.check_empty_partition_table()?;
            self.flags |= LO_FLAGS_PARTSCAN;
        }
        Ok(())
    }
    fn check_direct(&self) -> Result<()> {
        if self.flags & LO_FLAGS_DIRECT_IO != 0
            && (self.file.path().fs().name() != "ext2"
                || self.block_size < aster_block::BLOCK_SIZE
                || !self.offset.is_multiple_of(aster_block::BLOCK_SIZE))
        {
            return Err(errno!(
                EINVAL,
                "direct loop I/O requires aligned ext2 blocks"
            ));
        }
        Ok(())
    }

    // Dynamic child devices require lifetime tracking beyond the whole disk.
    // Scan the header, but do not claim a successful scan of a partitioned image.
    fn check_empty_partition_table(&self) -> Result<()> {
        if self.size < SECTOR_SIZE {
            return Ok(());
        }
        let mut header = [0u8; SECTOR_SIZE];
        let read = self.file.read_at(
            self.offset,
            &mut VmWriter::from(&mut header[..]).to_fallible(),
        )?;
        if read != SECTOR_SIZE {
            return Err(Error::new(Errno::EIO));
        }
        if header[510..] == [0x55, 0xaa]
            && header[446..510].chunks_exact(16).any(|entry| entry[4] != 0)
        {
            return Err(errno!(
                EOPNOTSUPP,
                "partitioned loop devices are unsupported"
            ));
        }
        Ok(())
    }

    fn transfer(&self, bio: &SubmittedBio) -> Result<()> {
        if bio.type_() == BioType::Flush {
            return self.file.sync(SyncMode::Full);
        }
        if bio.type_() == BioType::Write && self.flags & LO_FLAGS_READ_ONLY != 0 {
            return Err(Error::new(Errno::EROFS));
        }
        let range = bio.sid_range();
        if bio.sid_offset() != 0
            || range.start > range.end
            || range.end.to_raw() > (self.size / SECTOR_SIZE) as u64
        {
            return Err(Error::new(Errno::EIO));
        }
        let mut pos = range.start.to_raw() as usize * SECTOR_SIZE;
        let end = range.end.to_raw() as usize * SECTOR_SIZE;
        if bio
            .segments()
            .iter()
            .try_fold(pos, |n, s| n.checked_add(s.nbytes()))
            != Some(end)
        {
            return Err(Error::new(Errno::EIO));
        }
        let mut buf = alloc::vec![0u8; aster_block::BLOCK_SIZE];
        for seg in bio.segments() {
            let mut start = 0;
            while start < seg.nbytes() {
                let n = buf.len().min(seg.nbytes() - start);
                let slice = &mut buf[..n];
                let count = match bio.type_() {
                    BioType::Read => {
                        let n = self.file.as_inode_handle_or_err()?.read_backing_at(
                            self.offset + pos,
                            &mut VmWriter::from(&mut *slice).to_fallible(),
                            self.flags & LO_FLAGS_DIRECT_IO != 0,
                        )?;
                        if n != slice.len() {
                            return Err(Error::new(Errno::EIO));
                        }
                        seg.write_from_device(start, slice)?;
                        n
                    }
                    BioType::Write => {
                        seg.read_for_device(start, slice)?;
                        self.file.as_inode_handle_or_err()?.write_backing_at(
                            self.offset + pos,
                            &mut VmReader::from(&*slice).to_fallible(),
                            self.flags & LO_FLAGS_DIRECT_IO != 0,
                        )?
                    }
                    BioType::Flush => unreachable!(),
                };
                if count != n {
                    return Err(Error::new(Errno::EIO));
                }
                start += n;
                pos += n;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    binding: Option<Arc<Binding>>,
    opens: usize,
    mounts: usize,
}

pub(crate) struct LoopDevice {
    id: DeviceId,
    name: String,
    state: Arc<Mutex<State>>,
}

impl Debug for LoopDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.name)
    }
}

impl LoopDevice {
    pub(super) fn attributes(&self) -> Arc<dyn SysObj> {
        sysfs::LoopInfoSysNode::new(self.state.clone())
    }

    pub(super) fn read_only(&self) -> bool {
        self.state
            .lock()
            .binding
            .as_ref()
            .is_some_and(|b| b.flags & LO_FLAGS_READ_ONLY != 0)
    }

    fn binding(&self) -> Result<Arc<Binding>> {
        self.state
            .lock()
            .binding
            .clone()
            .ok_or_else(|| Error::new(Errno::ENXIO))
    }

    pub(super) fn open(&self) -> OpenLoop {
        self.state.lock().opens += 1;
        OpenLoop(self.this())
    }
    // The minor indexes the permanent registration array, never user input.
    fn this(&self) -> Arc<LoopDevice> {
        DEVICES.lock()[self.id.minor().get() as usize].clone()
    }

    fn release(&self, mount: bool) {
        let mut state = self.state.lock();
        if mount {
            state.mounts -= 1;
        } else {
            state.opens -= 1;
        }
        if state.opens == 0
            && state.mounts == 0
            && state
                .binding
                .as_ref()
                .is_some_and(|b| b.flags & LO_FLAGS_AUTOCLEAR != 0)
        {
            let old = state.binding.take();
            drop(state);
            drop(old);
        }
    }
}

impl BlockDevice for LoopDevice {
    fn enqueue(&self, bio: SubmittedBio) -> core::result::Result<(), BioEnqueueError> {
        let result = self.binding().and_then(|b| b.transfer(&bio));
        bio.complete(if result.is_ok() {
            BioStatus::Complete
        } else {
            BioStatus::IoError
        });
        Ok(())
    }

    fn metadata(&self) -> BlockDeviceMeta {
        BlockDeviceMeta {
            max_nr_segments_per_bio: 128,
            nr_sectors: self
                .state
                .lock()
                .binding
                .as_ref()
                .map_or(0, |b| b.size / SECTOR_SIZE),
        }
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn id(&self) -> DeviceId {
        self.id
    }
}

// Filesystems keep an Arc to their device after the caller closes the fd.
#[derive(Debug)]
struct MountedLoop(Arc<LoopDevice>);
impl BlockDevice for MountedLoop {
    fn enqueue(&self, bio: SubmittedBio) -> core::result::Result<(), BioEnqueueError> {
        self.0.enqueue(bio)
    }

    fn metadata(&self) -> BlockDeviceMeta {
        self.0.metadata()
    }

    fn name(&self) -> &str {
        self.0.name()
    }

    fn id(&self) -> DeviceId {
        self.0.id()
    }
}

impl Drop for MountedLoop {
    fn drop(&mut self) {
        self.0.release(true)
    }
}

pub(crate) fn pin_mount(device: Arc<dyn BlockDevice>) -> Result<Arc<dyn BlockDevice>> {
    let Some(disk) = device.downcast_ref::<LoopDevice>() else {
        return Ok(device);
    };
    let mut state = disk.state.lock();
    if state.binding.is_none() {
        return Err(Error::new(Errno::ENXIO));
    }
    state.mounts += 1;
    drop(state);
    Ok(Arc::new(MountedLoop(disk.this())))
}

pub(super) struct OpenLoop(Arc<LoopDevice>);
impl Drop for OpenLoop {
    fn drop(&mut self) {
        self.0.release(false)
    }
}

impl FileOps for OpenLoop {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let total = writer.avail();
        if total == 0 {
            return Ok(0);
        }
        // Pin the binding across the entire operation, including any sector
        // read-modify-write, so a concurrent clear cannot redirect a write.
        let binding = self.0.binding()?;
        let device_size = binding.size;
        if offset >= device_size {
            return Ok(0);
        }
        let read_len = total.min(device_size - offset);
        {
            let mut limited_writer = writer.clone_exclusive();
            limited_writer.limit(read_len);
            let bd: &dyn BlockDevice = self.0.as_ref();
            VmIo::read(bd, offset, &mut limited_writer)?;
        }
        writer.skip(read_len);
        Ok(read_len)
    }

    fn write_at(
        &self,
        offset: usize,
        reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        if self.0.read_only() {
            return Err(errno!(EROFS, "the loop device is read-only"));
        }

        let total = reader.remain();
        if total == 0 {
            return Ok(0);
        }
        // Pin the binding across the entire operation, including any sector
        // read-modify-write, so a concurrent clear cannot redirect a write.
        let binding = self.0.binding()?;
        let device_size = binding.size;
        if offset >= device_size {
            return Err(errno!(
                ENOSPC,
                "the write offset is beyond the block device"
            ));
        }
        let write_len = total.min(device_size - offset);
        {
            let mut limited_reader = reader.clone();
            limited_reader.limit(write_len);
            let bd: &dyn BlockDevice = self.0.as_ref();
            VmIo::write(bd, offset, &mut limited_reader)?;
        }
        reader.skip(write_len);
        Ok(write_len)
    }
}

impl Pollable for OpenLoop {
    fn poll(&self, mask: IoEvents, _: Option<&mut PollHandle>) -> IoEvents {
        let events = IoEvents::IN | IoEvents::OUT;
        events & mask
    }
}

impl PerOpenFileOps for OpenLoop {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }

    fn seek_end(&self) -> Result<Option<usize>> {
        Ok(Some(self.0.metadata().nr_sectors * SECTOR_SIZE))
    }

    fn sync(&self, mode: SyncMode) -> Result<()> {
        self.0.binding()?.file.sync(mode)
    }

    fn ioctl(&self, _path: &Path, raw: RawIoctl) -> Result<i32> {
        let cmd = raw.cmd();
        let arg = raw.arg();
        if cmd >> 8 != u32::from(LOOP_MAGIC) {
            let b = self.0.state.lock().binding.clone();
            return handle_common_block_ioctl(
                raw,
                b.as_ref().map_or(0, |b| b.size / SECTOR_SIZE),
                b.as_ref()
                    .is_some_and(|b| b.flags & LO_FLAGS_READ_ONLY != 0),
                b.map_or(SECTOR_SIZE, |b| b.block_size) as i32,
            );
        }
        if matches!(cmd, LOOP_GET_STATUS | LOOP_GET_STATUS64) {
            let b = self.0.binding()?;
            let mut buf = [0u8; loop_info64::SIZE];
            let (n, flags, name) = if cmd == LOOP_GET_STATUS {
                write_u32(&mut buf, 0, self.0.id.minor().get());
                write_u32(
                    &mut buf,
                    24,
                    b.offset
                        .try_into()
                        .map_err(|_| Error::new(Errno::EOVERFLOW))?,
                );
                (loop_info::SIZE, loop_info::LO_FLAGS, loop_info::LO_NAME)
            } else {
                write_u64(&mut buf, 24, b.offset as u64);
                write_u64(&mut buf, loop_info64::LO_SIZELIMIT, b.limit);
                write_u32(&mut buf, 40, self.0.id.minor().get());
                (
                    loop_info64::SIZE,
                    loop_info64::LO_FLAGS,
                    loop_info64::LO_FILE_NAME,
                )
            };
            write_u32(&mut buf, flags, b.flags);
            buf[name..name + LO_NAME_SIZE].copy_from_slice(&b.name);
            current_userspace!().write_bytes(arg, &buf[..n])?;
            return Ok(0);
        }
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            current_thread!().as_posix_thread().unwrap(),
            CapSet::SYS_ADMIN,
        ))?;
        match cmd {
            LOOP_SET_FD | LOOP_CONFIGURE => {
                let binding = if cmd == LOOP_SET_FD {
                    Binding::new(arg as i32)?
                } else {
                    let mut buf = [0; loop_config::SIZE];
                    current_userspace!().read_bytes(arg, &mut buf)?;
                    let bs = read_u32(&buf, loop_config::BLOCK_SIZE) as usize;
                    if bs != 0 && !is_valid_block_size(bs) {
                        return Err(Error::new(Errno::EINVAL));
                    }
                    let mut b = Binding::new(read_u32(&buf, loop_config::FD) as i32)?;
                    b.block_size = bs.max(SECTOR_SIZE);
                    b.set_info(&buf[loop_config::INFO..], false, true)?;
                    b
                };
                let mut state = self.0.state.lock();
                if state.binding.is_some() {
                    return Err(Error::new(Errno::EBUSY));
                }
                state.binding = Some(Arc::new(binding));
            }
            LOOP_CLR_FD => {
                let mut state = self.0.state.lock();
                // In particular, do not detach between the read and write
                // halves of a partial-sector write on the same descriptor.
                if state
                    .binding
                    .as_ref()
                    .is_some_and(|b| Arc::strong_count(b) > 1)
                {
                    return Err(Error::new(Errno::EBUSY));
                }
                if state.opens > 1 || state.mounts > 0 {
                    let b = state
                        .binding
                        .as_mut()
                        .ok_or_else(|| Error::new(Errno::ENXIO))?;
                    Arc::get_mut(b)
                        .ok_or_else(|| Error::new(Errno::EBUSY))?
                        .flags |= LO_FLAGS_AUTOCLEAR;
                } else {
                    let old = state
                        .binding
                        .take()
                        .ok_or_else(|| Error::new(Errno::ENXIO))?;
                    drop(state);
                    drop(old);
                }
            }
            LOOP_SET_STATUS | LOOP_SET_STATUS64 | LOOP_CHANGE_FD | LOOP_SET_CAPACITY
            | LOOP_SET_BLOCK_SIZE | LOOP_SET_DIRECT_IO => {
                if cmd == LOOP_SET_BLOCK_SIZE && !is_valid_block_size(arg) {
                    return Err(Error::new(Errno::EINVAL));
                }
                let old = self.0.binding()?;
                let mut new = (*old).clone();
                match cmd {
                    LOOP_SET_STATUS | LOOP_SET_STATUS64 => {
                        let legacy = cmd == LOOP_SET_STATUS;
                        let mut buf = [0; loop_info64::SIZE];
                        let n = if legacy {
                            loop_info::SIZE
                        } else {
                            loop_info64::SIZE
                        };
                        current_userspace!().read_bytes(arg, &mut buf[..n])?;
                        new.set_info(&buf, legacy, false)?;
                    }
                    LOOP_CHANGE_FD => {
                        if old.flags & LO_FLAGS_READ_ONLY == 0 {
                            return Err(Error::new(Errno::EINVAL));
                        }
                        let replacement = Binding::new(arg as i32)?;
                        new.file = replacement.file;
                        new.path = replacement.path;
                        new.refresh();
                        if new.size != old.size {
                            return Err(Error::new(Errno::EINVAL));
                        }
                    }
                    LOOP_SET_CAPACITY => new.refresh(),
                    LOOP_SET_BLOCK_SIZE => new.block_size = arg,
                    LOOP_SET_DIRECT_IO => {
                        if arg != 0 {
                            new.flags |= LO_FLAGS_DIRECT_IO;
                        } else {
                            new.flags &= !LO_FLAGS_DIRECT_IO;
                        }
                    }
                    _ => unreachable!(),
                }
                new.check_direct()?;
                if new.flags & LO_FLAGS_PARTSCAN != 0
                    && matches!(cmd, LOOP_SET_CAPACITY | LOOP_CHANGE_FD)
                {
                    new.check_empty_partition_table()?;
                }
                // The file lookup and user copies above can sleep. Do not publish a
                // configuration prepared for an old binding or change an active mount.
                let mut state = self.0.state.lock();
                if state.mounts > 0
                    || !state.binding.as_ref().is_some_and(|b| Arc::ptr_eq(b, &old))
                    || Arc::strong_count(&old) != 2
                {
                    return Err(Error::new(Errno::EBUSY));
                }
                state.binding = Some(Arc::new(new));
            }
            _ => return Err(Error::new(Errno::ENOTTY)),
        }
        Ok(0)
    }
}

struct LoopControlDevice {
    id: DeviceId,
}

impl LoopControlDevice {
    fn new(id: DeviceId) -> Arc<Self> {
        Arc::new(Self { id })
    }
}

impl Device for LoopControlDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::new("loop-control").ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(LoopControlFile))
    }
}

struct LoopControlFile;

impl FileOps for LoopControlFile {
    fn read_at(
        &self,
        _offset: usize,
        _writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        return Err(errno!(EINVAL, "loop-control does not support read"));
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        return Err(errno!(EINVAL, "loop-control does not support write"));
    }
}

impl Pollable for LoopControlFile {
    fn poll(&self, _mask: IoEvents, _: Option<&mut PollHandle>) -> IoEvents {
        IoEvents::empty()
    }
}

impl PerOpenFileOps for LoopControlFile {
    fn check_seekable(&self) -> Result<()> {
        return Err(errno!(ESPIPE, "loop-control is not seekable"));
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        let cmd = raw_ioctl.cmd();
        if ((cmd >> 8) & 0xFF) as u8 != LOOP_MAGIC {
            return Err(errno!(ENOTTY, "unknown ioctl"));
        }

        match cmd {
            LOOP_CTL_GET_FREE => {
                let devices = DEVICES.lock();
                for (i, device) in devices.iter().enumerate() {
                    if device.state.lock().binding.is_none() {
                        return Ok(i as i32);
                    }
                }
                return Err(errno!(ENFILE, "no free loop devices"));
            }
            _ => return Err(errno!(ENOTTY, "unknown ioctl")),
        }
    }
}

static DEVICES: Mutex<Vec<Arc<LoopDevice>>> = Mutex::new(Vec::new());
static MAJOR: Mutex<Option<aster_block::MajorIdOwner>> = Mutex::new(None);
static CONTROL: Mutex<Option<char::MajorIdOwner>> = Mutex::new(None);

pub(super) fn init() {
    let Ok(major) = aster_block::acquire_major(MajorId::new(7), "loop") else {
        warn!("loop major occupied");
        return;
    };
    let Ok(ctl) = char::allocate_major("loop-control") else {
        warn!("no loop-control major");
        return;
    };
    let mut devices = DEVICES.lock();
    for n in 0..NUM_LOOP_DEVICES {
        let device = Arc::new(LoopDevice {
            id: DeviceId::new(major.get(), MinorId::new(n)),
            name: alloc::format!("loop{n}"),
            state: Arc::new(Mutex::new(State::default())),
        });
        aster_block::register(device.clone()).expect("loop major is exclusively owned");
        devices.push(device);
    }
    *MAJOR.lock() = Some(major);
    drop(devices);
    if char::register(LoopControlDevice::new(DeviceId::new(
        ctl.get(),
        MinorId::new(237),
    )))
    .is_ok()
    {
        *CONTROL.lock() = Some(ctl);
    }
}

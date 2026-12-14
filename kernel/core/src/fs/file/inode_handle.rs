// SPDX-License-Identifier: MPL-2.0

//! Opened Inode-backed File Handle

use core::fmt::Display;

use super::{
    AccessMode, CreationFlags, FileCommon, FileLike, InodeType, MappableObject,
    SettableStatusFlags, StatusFlags, SyncMode,
    file_table::FdFlags,
    flock::FlockItem,
    lease::{OpenKind, OpenPermit},
};
use crate::{
    events::IoEvents,
    fs::{
        utils::DirentVisitor,
        vfs::{
            inode::{FallocMode, FileOps},
            inode_ext::InodeExt,
            path::{Path, PerMountFlags},
            range_lock::{RangeLockItem, RangeLockOwner, RangeLockType},
            xattr::clear_file_priv,
        },
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    util::ioctl::RawIoctl,
    vm::{
        page_cache::{ErrorObserver, Readahead},
        vmar::FileMmapRequest,
    },
};

pub(crate) struct InodeHandle {
    /// `open_file` is similar to the `file_private` field in Linux's `file` structure. If
    /// `open_file` is `Some(_)`, typical file operations including `read`, `write`, `poll`,
    /// and `ioctl` will be provided by the per-open file object instead of `path`.
    open_file: Option<Box<dyn PerOpenFileOps>>,
    offset: Mutex<usize>,
    /// Observer of this inode's data-cache writeback errors.
    inode_wb_error_observer: SpinLock<Option<ErrorObserver>>,
    /// Observer of the mounted filesystem's aggregated writeback errors.
    fs_wb_error_observer: Option<SpinLock<ErrorObserver>>,
    readahead: Readahead,
    open_permit: Option<OpenPermit>,
    /// Path and common states of the handle.
    //
    // This field is placed last so that its `Path` keeps the corresponding filesystem alive
    // while `open_file` is dropped, because releasing `open_file` may access that filesystem.
    //
    // Struct fields are dropped in declaration order.
    // Reference: <https://doc.rust-lang.org/reference/destructors.html>.
    common: FileCommon,
}

impl InodeHandle {
    /// Only called for a readable open without O_NOCTTY.
    pub(crate) fn try_acquire_terminal(&self) {
        if let Some(file) = &self.open_file {
            file.try_acquire_terminal();
        }
    }

    pub(crate) fn new(
        path: Path,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Result<Self> {
        let inode = path.inode();
        if !status_flags.contains(StatusFlags::O_PATH) {
            // "Opening a file or directory with the O_PATH flag requires no permissions on the
            // object itself".
            // Reference: <https://man7.org/linux/man-pages/man2/openat.2.html>
            inode.check_permission(access_mode.into())?;
        }

        Self::new_unchecked_access(path, access_mode, status_flags)
    }

    pub(crate) fn new_unchecked_access(
        path: Path,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Result<Self> {
        let kind = if access_mode.is_writable() {
            OpenKind::Write
        } else {
            OpenKind::Read
        };
        Self::open_with_kind(path, access_mode, status_flags, kind)
    }

    /// Called after the loader checks execute permission and mount flags.
    pub(crate) fn open_executable(path: Path) -> Result<Self> {
        Self::open_with_kind(
            path,
            AccessMode::O_RDONLY,
            StatusFlags::empty(),
            OpenKind::Execute,
        )
    }

    pub(crate) fn open_permit(&self) -> Option<&OpenPermit> {
        self.open_permit.as_ref()
    }

    fn open_with_kind(
        path: Path,
        mut access_mode: AccessMode,
        status_flags: StatusFlags,
        kind: OpenKind,
    ) -> Result<Self> {
        let inode = path.inode();
        let inode_type = inode.type_();
        let mut open_permit = None;
        let open_file = if status_flags.contains(StatusFlags::O_PATH) {
            // The file is opened with `O_PATH`. We follow Linux to report `O_RDONLY` here (e.g.,
            // in `/proc/[pid]/fdinfo/[n]`).
            access_mode = AccessMode::O_RDONLY;
            None
        } else if inode_type.is_device() && path.mount_node().flags().contains(PerMountFlags::NODEV)
        {
            return Err(errno!(
                EACCES,
                "the device special file is on a file system mounted with `nodev`"
            ));
        } else if inode_type.is_directory() && access_mode.is_writable() {
            return Err(errno!(EISDIR, "a directory cannot be opened writable"));
        } else if inode.type_() == InodeType::Socket {
            return Err(errno!(ENXIO, "a socket cannot be opened as a file"));
        } else {
            if inode_type.is_regular_file() {
                open_permit = Some(OpenPermit::acquire(
                    inode,
                    kind,
                    status_flags.contains(StatusFlags::O_NONBLOCK),
                )?);
            }
            inode
                .open(path.dentry(), access_mode, status_flags)
                .transpose()?
        };

        if access_mode.is_readable()
            && let Some(file) = &open_file
        {
            file.check_read_open()?;
        }

        let (inode_wb_error_observer, fs_wb_error_observer) =
            if !status_flags.contains(StatusFlags::O_PATH) {
                let inode_observer = inode
                    .writeback_error_record()
                    .map(|local_error_record| local_error_record.sample());
                let fs_observer = path
                    .fs()
                    .error_record()
                    .map(|fs_error_record| SpinLock::new(fs_error_record.sample()));
                (inode_observer, fs_observer)
            } else {
                (None, None)
            };

        Ok(Self {
            open_file,
            offset: Mutex::new(0),
            inode_wb_error_observer: SpinLock::new(inode_wb_error_observer),
            fs_wb_error_observer,
            readahead: Readahead::default(),
            open_permit,
            common: FileCommon::new(path, access_mode, status_flags),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        self.common.path()
    }

    /// Syncs this file's filesystem.
    ///
    /// Historical errors are consumed even if the current sync fails;
    /// the current operation's error takes precedence.
    pub(crate) fn sync_fs(&self) -> Result<()> {
        if self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }

        let fs = self.path().fs();
        let result = fs.sync();
        let history = if let Some(observer) = &self.fs_wb_error_observer {
            // A filesystem's error record remains available for its entire lifetime.
            fs.error_record()
                .unwrap()
                .check_and_update(&mut observer.lock())
        } else {
            Ok(())
        };
        result.and(history)
    }

    pub(crate) fn access_mode(&self) -> AccessMode {
        self.common.access_mode()
    }

    pub(crate) fn status_flags(&self) -> StatusFlags {
        self.common.status_flags()
    }

    pub(crate) fn offset(&self) -> usize {
        let offset = self.offset.lock();
        *offset
    }

    /// Advances the shared position only by the bytes accepted by the pipe.
    /// The callback must not wait for pipe capacity while holding the position.
    pub(crate) fn splice_from_offset(
        &self,
        transfer: impl FnOnce(usize) -> Result<usize>,
    ) -> Result<usize> {
        let mut offset = self.offset.lock();
        let written = transfer(*offset)?;
        *offset += written;
        Ok(written)
    }

    fn file_ops_and_is_offset_aware(&self) -> (&dyn FileOps, bool) {
        if let Some(ref open_file) = self.open_file {
            let is_offset_aware = open_file.is_offset_aware();
            return (open_file.as_ref(), is_offset_aware);
        }

        let inode = self.path().inode();
        let is_offset_aware = inode.type_().is_seekable();
        (inode.as_ref(), is_offset_aware)
    }

    /// Returns the `FileOps` for positional I/O, rejecting files
    /// that do not support `pread`/`pwrite`.
    fn file_ops_for_positional_io(&self) -> Result<&dyn FileOps> {
        if let Some(ref open_file) = self.open_file {
            open_file.check_positional_io()?;
            return Ok(open_file.as_ref());
        }

        let inode = self.path().inode();
        if !inode.type_().is_seekable() {
            return Err(errno!(
                ESPIPE,
                "the inode cannot be read or written at a specific offset"
            ));
        }
        Ok(inode.as_ref())
    }

    pub(crate) fn readdir(&self, visitor: &mut dyn DirentVisitor) -> Result<usize> {
        if self.status_flags().contains(StatusFlags::O_PATH) || !self.access_mode().is_readable() {
            return Err(errno!(EBADF, "the file is not opened readable"));
        }

        let file_ops: &dyn FileOps = if let Some(ref open_file) = self.open_file {
            open_file.as_ref()
        } else {
            self.path().inode().as_ref()
        };
        let mut offset = self.offset.lock();
        let read_cnt = file_ops.readdir_at(*offset, visitor)?;
        *offset += read_cnt;
        Ok(read_cnt)
    }

    pub(crate) fn test_range_lock(&self, mut lock: RangeLockItem) -> Result<RangeLockItem> {
        if self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }

        let Some(range_lock_list) = self
            .path()
            .inode()
            .fs_lock_context()
            .map(|c| c.range_lock_list())
        else {
            // The lock list is not present. So nothing is locked.
            lock.set_type(RangeLockType::Unlock);
            return Ok(lock);
        };

        let req_lock = range_lock_list.test_lock(lock);
        Ok(req_lock)
    }

    pub(crate) fn set_range_lock(&self, lock: &RangeLockItem, is_nonblocking: bool) -> Result<()> {
        match lock.type_() {
            RangeLockType::ReadLock => {
                if self.status_flags().contains(StatusFlags::O_PATH)
                    || !self.access_mode().is_readable()
                {
                    return Err(errno!(EBADF, "the file is not opened readable"));
                }
            }
            RangeLockType::WriteLock => {
                if self.status_flags().contains(StatusFlags::O_PATH)
                    || !self.access_mode().is_writable()
                {
                    return Err(errno!(EBADF, "the file is not opened writable"));
                }
            }
            RangeLockType::Unlock => {
                if self.status_flags().contains(StatusFlags::O_PATH) {
                    return Err(errno!(EBADF, "the file is opened as a path"));
                }
            }
        }

        if RangeLockType::Unlock == lock.type_() {
            self.unlock_range_lock(lock);
            return Ok(());
        }

        let range_lock_list = self
            .path()
            .inode()
            .fs_lock_context_or_init()
            .range_lock_list();
        range_lock_list.set_lock(lock, is_nonblocking)
    }

    pub(crate) fn release_range_locks(&self, owner: RangeLockOwner) {
        if let Some(range_lock_list) = self
            .path()
            .inode()
            .fs_lock_context()
            .map(|context| context.range_lock_list())
        {
            range_lock_list.unlock_all(owner);
        }
    }

    fn unlock_range_lock(&self, lock: &RangeLockItem) {
        if let Some(range_lock_list) = self
            .path()
            .inode()
            .fs_lock_context()
            .map(|c| c.range_lock_list())
        {
            range_lock_list.unlock(lock);
        }
    }

    pub(crate) fn set_flock(&self, lock: FlockItem, is_nonblocking: bool) -> Result<()> {
        if self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }

        let flock_list = self.path().inode().fs_lock_context_or_init().flock_list();
        flock_list.set_lock(lock, is_nonblocking)
    }

    pub(crate) fn unlock_flock(&self) -> Result<()> {
        if self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }

        if let Some(flock_list) = self
            .path()
            .inode()
            .fs_lock_context()
            .map(|c| c.flock_list())
        {
            flock_list.unlock(self);
        }

        Ok(())
    }

    pub(crate) fn downcast_open_file<T: 'static>(&self) -> Result<Option<&T>> {
        if self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }

        let Some(open_file) = self.open_file.as_ref() else {
            return Ok(None);
        };

        Ok((open_file.as_ref() as &dyn Any).downcast_ref::<T>())
    }

    /// Returns the readahead state eligible for this buffered read.
    fn readahead_for_read(
        &self,
        writer: &VmWriter,
        status_flags: StatusFlags,
    ) -> Option<&Readahead> {
        if !writer.has_avail() || status_flags.contains(StatusFlags::O_DIRECT) {
            return None;
        }

        let readahead = self.readahead()?;
        let inode = self.path().inode();
        (inode.type_().is_regular_file() && inode.page_cache().is_some()).then_some(readahead)
    }

    fn read_at_impl(
        &self,
        file_ops: &dyn FileOps,
        offset: usize,
        writer: &mut VmWriter,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        let Some(readahead) = self.readahead_for_read(writer, status_flags) else {
            return file_ops.read_at(offset, writer, status_flags);
        };

        let len = file_ops.read_at_ahead(offset, writer, status_flags, readahead)?;
        readahead.finish_read(offset, len);
        Ok(len)
    }
}

impl Pollable for InodeHandle {
    fn supports_epoll(&self) -> bool {
        let inode = self.path().inode();
        if inode.type_().is_directory() {
            return false;
        }
        match &self.open_file {
            Some(file) => file.supports_epoll(),
            None => inode.supports_poll_events(),
        }
    }

    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        if let Some(ref open_file) = self.open_file {
            return open_file.poll(mask, poller);
        }

        if self.status_flags().contains(StatusFlags::O_PATH) {
            IoEvents::NVAL
        } else {
            let events = IoEvents::IN | IoEvents::OUT;
            events & mask
        }
    }
}

impl InodeHandle {
    /// Restrict user writes to regular files, leaving pipes and device I/O alone.
    fn write_limited(
        &self,
        ops: &dyn FileOps,
        offset: usize,
        reader: &mut VmReader,
        flags: StatusFlags,
    ) -> Result<usize> {
        use crate::process::{
            ResourceType,
            posix_thread::AsPosixThread,
            signal::{constants::SIGXFSZ, signals::kernel::KernelSignal},
        };
        if self.path().type_() != InodeType::File || reader.remain() == 0 {
            return ops.write_at(offset, reader, flags);
        }
        let Some(process) = crate::process::Process::current() else {
            return ops.write_at(offset, reader, flags);
        };
        let max = process
            .resource_limits()
            .get_rlimit(ResourceType::RLIMIT_FSIZE)
            .get_cur() as usize;
        if offset >= max {
            if let Some(thread) = current_thread!().as_posix_thread() {
                thread.enqueue_signal(Box::new(KernelSignal::new(SIGXFSZ)));
            }
            return Err(Error::new(Errno::EFBIG));
        }
        if reader.remain() <= max - offset {
            return ops.write_at(offset, reader, flags);
        }
        let mut limited = reader.clone();
        limited.limit(max - offset);
        let n = ops.write_at(offset, &mut limited, flags)?;
        reader.skip(n);
        Ok(n)
    }

    /// Use the loop device's I/O mode independently of F_SETFL on the caller's fd.
    pub(crate) fn read_backing_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        direct: bool,
    ) -> Result<usize> {
        let ops = self.file_ops_for_positional_io()?;
        if !self.access_mode().is_readable() || self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(Error::new(Errno::EBADF));
        }
        let mut flags = self.status_flags();
        flags.set(StatusFlags::O_DIRECT, direct);
        self.read_at_impl(ops, offset, writer, flags)
    }

    /// Block addresses must not be redirected by a later F_SETFL on the backing fd.
    pub(crate) fn write_backing_at(
        &self,
        offset: usize,
        reader: &mut VmReader,
        direct: bool,
    ) -> Result<usize> {
        self.write_positional(offset, reader, Some(direct))
    }

    fn write_positional(
        &self,
        mut offset: usize,
        reader: &mut VmReader,
        backing_direct: Option<bool>,
    ) -> Result<usize> {
        let file_ops = self.file_ops_for_positional_io()?;
        if self.status_flags().contains(StatusFlags::O_PATH) || !self.access_mode().is_writable() {
            return Err(errno!(EBADF, "the file is not opened writable"));
        }
        if reader.remain() > 0 {
            clear_file_priv(self.path().dentry())?;
        }

        let mut status_flags = self.status_flags();
        if let Some(direct) = backing_direct {
            status_flags.remove(StatusFlags::O_APPEND);
            status_flags.set(StatusFlags::O_DIRECT, direct);
        }

        // FIXME: How can we deal with the `O_APPEND` flag if `open_file` is set?
        if status_flags.contains(StatusFlags::O_APPEND) && self.open_file.is_none() {
            // If the file has the `O_APPEND` flag, the offset is ignored.
            // FIXME: `O_APPEND` should ensure that new content is appended even if another process
            // is writing to the file concurrently.
            offset = self.path().size();
        }

        if backing_direct.is_some() {
            file_ops.write_at(offset, reader, status_flags)
        } else {
            self.write_limited(file_ops, offset, reader, status_flags)
        }
    }
}

impl FileLike for InodeHandle {
    fn read(&self, writer: &mut VmWriter) -> Result<usize> {
        if self.status_flags().contains(StatusFlags::O_PATH) || !self.access_mode().is_readable() {
            return Err(errno!(EBADF, "the file is not opened readable"));
        }

        let (file_ops, is_offset_aware) = self.file_ops_and_is_offset_aware();
        let status_flags = self.status_flags();

        if !is_offset_aware {
            return file_ops.read_at(0, writer, status_flags);
        }

        let mut offset = self.offset.lock();
        let len = self.read_at_impl(file_ops, *offset, writer, status_flags)?;
        *offset += len;
        Ok(len)
    }

    fn write(&self, reader: &mut VmReader) -> Result<usize> {
        if self.status_flags().contains(StatusFlags::O_PATH) || !self.access_mode().is_writable() {
            return Err(errno!(EBADF, "the file is not opened writable"));
        }
        if reader.remain() > 0 {
            clear_file_priv(self.path().dentry())?;
        }

        let (file_ops, is_offset_aware) = self.file_ops_and_is_offset_aware();
        let status_flags = self.status_flags();

        if !is_offset_aware {
            return file_ops.write_at(0, reader, status_flags);
        }

        let mut offset = self.offset.lock();

        if offset
            .checked_add(reader.remain())
            .is_none_or(|end| end > isize::MAX as usize)
        {
            return Err(errno!(
                EINVAL,
                "the write range exceeds the signed file offset limit"
            ));
        }

        let mut write_offset = *offset;
        // FIXME: How can we deal with the `O_APPEND` flag if `open_file` is set?
        if status_flags.contains(StatusFlags::O_APPEND) && self.open_file.is_none() {
            // FIXME: `O_APPEND` should ensure that new content is appended even if another process
            // is writing to the file concurrently.
            write_offset = self.path().size();
        }

        let len = self.write_limited(file_ops, write_offset, reader, status_flags)?;
        if len > 0 {
            *offset = write_offset + len;
        }

        Ok(len)
    }

    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let file_ops = self.file_ops_for_positional_io()?;
        if self.status_flags().contains(StatusFlags::O_PATH) || !self.access_mode().is_readable() {
            return Err(errno!(EBADF, "the file is not opened readable"));
        }

        let status_flags = self.status_flags();

        self.read_at_impl(file_ops, offset, writer, status_flags)
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader) -> Result<usize> {
        self.write_positional(offset, reader, None)
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        if self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }

        if let Some(ref open_file) = self.open_file {
            return open_file.ioctl(self.common.path(), raw_ioctl);
        }

        Err(errno!(ENOTTY, "ioctl is not supported"))
    }

    fn mappable(&self, request: FileMmapRequest) -> Result<MappableObject<'_>> {
        // The `O_PATH` flag and access mode have already been checked in the syscall layer.

        if let Some(ref open_file) = self.open_file {
            // If the file is a special file (e.g., device file), we should
            // return the file-specific mappable object.
            return open_file.mappable(request);
        }

        let inode = self.path().inode();
        if let Some(page_cache) = inode.page_cache() {
            // Otherwise, if the inode has a page cache, it is a file-backed
            // mapping and we return the VMO as the mappable object.
            Ok(MappableObject::Vmo(page_cache))
        } else {
            Err(errno!(ENODEV, "the file is not mappable"))
        }
    }

    fn readahead(&self) -> Option<&Readahead> {
        self.open_file
            .as_ref()
            .is_none_or(|open_file| open_file.supports_readahead())
            .then_some(&self.readahead)
    }

    fn resize(&self, new_size: usize) -> Result<()> {
        if self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }
        if !self.access_mode().is_writable() {
            return Err(errno!(EINVAL, "the file is not opened writable"));
        }

        if self.status_flags().contains(StatusFlags::O_APPEND) {
            // FIXME: It's allowed to `ftruncate` an append-only file on Linux.
            return Err(errno!(EPERM, "can not resize append-only file"));
        }
        // `ftruncate` uses the descriptor's write mode and must not recheck current inode
        // permissions. See <https://man7.org/linux/man-pages/man2/truncate.2.html>.
        self.path().resize_unchecked_access(new_size)
    }

    fn settable_status_flags(&self) -> SettableStatusFlags {
        if let Some(ref open_file) = self.open_file {
            return open_file.settable_status_flags();
        }

        if self.path().inode().type_().is_regular_file() {
            // FIXME: This operation should depend on whether the underlying filesystem supports `O_DIRECT`.
            SettableStatusFlags::minimal().with_o_direct()
        } else {
            SettableStatusFlags::minimal()
        }
    }

    fn seek(&self, pos: SeekFrom) -> Result<usize> {
        if self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }

        if let Some(ref open_file) = self.open_file {
            open_file.check_seekable()?;
            if open_file.is_offset_aware() {
                return do_seek_util(&self.offset, pos, open_file.seek_end()?);
            } else {
                return open_file.seek_without_offset(pos);
            }
        }

        let inode = self.path().inode();
        if !inode.type_().is_seekable() {
            return Err(errno!(ESPIPE, "seek is not supported"));
        }
        if let SeekFrom::Data(position) | SeekFrom::Hole(position) = pos {
            let position =
                usize::try_from(position).map_err(|_| errno!(EINVAL, "negative file offset"))?;
            let mut offset = self.offset.lock();
            let found = inode.seek_sparse(position, matches!(pos, SeekFrom::Data(_)))?;
            *offset = found;
            return Ok(found);
        }
        do_seek_util(&self.offset, pos, inode.seek_end())
    }

    fn fallocate(&self, mode: FallocMode, offset: usize, len: usize) -> Result<()> {
        if self.status_flags().contains(StatusFlags::O_PATH) || !self.access_mode().is_writable() {
            return Err(errno!(EBADF, "the file is not opened writable"));
        }

        let dentry = self.path().dentry();
        let inode = dentry.inode().as_ref();
        let inode_type = inode.type_();

        // TODO: `fallocate` on pipe files also fails with `ESPIPE`.
        if inode_type == InodeType::NamedPipe {
            return Err(errno!(ESPIPE, "the inode is a FIFO file"));
        }
        if !(inode_type == InodeType::File || inode_type == InodeType::Dir) {
            return Err(errno!(
                ENODEV,
                "the inode is not a regular file or a directory"
            ));
        }

        let status_flags = self.status_flags();
        if status_flags.contains(StatusFlags::O_APPEND)
            && (mode == FallocMode::PunchHoleKeepSize
                || mode == FallocMode::CollapseRange
                || mode == FallocMode::InsertRange)
        {
            return Err(errno!(
                EPERM,
                "the flags do not work on the append-only file"
            ));
        }
        clear_file_priv(dentry)?;
        inode.fallocate(mode, offset, len)
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo {
            inner: Arc<InodeHandle>,
            fd_flags: FdFlags,
        }

        impl Display for FdInfo {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                let mut flags = self.inner.status_flags().bits() | self.inner.access_mode() as u32;
                if self.fd_flags.contains(FdFlags::CLOEXEC) {
                    flags |= CreationFlags::O_CLOEXEC.bits();
                }

                writeln!(f, "pos:\t{}", self.inner.offset())?;
                writeln!(f, "flags:\t0{:o}", flags)?;
                writeln!(f, "mnt_id:\t{}", self.inner.path().mount_node().id())?;
                writeln!(f, "ino:\t{}", self.inner.path().inode().ino())
            }
        }

        Box::new(FdInfo {
            inner: self,
            fd_flags,
        })
    }

    fn sync(&self, mode: SyncMode) -> Result<()> {
        if self.status_flags().contains(StatusFlags::O_PATH) {
            return Err(errno!(EBADF, "the file is opened as a path"));
        }

        let result = if let Some(ref open_file) = self.open_file {
            open_file.sync(mode)
        } else {
            self.path().sync(mode)
        };

        // Check even after a direct failure, so the same completed writeback
        // is not reported again by the next fsync on this description.
        let local_error_record = self.path().inode().writeback_error_record();
        let history = if let Some(local_error_record) = local_error_record {
            let mut observer = self.inode_wb_error_observer.lock();
            // Overlayfs may expose its upper record only after copy-up.
            // Start observing it once, preserving the cursor on subsequent syncs.
            // TODO: Preserve error observation for opens that predate copy-up for overlayfs.
            // Currently sampling here can skip an upper writeback error already observed
            // by another open.
            let observer = observer.get_or_insert_with(|| local_error_record.sample());
            local_error_record.check_and_update(observer)
        } else {
            Ok(())
        };

        result.and(history)
    }
}

impl Drop for InodeHandle {
    fn drop(&mut self) {
        let _ = self.unlock_flock();
    }
}

impl Debug for InodeHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.debug_struct("InodeHandle")
            .field("path", &self.path())
            .field("offset", &self.offset())
            .field("status_flags", &self.status_flags())
            .finish_non_exhaustive()
    }
}

/// Describes the position to seek from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeekFrom {
    Start(usize),
    End(isize),
    Current(isize),
    Data(isize),
    Hole(isize),
}

/// File operations for one opened file description.
///
/// A per-open file object can hold file-description-specific state and override
/// operations that are not purely inode-backed, such as state and operations for
/// devices, pipes, namespace files, and procfs files.
pub trait PerOpenFileOps: Pollable + FileOps + Any + Send + Sync + 'static {
    /// Checks permissions when opening a file for reading.
    fn check_read_open(&self) -> Result<()> {
        Ok(())
    }

    /// Offers this open terminal to the calling session leader.
    /// Failure to take control does not fail the open.
    fn try_acquire_terminal(&self) {}

    /// Checks whether the `seek()` operation should fail.
    fn check_seekable(&self) -> Result<()>;

    /// Returns whether the `read()`/`write()` operation should use and advance the offset.
    ///
    /// Seekable files without a byte offset use [`Self::seek_without_offset`].
    fn is_offset_aware(&self) -> bool;

    /// Seeks a device-specific cursor. Byte seeks normally have no effect.
    fn seek_without_offset(&self, pos: SeekFrom) -> Result<usize> {
        match pos {
            SeekFrom::Data(_) | SeekFrom::Hole(_) => Err(errno!(EINVAL)),
            _ => Ok(0),
        }
    }

    /// Checks whether positional I/O (`pread`/`pwrite`) is supported.
    ///
    /// The default delegates to [`check_seekable`], which is correct for
    /// most files. Override this for files that support positional I/O
    /// but not seeking (e.g., nsfs).
    ///
    /// [`check_seekable`]: PerOpenFileOps::check_seekable
    fn check_positional_io(&self) -> Result<()> {
        self.check_seekable()
    }

    /// Returns the end position for [`SeekFrom::End`].
    ///
    /// This is intentionally separate from `Inode::seek_end`. Both `Inode`
    /// and [`PerOpenFileOps`] need `SEEK_END` support, but `Inode::seek_end`
    /// has an inode-specific default implementation, so the two cannot be
    /// cleanly unified under [`FileOps`].
    fn seek_end(&self) -> Result<Option<usize>> {
        Ok(None)
    }

    // See `FileLike::mappable`.
    fn mappable(&self, _request: FileMmapRequest) -> Result<MappableObject<'_>> {
        Err(errno!(EINVAL, "the file is not mappable"))
    }

    fn ioctl(&self, _path: &Path, _raw_ioctl: RawIoctl) -> Result<i32> {
        Err(errno!(ENOTTY, "ioctl is not supported"))
    }

    /// Returns the status flags that can be set for this opened file.
    fn settable_status_flags(&self) -> SettableStatusFlags {
        // `O_ASYNC` and `O_DIRECT` can only be set on file descriptions that explicitly
        // support them.
        SettableStatusFlags::minimal()
    }

    /// Synchronizes the file according to `mode`.
    ///
    /// Per-open file operations do not support synchronization by default.
    /// Implementations that support synchronization must override this method.
    fn sync(&self, _mode: SyncMode) -> Result<()> {
        Err(errno!(EINVAL, "the file does not support synchronization"))
    }

    /// Returns whether this opened file supports generic page-cache readahead.
    fn supports_readahead(&self) -> bool {
        false
    }
}

fn do_seek_util(offset: &Mutex<usize>, pos: SeekFrom, end: Option<usize>) -> Result<usize> {
    let mut offset = offset.lock();

    let new_offset = match pos {
        SeekFrom::Data(_) | SeekFrom::Hole(_) => {
            return Err(errno!(EINVAL, "extent seeks are not supported"));
        }
        SeekFrom::Start(off) => off,
        SeekFrom::End(diff) => {
            if let Some(end) = end {
                end.wrapping_add_signed(diff)
            } else {
                return Err(errno!(
                    EINVAL,
                    "seeking the file from the end is not supported"
                ));
            }
        }
        SeekFrom::Current(diff) => offset.wrapping_add_signed(diff),
    };

    // Invariant: `*offset <= isize::MAX as usize`.
    // TODO: Investigate whether `read`/`write` can break this invariant.
    if new_offset.cast_signed() < 0 {
        return Err(errno!(EINVAL, "the file offset cannot be negative"));
    }

    *offset = new_offset;
    Ok(new_offset)
}

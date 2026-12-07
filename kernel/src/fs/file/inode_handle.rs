// SPDX-License-Identifier: MPL-2.0

//! Opened Inode-backed File Handle

use core::{
    fmt::Display,
    ops::Range,
    sync::atomic::{AtomicU8, AtomicU64, Ordering},
};

use aster_rights::Rights;

use super::{
    AccessMode, CreationFlags, FileCommon, FileLike, InodeType, Mappable, SettableStatusFlags,
    StatusFlags, file_table::FdFlags, flock::FlockItem,
};
use crate::{
    events::IoEvents,
    fs::{
        utils::DirentVisitor,
        vfs::{
            inode::{FallocMode, FileOps},
            inode_ext::InodeExt,
            path::Path,
            range_lock::{RangeLockItem, RangeLockOwner, RangeLockType},
        },
    },
    prelude::*,
    process::{
        posix_thread::FileTableRefMut,
        signal::{PollHandle, Pollable},
    },
    util::ioctl::RawIoctl,
};

pub struct InodeHandle {
    common: FileCommon,
    /// `open_file` is similar to the `file_private` field in Linux's `file` structure. If
    /// `open_file` is `Some(_)`, typical file operations including `read`, `write`, `poll`,
    /// and `ioctl` will be provided by the per-open file object instead of `path`.
    open_file: Option<Box<dyn PerOpenFileOps>>,
    offset: Mutex<usize>,
    rights: Rights,
    write_access_tracked: bool,
    readahead: ReadaheadTracker,
}

impl InodeHandle {
    pub fn new(path: Path, access_mode: AccessMode, status_flags: StatusFlags) -> Result<Self> {
        let inode = path.inode();
        if !status_flags.contains(StatusFlags::O_PATH) {
            // "Opening a file or directory with the O_PATH flag requires no permissions on the
            // object itself".
            // Reference: <https://man7.org/linux/man-pages/man2/openat.2.html>
            inode.check_permission(access_mode.into())?;
            if status_flags.contains(StatusFlags::O_NOATIME) {
                inode.check_noatime_permission()?;
            }
        }

        Self::new_unchecked_access(path, access_mode, status_flags)
    }

    pub fn new_unchecked_access(
        path: Path,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Result<Self> {
        Self::new_unchecked_access_impl(path, access_mode, status_flags, true)
    }

    /// Creates a handle without registering its writable access in the inode's
    /// exec/write exclusion counter.
    ///
    /// Linux uses this behavior for the original anonymous file returned by
    /// `memfd_create`. Normal VFS opens, including later opens of the same
    /// inode, must continue to use [`Self::new_unchecked_access`].
    pub(in crate::fs) fn new_unchecked_access_without_write_tracking(
        path: Path,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Result<Self> {
        Self::new_unchecked_access_impl(path, access_mode, status_flags, false)
    }

    fn new_unchecked_access_impl(
        path: Path,
        access_mode: AccessMode,
        status_flags: StatusFlags,
        track_write_access: bool,
    ) -> Result<Self> {
        let inode = path.inode();
        let (open_file, rights, write_access_tracked) = if status_flags
            .contains(StatusFlags::O_PATH)
        {
            (None, Rights::empty(), false)
        } else if inode.type_() == InodeType::Dir && access_mode.is_writable() {
            return_errno_with_message!(Errno::EISDIR, "a directory cannot be opened writable");
        } else {
            // Track opens for writing so that `execve` can deny executing a
            // file that is being written to (ETXTBSY), mirroring Linux's
            // `i_writecount`. The count is released when the handle is dropped.
            let write_tracked =
                track_write_access && access_mode.is_writable() && inode.type_().is_regular_file();
            if write_tracked {
                inode.write_access_tracker_or_init().acquire_write()?;
            }
            let open_file =
                match inode
                    .open(access_mode, status_flags)
                    .transpose()
                    .and_then(|open_file| {
                        if let Some(file) = &open_file {
                            file.check_open_access(access_mode)?;
                        }
                        Ok(open_file)
                    }) {
                    Ok(open_file) => open_file,
                    Err(err) => {
                        if write_tracked {
                            inode.write_access_tracker_or_init().release_write();
                        }
                        return Err(err);
                    }
                };
            let rights = Rights::from(access_mode);
            (open_file, rights, write_tracked)
        };

        Ok(Self {
            common: FileCommon::new(path, status_flags),
            open_file,
            offset: Mutex::new(0),
            rights,
            write_access_tracked,
            readahead: ReadaheadTracker::new(),
        })
    }

    pub fn path(&self) -> &Path {
        self.common.path()
    }

    pub fn status_flags(&self) -> StatusFlags {
        self.common.status_flags()
    }

    pub fn offset(&self) -> usize {
        let offset = self.offset.lock();
        *offset
    }

    pub(in crate::fs) fn rights(&self) -> Rights {
        self.rights
    }

    /// Returns whether this handle is an audited SCM_RIGHTS ownership leaf.
    ///
    /// Regular files and pipe/FIFO handles cannot retain arbitrary file descriptions. Device
    /// handles are conservative by default because a per-open device object may retain another
    /// [`FileLike`] (for example, a loop device retains its backing file). A concrete per-open
    /// implementation must opt in explicitly after its ownership has been audited.
    pub(crate) fn is_scm_rights_proven_leaf(&self) -> bool {
        matches!(
            self.path().inode().type_(),
            InodeType::File | InodeType::NamedPipe
        ) || self
            .open_file
            .as_ref()
            .is_some_and(|open_file| open_file.is_scm_rights_proven_leaf())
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
            return_errno_with_message!(
                Errno::ESPIPE,
                "the inode cannot be read or written at a specific offset"
            );
        }
        Ok(inode.as_ref())
    }

    pub fn readdir(&self, visitor: &mut dyn DirentVisitor) -> Result<usize> {
        if !self.rights.contains(Rights::READ) {
            return_errno_with_message!(Errno::EBADF, "the file is not opened readable");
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

    pub fn test_range_lock(&self, mut lock: RangeLockItem) -> Result<RangeLockItem> {
        if self.rights.is_empty() {
            return_errno_with_message!(Errno::EBADF, "the file is opened as a path");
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

    pub fn set_range_lock(&self, lock: &RangeLockItem, is_nonblocking: bool) -> Result<()> {
        match lock.type_() {
            RangeLockType::ReadLock => {
                if !self.rights.contains(Rights::READ) {
                    return_errno_with_message!(Errno::EBADF, "the file is not opened readable");
                }
            }
            RangeLockType::WriteLock => {
                if !self.rights.contains(Rights::WRITE) {
                    return_errno_with_message!(Errno::EBADF, "the file is not opened writable");
                }
            }
            RangeLockType::Unlock => {
                if self.rights.is_empty() {
                    return_errno_with_message!(Errno::EBADF, "the file is opened as a path");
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

    pub fn release_range_locks(&self, owner: RangeLockOwner) {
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

    pub fn set_flock(&self, lock: FlockItem, is_nonblocking: bool) -> Result<()> {
        if self.rights.is_empty() {
            return_errno_with_message!(Errno::EBADF, "the file is opened as a path");
        }

        let flock_list = self.path().inode().fs_lock_context_or_init().flock_list();
        flock_list.set_lock(lock, is_nonblocking)
    }

    pub fn unlock_flock(&self) -> Result<()> {
        if self.rights.is_empty() {
            return_errno_with_message!(Errno::EBADF, "the file is opened as a path");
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

    pub fn downcast_open_file<T: 'static>(&self) -> Result<Option<&T>> {
        if self.rights.is_empty() {
            return_errno_with_message!(Errno::EBADF, "the file is opened as a path");
        }

        let Some(open_file) = self.open_file.as_ref() else {
            return Ok(None);
        };

        Ok((open_file.as_ref() as &dyn Any).downcast_ref::<T>())
    }

    /// Sets the `posix_fadvise` sequential/random hint on this file description.
    pub(crate) fn set_fadvise_mode(&self, mode: FadviseReadaheadMode) {
        self.readahead.set_mode(mode);
    }

    /// Prefetches up to a bounded advisory window (`readahead(2)` / `POSIX_FADV_WILLNEED`).
    pub(crate) fn advise_willneed(&self, offset: usize, count: usize) -> Result<()> {
        /// Cap a single advisory prefetch call at 2 MiB (matching Linux's
        /// `max_sane_readahead` scale) so huge advisory lengths stay bounded.
        const MAX_ADVISORY_PREFETCH_BYTES: usize = 2 * 1024 * 1024;

        if count == 0 || self.open_file.is_some() {
            return Ok(());
        }
        let inode = self.path().inode();
        let Some(page_cache) = inode.page_cache() else {
            return Ok(());
        };
        let file_size = inode.size();
        if offset >= file_size {
            return Ok(());
        }
        let len = count
            .min(MAX_ADVISORY_PREFETCH_BYTES)
            .min(file_size - offset);
        if len == 0 {
            return Ok(());
        }
        page_cache.prefetch_range(offset..offset + len)
    }

    fn maybe_prefetch_sequential(&self, offset: usize, req_len: usize) {
        if req_len == 0
            || self.open_file.is_some()
            || self.status_flags().contains(StatusFlags::O_DIRECT)
        {
            return;
        }
        let inode = self.path().inode();
        let Some(page_cache) = inode.page_cache() else {
            return;
        };
        let file_size = inode.size();
        if offset >= file_size {
            return;
        }
        let effective_len = req_len.min(file_size - offset);
        if let Some(byte_range) = self.readahead.on_read(offset, effective_len, file_size) {
            let _ = page_cache.prefetch_range(byte_range);
        }
    }
}

impl Pollable for InodeHandle {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        if let Some(ref open_file) = self.open_file {
            return open_file.poll(mask, poller);
        }

        if self.rights.is_empty() {
            IoEvents::NVAL
        } else {
            let events = IoEvents::IN | IoEvents::OUT;
            events & mask
        }
    }
}

impl FileLike for InodeHandle {
    fn read(&self, writer: &mut VmWriter) -> Result<usize> {
        if !self.rights.contains(Rights::READ) {
            return_errno_with_message!(Errno::EBADF, "the file is not opened readable");
        }

        let (file_ops, is_offset_aware) = self.file_ops_and_is_offset_aware();
        let status_flags = self.status_flags();

        if !is_offset_aware {
            return file_ops.read_at(0, writer, status_flags);
        }

        let mut offset = self.offset.lock();
        self.maybe_prefetch_sequential(*offset, writer.avail());

        let len = file_ops.read_at(*offset, writer, status_flags)?;
        *offset += len;

        Ok(len)
    }

    fn write(&self, reader: &mut VmReader) -> Result<usize> {
        if !self.rights.contains(Rights::WRITE) {
            return_errno_with_message!(Errno::EBADF, "the file is not opened writable");
        }
        if self.path().inode().type_().is_regular_file() {
            self.path().check_mount_writable()?;
        }

        let (file_ops, is_offset_aware) = self.file_ops_and_is_offset_aware();
        let status_flags = self.status_flags();

        if !is_offset_aware {
            return file_ops.write_at(0, reader, status_flags);
        }

        let mut offset = self.offset.lock();

        // FIXME: How can we deal with the `O_APPEND` flag if `open_file` is set?
        if status_flags.contains(StatusFlags::O_APPEND) && self.open_file.is_none() {
            // FIXME: `O_APPEND` should ensure that new content is appended even if another process
            // is writing to the file concurrently.
            *offset = self.path().size();
        }

        let len = file_ops.write_at(*offset, reader, status_flags)?;
        *offset += len;

        Ok(len)
    }

    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let file_ops = self.file_ops_for_positional_io()?;
        if !self.rights.contains(Rights::READ) {
            return_errno_with_message!(Errno::EBADF, "the file is not opened readable");
        }

        let status_flags = self.status_flags();
        self.maybe_prefetch_sequential(offset, writer.avail());

        file_ops.read_at(offset, writer, status_flags)
    }

    fn write_at(&self, mut offset: usize, reader: &mut VmReader) -> Result<usize> {
        let file_ops = self.file_ops_for_positional_io()?;
        if !self.rights.contains(Rights::WRITE) {
            return_errno_with_message!(Errno::EBADF, "the file is not opened writable");
        }
        if self.path().inode().type_().is_regular_file() {
            self.path().check_mount_writable()?;
        }

        let status_flags = self.status_flags();

        // FIXME: How can we deal with the `O_APPEND` flag if `open_file` is set?
        if status_flags.contains(StatusFlags::O_APPEND) && self.open_file.is_none() {
            // If the file has the `O_APPEND` flag, the offset is ignored.
            // FIXME: `O_APPEND` should ensure that new content is appended even if another process
            // is writing to the file concurrently.
            offset = self.path().size();
        }

        file_ops.write_at(offset, reader, status_flags)
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        if self.rights.is_empty() {
            return_errno_with_message!(Errno::EBADF, "the file is opened as a path");
        }

        if let Some(ref open_file) = self.open_file {
            return open_file.ioctl(self.common.path(), raw_ioctl);
        }

        return_errno_with_message!(Errno::ENOTTY, "ioctl is not supported");
    }

    fn ioctl_with_table(
        &self,
        raw_ioctl: RawIoctl,
        file_table: &mut FileTableRefMut,
    ) -> Option<Result<i32>> {
        if self.rights.is_empty() {
            return Some(Err(Error::with_message(
                Errno::EBADF,
                "the file is opened as a path",
            )));
        }
        if let Some(ref open_file) = self.open_file {
            return open_file.ioctl_with_table(self.common.path(), raw_ioctl, file_table);
        }
        None
    }

    fn mappable(&self) -> Result<Mappable> {
        if self.rights.is_empty() {
            return_errno_with_message!(Errno::EBADF, "the file is opened as a path");
        }

        let inode = self.path().inode();
        if let Some(ref page_cache) = inode.page_cache() {
            // If the inode has a page cache, it is a file-backed mapping and
            // we return the VMO as the mappable object.
            Ok(Mappable::Vmo(page_cache.as_vmo().clone()))
        } else if let Some(ref open_file) = self.open_file {
            // Otherwise, it is a special file (e.g. device file) and we should
            // return the file-specific mappable object.
            open_file.mappable()
        } else {
            return_errno_with_message!(Errno::ENODEV, "the file is not mappable");
        }
    }

    fn resize(&self, new_size: usize) -> Result<()> {
        if self.rights.is_empty() {
            return_errno_with_message!(Errno::EBADF, "the file is opened as a path");
        }
        if !self.rights.contains(Rights::WRITE) {
            return_errno_with_message!(Errno::EINVAL, "the file is not opened writable");
        }
        self.path().check_mount_writable()?;

        if self.status_flags().contains(StatusFlags::O_APPEND) {
            // FIXME: It's allowed to `ftruncate` an append-only file on Linux.
            return_errno_with_message!(Errno::EPERM, "can not resize append-only file");
        }
        self.path().inode().resize(new_size)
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

    fn access_mode(&self) -> AccessMode {
        self.rights.into()
    }

    fn seek(&self, pos: SeekFrom) -> Result<usize> {
        if self.rights.is_empty() {
            return_errno_with_message!(Errno::EBADF, "the file is opened as a path");
        }

        if let Some(ref open_file) = self.open_file {
            if let Some(result) = open_file.seek(pos) {
                return result;
            }
            open_file.check_seekable()?;
            if matches!(pos, SeekFrom::Data(_) | SeekFrom::Hole(_)) {
                return_errno_with_message!(Errno::EINVAL, "seeking data is not supported");
            }
            if open_file.is_offset_aware() {
                return do_seek_util(&self.offset, pos, open_file.seek_end()?);
            } else {
                return Ok(0);
            }
        }

        let inode = self.path().inode();
        if !inode.type_().is_seekable() {
            return_errno_with_message!(Errno::ESPIPE, "seek is not supported");
        }
        if let SeekFrom::Data(position) | SeekFrom::Hole(position) = pos {
            let position = usize::try_from(position).map_err(|_| {
                Error::with_message(Errno::EINVAL, "the file offset cannot be negative")
            })?;
            let mut offset = self.offset.lock();
            let found = inode.seek_sparse(position, matches!(pos, SeekFrom::Data(_)))?;
            *offset = found;
            return Ok(found);
        }
        do_seek_util(&self.offset, pos, inode.seek_end())
    }

    fn fallocate(&self, mode: FallocMode, offset: usize, len: usize) -> Result<()> {
        if !self.rights.contains(Rights::WRITE) {
            return_errno_with_message!(Errno::EBADF, "the file is not opened writable");
        }
        self.path().check_mount_writable()?;

        let inode = self.path().inode().as_ref();
        let inode_type = inode.type_();

        // TODO: `fallocate` on pipe files also fails with `ESPIPE`.
        if inode_type == InodeType::NamedPipe {
            return_errno_with_message!(Errno::ESPIPE, "the inode is a FIFO file");
        }
        if !(inode_type == InodeType::File || inode_type == InodeType::Dir) {
            return_errno_with_message!(
                Errno::ENODEV,
                "the inode is not a regular file or a directory"
            );
        }

        let status_flags = self.status_flags();
        if status_flags.contains(StatusFlags::O_APPEND)
            && (mode == FallocMode::PunchHoleKeepSize
                || mode == FallocMode::CollapseRange
                || mode == FallocMode::InsertRange)
        {
            return_errno_with_message!(
                Errno::EPERM,
                "the flags do not work on the append-only file"
            );
        }
        if status_flags.contains(StatusFlags::O_DIRECT)
            || status_flags.contains(StatusFlags::O_PATH)
        {
            return_errno_with_message!(
                Errno::EBADF,
                "currently fallocate file with O_DIRECT or O_PATH is not supported"
            );
        }

        inode.fallocate(mode, offset, len)
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    /// The inode handle's answer is its per-open operations', so that the
    /// classification stays one decision in one place. Written with the type
    /// qualification because the inherent method of the same name would
    /// otherwise be shadowed by this one.
    fn is_scm_rights_proven_leaf(&self) -> bool {
        InodeHandle::is_scm_rights_proven_leaf(self)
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
}

impl Drop for InodeHandle {
    fn drop(&mut self) {
        let _ = self.unlock_flock();

        // Release exactly the write-access reference acquired at open time.
        if self.write_access_tracked {
            self.path()
                .inode()
                .write_access_tracker_or_init()
                .release_write();
        }
    }
}

impl Debug for InodeHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.debug_struct("InodeHandle")
            .field("path", &self.path())
            .field("offset", &self.offset())
            .field("status_flags", &self.status_flags())
            .field("rights", &self.rights)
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
    /// Checks additional access restrictions for the opened file description.
    fn check_open_access(&self, _access_mode: AccessMode) -> Result<()> {
        Ok(())
    }

    /// Handles seeking when the file uses positions other than byte offsets.
    ///
    /// `None` delegates to the ordinary inode-handle seek implementation.
    fn seek(&self, _pos: SeekFrom) -> Option<Result<usize>> {
        None
    }

    /// Returns whether this per-open object is an audited SCM_RIGHTS ownership leaf.
    ///
    /// The default must remain conservative: an implementation may strongly retain arbitrary
    /// [`FileLike`] objects even when its inode type looks harmless. Override this only after
    /// proving that neither the object nor anything it owns can retain a file description.
    fn is_scm_rights_proven_leaf(&self) -> bool {
        false
    }

    /// Checks whether the `seek()` operation should fail.
    fn check_seekable(&self) -> Result<()>;

    /// Returns whether the `read()`/`write()` operation should use and advance the offset.
    ///
    /// When [`PerOpenFileOps::seek`] returns `None`, the default seek path
    /// ignores the offset for supported seek origins and succeeds if
    /// [`PerOpenFileOps::check_seekable`] succeeds but this method returns `false`.
    /// A result returned by the per-open `seek` override takes precedence.
    fn is_offset_aware(&self) -> bool;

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
    fn mappable(&self) -> Result<Mappable> {
        return_errno_with_message!(Errno::EINVAL, "the file is not mappable");
    }

    fn ioctl(&self, _path: &Path, _raw_ioctl: RawIoctl) -> Result<i32> {
        return_errno_with_message!(Errno::ENOTTY, "ioctl is not supported");
    }

    /// Handles an ioctl command that needs access to the file table.
    ///
    /// This is an extension point for devices (like loop devices) whose ioctl
    /// commands need to look up other file descriptors. The default implementation
    /// returns `None`, which means the caller should fall back to `ioctl`.
    fn ioctl_with_table(
        &self,
        _path: &Path,
        _raw_ioctl: RawIoctl,
        _file_table: &mut FileTableRefMut,
    ) -> Option<Result<i32>> {
        None
    }

    /// Returns the status flags that can be set for this opened file.
    fn settable_status_flags(&self) -> SettableStatusFlags {
        // `O_ASYNC` and `O_DIRECT` can only be set on file descriptions that explicitly
        // support them.
        SettableStatusFlags::minimal()
    }
}

fn do_seek_util(offset: &Mutex<usize>, pos: SeekFrom, end: Option<usize>) -> Result<usize> {
    let mut offset = offset.lock();

    let new_offset = match pos {
        SeekFrom::Start(off) => off,
        SeekFrom::End(diff) => {
            if let Some(end) = end {
                end.wrapping_add_signed(diff)
            } else {
                return_errno_with_message!(
                    Errno::EINVAL,
                    "seeking the file from the end is not supported"
                );
            }
        }
        SeekFrom::Current(diff) => offset.wrapping_add_signed(diff),
        SeekFrom::Data(_) | SeekFrom::Hole(_) => {
            return_errno_with_message!(Errno::EINVAL, "seeking data is not supported");
        }
    };

    // Invariant: `*offset <= isize::MAX as usize`.
    // TODO: Investigate whether `read`/`write` can break this invariant.
    if new_offset.cast_signed() < 0 {
        return_errno_with_message!(Errno::EINVAL, "the file offset cannot be negative");
    }

    *offset = new_offset;
    Ok(new_offset)
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FadviseReadaheadMode {
    Normal = 0,
    Random = 1,
    Sequential = 2,
}

/// Lock-free per-open-file sequential read-ahead tracker.
///
/// Packs `(last_end_page: u32, prefetched_ahead: u16, window_pages: u16)` into
/// a single `AtomicU64` so sequential `read(4K)` calls avoid taking an extra
/// lock and only issue coalesced page-cache prefetches at watermark crossings.
struct ReadaheadTracker {
    state: AtomicU64,
    mode: AtomicU8,
}

impl ReadaheadTracker {
    const INITIAL_WINDOW_PAGES: usize = 8;
    const DEFAULT_MAX_WINDOW_PAGES: usize = 32;
    const SEQUENTIAL_MAX_WINDOW_PAGES: usize = 64;

    const fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
            mode: AtomicU8::new(FadviseReadaheadMode::Normal as u8),
        }
    }

    fn set_mode(&self, mode: FadviseReadaheadMode) {
        self.mode.store(mode as u8, Ordering::Relaxed);
        if mode == FadviseReadaheadMode::Random {
            self.state.store(0, Ordering::Relaxed);
        }
    }

    fn max_window_pages(&self) -> Option<usize> {
        match self.mode.load(Ordering::Relaxed) {
            x if x == FadviseReadaheadMode::Random as u8 => None,
            x if x == FadviseReadaheadMode::Sequential as u8 => {
                Some(Self::SEQUENTIAL_MAX_WINDOW_PAGES)
            }
            _ => Some(Self::DEFAULT_MAX_WINDOW_PAGES),
        }
    }

    const fn pack(last_end_page: u32, ahead_pages: u16, window_pages: u16) -> u64 {
        ((last_end_page as u64) << 32) | ((ahead_pages as u64) << 16) | (window_pages as u64)
    }

    const fn unpack(raw: u64) -> (usize, usize, usize) {
        let last_end_page = (raw >> 32) as usize;
        let ahead_pages = ((raw >> 16) & 0xffff) as usize;
        let window_pages = (raw & 0xffff) as usize;
        (last_end_page, ahead_pages, window_pages)
    }

    /// Updates sequential state for a read of `[offset, offset + len)` within a
    /// file of `file_size` bytes and returns an optional byte range to prefetch.
    fn on_read(&self, offset: usize, len: usize, file_size: usize) -> Option<Range<usize>> {
        let max_window = self.max_window_pages()?;
        if len == 0 || offset >= file_size {
            return None;
        }
        let req_start_page = offset / PAGE_SIZE;
        let req_end_page = offset
            .saturating_add(len)
            .min(file_size)
            .div_ceil(PAGE_SIZE);
        let file_end_page = file_size.div_ceil(PAGE_SIZE);
        if req_start_page >= req_end_page || req_end_page > u32::MAX as usize {
            return None;
        }

        let (prev_end, prev_ahead, prev_window) = Self::unpack(self.state.load(Ordering::Relaxed));
        let prefetched_until = prev_end + prev_ahead;

        let is_bof_seed = req_start_page == 0 && prev_window == 0;
        let is_sequential = prev_window > 0
            && req_start_page >= prev_end.saturating_sub(1)
            && req_start_page <= prefetched_until;

        if !is_bof_seed && !is_sequential {
            // Unconfirmed jump: record position with minimal seed window, but
            // do not prefetch unless the next read continues sequentially.
            self.state.store(
                Self::pack(
                    req_end_page as u32,
                    0,
                    (Self::INITIAL_WINDOW_PAGES / 2) as u16,
                ),
                Ordering::Relaxed,
            );
            return None;
        }

        // Large caller buffers (>= max_window pages) are already batched by
        // `Vmo::read`; track sequential progress without an extra pre-read batch.
        if req_end_page - req_start_page >= max_window {
            let remaining = prefetched_until.saturating_sub(req_end_page);
            self.state.store(
                Self::pack(
                    req_end_page as u32,
                    remaining.min(u16::MAX as usize) as u16,
                    max_window as u16,
                ),
                Ordering::Relaxed,
            );
            return None;
        }

        // Still well ahead of the watermark: consume from cached pages.
        if !is_bof_seed && req_end_page < prefetched_until {
            let remaining = prefetched_until - req_end_page;
            if remaining > prev_window / 2 {
                self.state.store(
                    Self::pack(
                        req_end_page as u32,
                        remaining.min(u16::MAX as usize) as u16,
                        prev_window as u16,
                    ),
                    Ordering::Relaxed,
                );
                return None;
            }
        }

        let next_window = if is_bof_seed {
            Self::INITIAL_WINDOW_PAGES.min(max_window)
        } else {
            prev_window
                .saturating_mul(2)
                .clamp(Self::INITIAL_WINDOW_PAGES, max_window)
        };

        let fetch_start_page = if is_bof_seed {
            0
        } else {
            prefetched_until.max(req_start_page)
        };
        let fetch_end_page = (fetch_start_page + next_window).min(file_end_page);
        let new_ahead = fetch_end_page.saturating_sub(req_end_page);

        self.state.store(
            Self::pack(
                req_end_page as u32,
                new_ahead.min(u16::MAX as usize) as u16,
                next_window as u16,
            ),
            Ordering::Relaxed,
        );

        (fetch_start_page < fetch_end_page).then(|| {
            let start_byte = fetch_start_page * PAGE_SIZE;
            let end_byte = (fetch_end_page * PAGE_SIZE).min(file_size);
            start_byte..end_byte
        })
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::{FadviseReadaheadMode, PAGE_SIZE, ReadaheadTracker};

    #[ktest]
    fn sequential_4k_reads_ramp_window_and_prefetch_only_at_watermarks() {
        let tracker = ReadaheadTracker::new();
        let file_size = 128 * PAGE_SIZE;

        // First 4K read at BOF prefetches pages 0..8 (32 KiB).
        assert_eq!(
            tracker.on_read(0, PAGE_SIZE, file_size),
            Some(0..8 * PAGE_SIZE)
        );
        // Pages 1..3 hit cached window without triggering a prefetch.
        for page in 1..3 {
            assert_eq!(
                tracker.on_read(page * PAGE_SIZE, PAGE_SIZE, file_size),
                None
            );
        }
        // Crossing watermark at page 3 ramps to 16 pages: prefetches 8..24.
        assert_eq!(
            tracker.on_read(3 * PAGE_SIZE, PAGE_SIZE, file_size),
            Some(8 * PAGE_SIZE..24 * PAGE_SIZE)
        );
        // Pages 4..15 hit cached window without prefetching.
        for page in 4..15 {
            assert_eq!(
                tracker.on_read(page * PAGE_SIZE, PAGE_SIZE, file_size),
                None
            );
        }
        // Crossing watermark at page 15 ramps to 32 pages (128 KiB): prefetches 24..56.
        assert_eq!(
            tracker.on_read(15 * PAGE_SIZE, PAGE_SIZE, file_size),
            Some(24 * PAGE_SIZE..56 * PAGE_SIZE)
        );
    }

    #[ktest]
    fn random_seeks_and_fadv_random_do_not_prefetch_unnecessarily() {
        let tracker = ReadaheadTracker::new();
        let file_size = 128 * PAGE_SIZE;

        // Single jump to middle of file does not prefetch.
        assert_eq!(tracker.on_read(40 * PAGE_SIZE, PAGE_SIZE, file_size), None);
        // Another jump elsewhere still does not prefetch.
        assert_eq!(tracker.on_read(90 * PAGE_SIZE, PAGE_SIZE, file_size), None);
        // Sequential continuation after 90 -> 91 confirms sequentiality and prefetches.
        assert_eq!(
            tracker.on_read(91 * PAGE_SIZE, PAGE_SIZE, file_size),
            Some(91 * PAGE_SIZE..99 * PAGE_SIZE)
        );

        // FADV_RANDOM suppresses even BOF sequential read-ahead.
        tracker.set_mode(FadviseReadaheadMode::Random);
        assert_eq!(tracker.on_read(0, PAGE_SIZE, file_size), None);
        assert_eq!(tracker.on_read(PAGE_SIZE, PAGE_SIZE, file_size), None);
    }
}

// SPDX-License-Identifier: MPL-2.0

//! `/dev/fuse` character device (`10:229`) and file operations.

use device_id::{DeviceId, MajorId, MinorId};
use ostd::mm::VmIo;

use super::conn::{FUSE_MIN_READ_BUFFER, FuseConn};
use crate::{
    context::current_userspace,
    device::{Device, DeviceType, DevtmpfsInodeMeta},
    events::IoEvents,
    fs::{
        file::{
            InodeHandle, PerOpenFileOps, StatusFlags,
            file_table::{FileDesc, WithFileTable},
            mkmod,
        },
        vfs::{inode::FileOps, path::Path},
    },
    prelude::*,
    process::{
        posix_thread::FileTableRefMut,
        signal::{PollHandle, Pollable},
    },
    util::{VmReaderArray, VmWriterArray, ioctl::RawIoctl},
};

const FUSE_MAJOR: u16 = 10;
const FUSE_MINOR: u32 = 229;

/// `_IOR(229, 0, uint32_t)` — clones an existing `/dev/fuse` connection onto a
/// freshly opened `/dev/fuse` file descriptor for multi-threaded `libfuse`.
const FUSE_DEV_IOC_CLONE: u32 = 0x8004_e500;

/// Maximum single `/dev/fuse` write buffered in kernel memory.
const MAX_FUSE_WRITE_LEN: usize = 1024 * 1024 + 4096;

#[derive(Debug)]
struct FuseDevice {
    id: DeviceId,
}

impl FuseDevice {
    fn new() -> Arc<Self> {
        let id = DeviceId::new(MajorId::new(FUSE_MAJOR), MinorId::new(FUSE_MINOR));
        Arc::new(Self { id })
    }
}

impl Device for FuseDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsInodeMeta<'_>> {
        Some(DevtmpfsInodeMeta::with_mode("fuse", mkmod!(a+rw)))
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(FuseDevFile::new()))
    }
}

/// Constructs the `/dev/fuse` (`10:229`) character device.
pub(crate) fn new_fuse_device() -> Arc<dyn Device> {
    FuseDevice::new()
}

/// Per-open file handle for `/dev/fuse`.
pub(crate) struct FuseDevFile {
    conn: Mutex<Arc<FuseConn>>,
}

impl FuseDevFile {
    fn new() -> Self {
        Self {
            conn: Mutex::new(FuseConn::new()),
        }
    }

    pub(super) fn conn(&self) -> Arc<FuseConn> {
        self.conn.lock().clone()
    }

    /// Reads one complete FUSE request frame into a vectored user-space `readv` buffer.
    pub(crate) fn read_vectored(
        &self,
        writer_array: &mut VmWriterArray<'_>,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        let total_avail: usize = writer_array.writers_mut().iter().map(|w| w.avail()).sum();
        if total_avail < FUSE_MIN_READ_BUFFER {
            return_errno_with_message!(
                Errno::EINVAL,
                "FUSE readv buffer smaller than FUSE_MIN_READ_BUFFER"
            );
        }
        let nonblocking = status_flags.contains(StatusFlags::O_NONBLOCK);
        let bytes = self.conn().dequeue_for_daemon(total_avail, nonblocking)?;
        let mut slice = bytes.as_slice();
        for writer in writer_array.writers_mut() {
            if slice.is_empty() {
                break;
            }
            let chunk = slice.len().min(writer.avail());
            let mut reader = VmReader::from(&slice[..chunk]);
            writer.write_fallible(&mut reader)?;
            slice = &slice[chunk..];
        }
        Ok(bytes.len())
    }

    /// Consumes one complete FUSE reply frame from a vectored user-space `writev` buffer.
    pub(crate) fn write_vectored(&self, reader_array: &mut VmReaderArray<'_>) -> Result<usize> {
        let total_len: usize = reader_array.readers_mut().iter().map(|r| r.remain()).sum();
        if total_len > MAX_FUSE_WRITE_LEN {
            return_errno_with_message!(Errno::EINVAL, "FUSE writev frame exceeds maximum size");
        }
        let mut buf = vec![0u8; total_len];
        let mut cursor = 0usize;
        for reader in reader_array.readers_mut() {
            let chunk = reader.remain();
            let mut writer = VmWriter::from(&mut buf[cursor..cursor + chunk]);
            reader.read_fallible(&mut writer)?;
            cursor += chunk;
        }
        self.conn().deliver_daemon_reply(&buf)
    }
}

impl Drop for FuseDevFile {
    fn drop(&mut self) {
        self.conn.lock().dec_open_devs();
    }
}

impl Pollable for FuseDevFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.conn().poll_daemon(mask, poller)
    }
}

impl FileOps for FuseDevFile {
    fn read_at(
        &self,
        _offset: usize,
        writer: &mut VmWriter,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        let nonblocking = status_flags.contains(StatusFlags::O_NONBLOCK);
        let bytes = self.conn().dequeue_for_daemon(writer.avail(), nonblocking)?;
        let mut reader = VmReader::from(bytes.as_slice());
        writer.write_fallible(&mut reader)?;
        Ok(bytes.len())
    }

    fn write_at(
        &self,
        _offset: usize,
        reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let len = reader.remain();
        if len > MAX_FUSE_WRITE_LEN {
            return_errno_with_message!(Errno::EINVAL, "FUSE write frame exceeds maximum size");
        }
        let mut buf = vec![0u8; len];
        let mut writer = VmWriter::from(buf.as_mut_slice());
        reader.read_fallible(&mut writer)?;
        self.conn().deliver_daemon_reply(&buf)
    }
}

impl PerOpenFileOps for FuseDevFile {
    fn is_scm_rights_proven_leaf(&self) -> bool {
        true
    }

    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl_with_table(
        &self,
        _path: &Path,
        raw_ioctl: RawIoctl,
        file_table: &mut FileTableRefMut,
    ) -> Option<Result<i32>> {
        if raw_ioctl.cmd() != FUSE_DEV_IOC_CLONE {
            return None;
        }

        let res = (|| -> Result<i32> {
            let old_raw_fd: u32 = current_userspace!().read_val(raw_ioctl.arg())?;
            let old_fd = FileDesc::try_from(old_raw_fd as i32)
                .map_err(|_| Error::with_message(Errno::EINVAL, "invalid FUSE clone fd"))?;
            let old_file = file_table
                .read_with(|inner| inner.get_file(old_fd).cloned())
                .map_err(|_| Error::with_message(Errno::EINVAL, "FUSE clone fd not found"))?;
            let old_inode = old_file
                .downcast_ref::<InodeHandle>()
                .ok_or_else(|| Error::with_message(Errno::EINVAL, "not a FUSE device fd"))?;
            let old_fuse = old_inode
                .downcast_open_file::<FuseDevFile>()?
                .ok_or_else(|| Error::with_message(Errno::EINVAL, "not a /dev/fuse file"))?;
            let target_conn = old_fuse.conn();
            if !target_conn.is_mounted() {
                return_errno_with_message!(
                    Errno::EINVAL,
                    "cannot clone an unmounted /dev/fuse descriptor"
                );
            }

            let mut my_conn = self.conn.lock();
            if my_conn.is_mounted() || Arc::ptr_eq(&*my_conn, &target_conn) {
                return_errno_with_message!(
                    Errno::EINVAL,
                    "destination /dev/fuse descriptor is already bound"
                );
            }
            target_conn.inc_open_devs();
            let prev_conn = core::mem::replace(&mut *my_conn, target_conn);
            drop(my_conn);
            prev_conn.dec_open_devs();
            Ok(0)
        })();
        Some(res)
    }
}

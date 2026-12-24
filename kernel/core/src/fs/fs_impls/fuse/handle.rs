// SPDX-License-Identifier: MPL-2.0

//! Per-open FUSE handles. Reads and writes go directly to the daemon.

use aster_fuse::{
    FsyncFlags, FsyncOperation, FsyncdirOperation, FuseFileHandle, FuseNodeId, FuseOpenFlags,
    FuseOperation, OpenOperation, OpenReq, OpendirOperation, ReadOperation, ReadReq,
    ReaddirOperation, ReleaseFlags, ReleaseKind, ReleaseOperation, WriteFlags, WriteOperation,
    WriteReq, ops::release::ReleaseOptions,
};

use super::{FuseFs, channel::CHUNK, inode::Node};
use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, CreationFlags, InodeType, PerOpenFileOps, StatusFlags, SyncMode},
        utils::DirentVisitor,
        vfs::inode::{FileOps, Inode},
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
};

pub(super) struct Handle {
    fs: Arc<FuseFs>,
    node: Arc<Node>,
    fh: FuseFileHandle,
    flags: u32,
    open_flags: FuseOpenFlags,
}

impl Handle {
    pub(super) fn open(
        node: Arc<Node>,
        access: AccessMode,
        status: StatusFlags,
        truncate: bool,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        let fs = node.checked_mount()?;
        let flags = access as u32 | status.bits();
        let req = OpenReq::new(if truncate {
            flags | CreationFlags::O_TRUNC.bits()
        } else {
            flags
        });
        let reply = match node.type_() {
            InodeType::Dir => node.call(OpendirOperation::new(req))?,
            InodeType::File => node.call(OpenOperation::new(req))?,
            _ => return Err(errno!(EOPNOTSUPP)),
        };
        Ok(Box::new(Self {
            fs,
            node,
            fh: reply.fh(),
            flags,
            open_flags: reply.open_flags(),
        }))
    }
    pub(super) fn release(fs: &FuseFs, id: FuseNodeId, dir: bool, fh: FuseFileHandle, flags: u32) {
        let kind = if dir {
            ReleaseKind::Directory
        } else {
            ReleaseKind::File
        };
        let op = ReleaseOperation::new(fh, flags, ReleaseOptions::new(kind, ReleaseFlags::empty()));
        fs.connection.send(id, op);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        Self::release(
            &self.fs,
            self.node.id,
            self.node.type_() == InodeType::Dir,
            self.fh,
            self.flags,
        );
    }
}
impl Pollable for Handle {
    fn poll(&self, mask: IoEvents, _: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for Handle {
    fn read_at(&self, offset: usize, writer: &mut VmWriter, _: StatusFlags) -> Result<usize> {
        if self.node.type_() != InodeType::File {
            return Err(errno!(EISDIR));
        }
        self.fs.check_owner()?;
        let size = writer.avail().min(self.fs.max_read);
        if size == 0 {
            return Ok(0);
        }
        let req = ReadReq::new(self.fh, offset as u64, size as u32, self.flags);
        let bytes = self
            .fs
            .connection
            .request(self.node.id, ReadOperation::new(req), &[])?;
        if bytes.len() > size {
            return Err(errno!(EIO));
        }
        Ok(writer
            .write_fallible(&mut VmReader::from(bytes.as_slice()))
            .map_err(|(e, _)| e)?)
    }
    fn write_at(&self, offset: usize, reader: &mut VmReader, status: StatusFlags) -> Result<usize> {
        if self.node.type_() != InodeType::File {
            return Err(errno!(EISDIR));
        }
        self.fs.check_owner()?;
        let size = reader.remain().min(CHUNK);
        if size == 0 {
            return Ok(0);
        }
        let offset = if status.contains(StatusFlags::O_APPEND) {
            self.node.metadata()?.size
        } else {
            offset
        };
        let req = WriteReq::new(
            self.fh,
            offset as u64,
            size as u32,
            self.flags,
            WriteFlags::empty(),
        );
        let mut data = vec![0; size];
        let mut copy = reader.clone();
        copy.read_fallible(&mut VmWriter::from(data.as_mut_slice()))
            .map_err(|(e, _)| e)?;
        let reply = self
            .fs
            .connection
            .request(self.node.id, WriteOperation::new(req), &data)?;
        let count =
            WriteOperation::parse_reply(reply.len(), &mut VmReader::from(reply.as_slice()))?.size();
        if count > size {
            return Err(errno!(EIO));
        }
        reader.skip(count);
        Ok(count)
    }
    fn readdir_at(&self, offset: usize, visitor: &mut dyn DirentVisitor) -> Result<usize> {
        if self.node.type_() != InodeType::Dir {
            return Err(errno!(ENOTDIR));
        }
        let req = ReadReq::new(self.fh, offset as u64, CHUNK as u32, self.flags);
        let entries = self.node.call(ReaddirOperation::new(req))?;
        let mut cursor = offset;
        for entry in entries {
            let next = entry.offset().get() as usize;
            if next <= cursor || entry.name().contains(['/', '\0']) {
                return Err(errno!(EIO));
            }
            if let Err(err) = visitor.visit(entry.name(), entry.ino(), entry.type_().into(), next) {
                if cursor == offset {
                    return Err(err);
                }
                break;
            }
            cursor = next;
        }
        Ok(cursor - offset)
    }
}
impl PerOpenFileOps for Handle {
    fn check_seekable(&self) -> Result<()> {
        if self
            .open_flags
            .intersects(FuseOpenFlags::FOPEN_STREAM | FuseOpenFlags::FOPEN_NONSEEKABLE)
        {
            return Err(errno!(ESPIPE));
        }
        Ok(())
    }
    fn is_offset_aware(&self) -> bool {
        true
    }
    fn seek_end(&self) -> Result<Option<usize>> {
        Ok(Some(self.node.metadata()?.size))
    }
    fn sync(&self, mode: SyncMode) -> Result<()> {
        let flags = match mode {
            SyncMode::Data => FsyncFlags::FDATASYNC,
            SyncMode::Full => FsyncFlags::empty(),
        };
        let result = if self.node.type_() == InodeType::Dir {
            self.node.call(FsyncdirOperation::new(self.fh, flags))
        } else {
            self.node.call(FsyncOperation::new(self.fh, flags))
        };
        match result {
            Err(err) if err.error() == Errno::ENOSYS => Ok(()),
            result => result,
        }
    }
}

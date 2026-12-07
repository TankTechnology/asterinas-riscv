// SPDX-License-Identifier: MPL-2.0

//! Inode, inode cache, `PageCacheBackend`, and per-open file/dir handles for `"fuse"`.

use core::{
    ops::Deref,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

use aster_fuse::{
    Attr, CreateOperation, CreateReq, EntryReply, FUSE_ROOT_ID, FuseAttrReply, FuseError,
    FuseFileHandle, FuseGeneration, FuseInitFlags, FuseNodeId, FuseOpenFlags, GetattrFlags,
    GetattrOperation, GetattrReq, LinkOperation, LinkReq, LookupCount, LookupOperation,
    MkdirOperation, MkdirReq, MknodOperation, MknodReq, OpenOperation, OpenReq, OpendirOperation,
    ReadReq, ReleaseFlags, ReleaseKind, RenameOperation, RenameReq, RmdirOperation,
    SetattrOperation, SetattrReq, SetattrValid, UnlinkOperation, WriteFlags, WriteReq,
    ops::release::ReleaseOptions,
};
use device_id::DeviceId;
use hashbrown::HashMap;
use io_util::batch::IoBatch;
use ostd::mm::{VmIo, io::util::HasVmReaderWriter};

use super::{
    conn::{AttrVersion, XattrReply},
    fs::FuseFs,
    valid_until,
};
use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, CreationFlags, InodeMode, InodeType, PerOpenFileOps, StatusFlags},
        utils::DirentVisitor,
        vfs::{
            file_system::FileSystem,
            inode::{
                Extension, FileOps, Inode, Metadata, MknodType, RenameMode, RevalidationPolicy,
                SymbolicLink,
            },
            xattr::{XATTR_LIST_MAX_LEN, XATTR_VALUE_MAX_LEN, XattrName, XattrNamespace},
        },
    },
    prelude::*,
    process::{
        Gid, Uid,
        signal::{PollHandle, Pollable},
    },
    thread::work_queue::{self, WorkPriority},
    time::clocks::{MonotonicCoarseClock, RealTimeCoarseClock},
    vm::page_cache::{CachePageExt, LockedCachePage, PageCache, PageCacheBackend},
};

const FUSE_READDIR_BUF_SIZE: u32 = 4096;

/// In-memory inode cache keyed by FUSE node ID.
pub(super) struct InodeCache {
    inodes: RwMutex<HashMap<FuseNodeId, Weak<FuseInode>>>,
}

impl InodeCache {
    pub(super) fn new(root: &Arc<FuseInode>) -> Self {
        let inodes = RwMutex::new(HashMap::from_iter([(root.nodeid(), Arc::downgrade(root))]));
        Self { inodes }
    }

    pub(super) fn lookup_inode(
        &self,
        lookup_reply: EntryReply,
        request_attr_version: AttrVersion,
        fs: &Arc<FuseFs>,
    ) -> Result<Arc<FuseInode>> {
        let nodeid = lookup_reply.nodeid();
        if let Some(inode) = self
            .inodes
            .read()
            .get(&nodeid)
            .and_then(Weak::upgrade)
            .filter(|inode| inode.generation() == lookup_reply.generation())
        {
            inode.update_from_entry_reply(&lookup_reply, request_attr_version)?;
            return Ok(inode);
        }

        let mut inode_cache = self.inodes.write();
        if let Some(inode) = inode_cache
            .get(&nodeid)
            .and_then(Weak::upgrade)
            .filter(|inode| inode.generation() == lookup_reply.generation())
        {
            drop(inode_cache);
            inode.update_from_entry_reply(&lookup_reply, request_attr_version)?;
            return Ok(inode);
        }

        let inode = FuseInode::new_from_entry_reply(lookup_reply, fs);
        inode_cache.insert(nodeid, Arc::downgrade(&inode));
        Ok(inode)
    }

    pub(super) fn insert_inode(&self, inode: &Arc<FuseInode>) {
        self.inodes
            .write()
            .insert(inode.nodeid(), Arc::downgrade(inode));
    }

    pub(super) fn remove_inode(&self, inode: &FuseInode) -> Option<Weak<FuseInode>> {
        let nodeid = inode.nodeid();
        let mut inodes = self.inodes.write();
        if inodes
            .get(&nodeid)
            .is_some_and(|cached| cached.ptr_eq(&inode.weak_self))
        {
            return inodes.remove(&nodeid);
        }
        None
    }
}

/// Deferred state between `Inode::create(InodeType::SymLink)` and `Inode::write_link(target)`.
struct PendingSymlink {
    parent_nodeid: FuseNodeId,
    name: String,
}

#[derive(Clone, Copy)]
enum StaleAttrAction {
    Discard,
    MergeSetattr(SetattrValid),
    MergeLink,
}

struct InodeInner {
    page_cache: Option<PageCache>,
    metadata: Metadata,
    attr_valid_until: Duration,
    attr_version: AttrVersion,
}

impl InodeInner {
    fn invalidate_page_cache(&self) -> Result<()> {
        let Some(page_cache) = &self.page_cache else {
            return Ok(());
        };
        let cached_size = page_cache.size();
        if cached_size > 0 {
            page_cache.invalidate_range(0..cached_size)?;
        }
        Ok(())
    }
}

/// A cached user-space FUSE inode.
pub(super) struct FuseInode {
    nodeid: AtomicU64,
    generation: AtomicU64,
    type_: InodeType,
    lookup_count: LookupCount,
    size: AtomicUsize,
    inner: RwMutex<InodeInner>,
    entry_valid_until: Mutex<Duration>,
    pending_symlink: Mutex<Option<PendingSymlink>>,
    open_handles: OpenHandles,
    fs: Weak<FuseFs>,
    extension: Extension,
    weak_self: Weak<Self>,
}

impl FuseInode {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn new_root(
        root_type: InodeType,
        root_mode: InodeMode,
        uid: Uid,
        gid: Gid,
        blksize: usize,
        fs: Weak<FuseFs>,
        container_dev_id: DeviceId,
        attr_version: AttrVersion,
    ) -> Arc<Self> {
        let now = RealTimeCoarseClock::get().read_time();
        let metadata = Metadata {
            ino: FUSE_ROOT_ID.as_u64(),
            size: 0,
            optimal_block_size: blksize,
            nr_sectors_allocated: 0,
            last_access_at: now,
            last_modify_at: now,
            last_meta_change_at: now,
            type_: root_type,
            mode: root_mode,
            nr_hard_links: if root_type == InodeType::Dir { 2 } else { 1 },
            uid,
            gid,
            container_dev_id,
            self_dev_id: None,
            birth_at: None,
        };
        Arc::new_cyclic(|weak_self| Self {
            nodeid: AtomicU64::new(FUSE_ROOT_ID.as_u64()),
            generation: AtomicU64::new(0),
            type_: root_type,
            lookup_count: LookupCount::zero(),
            size: AtomicUsize::new(0),
            inner: RwMutex::new(InodeInner {
                page_cache: root_type.is_regular_file().then(|| {
                    PageCache::new_with_backend(0, weak_self.clone() as _).unwrap()
                }),
                metadata,
                // Expire immediately so the first stat/lookup after mount triggers FUSE_GETATTR.
                attr_valid_until: Duration::ZERO,
                attr_version,
            }),
            entry_valid_until: Mutex::new(Duration::MAX),
            pending_symlink: Mutex::new(None),
            open_handles: OpenHandles::new(),
            fs,
            extension: Extension::new(),
            weak_self: weak_self.clone(),
        })
    }

    pub(super) fn new_from_entry_reply(entry_reply: EntryReply, fs: &Arc<FuseFs>) -> Arc<Self> {
        let metadata = metadata_from_attr(entry_reply.attr(), fs.container_device_id());
        let entry_valid_until = valid_until(entry_reply.entry_valid(), entry_reply.entry_valid_nsec());
        let attr_valid_until = valid_until(entry_reply.attr_valid(), entry_reply.attr_valid_nsec());
        let attr_version = fs.conn().bump_attr_version();
        Arc::new_cyclic(|weak_self| Self {
            nodeid: AtomicU64::new(entry_reply.nodeid().as_u64()),
            generation: AtomicU64::new(entry_reply.generation().as_u64()),
            type_: metadata.type_,
            lookup_count: LookupCount::initial(),
            size: AtomicUsize::new(metadata.size),
            inner: RwMutex::new(InodeInner {
                page_cache: metadata.type_.is_regular_file().then(|| {
                    PageCache::new_with_backend(metadata.size, weak_self.clone() as _).unwrap()
                }),
                metadata,
                attr_valid_until,
                attr_version,
            }),
            entry_valid_until: Mutex::new(entry_valid_until),
            pending_symlink: Mutex::new(None),
            open_handles: OpenHandles::new(),
            fs: Arc::downgrade(fs),
            extension: Extension::new(),
            weak_self: weak_self.clone(),
        })
    }

    fn new_pending_symlink(
        parent_nodeid: FuseNodeId,
        name: &str,
        mode: InodeMode,
        fs: &Arc<FuseFs>,
    ) -> Arc<Self> {
        let now = RealTimeCoarseClock::get().read_time();
        let metadata = Metadata {
            ino: 0,
            size: 0,
            optimal_block_size: 4096,
            nr_sectors_allocated: 0,
            last_access_at: now,
            last_modify_at: now,
            last_meta_change_at: now,
            type_: InodeType::SymLink,
            mode,
            nr_hard_links: 1,
            uid: Uid::new_root(),
            gid: Gid::new_root(),
            container_dev_id: fs.container_device_id(),
            self_dev_id: None,
            birth_at: None,
        };
        Arc::new_cyclic(|weak_self| Self {
            nodeid: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            type_: InodeType::SymLink,
            lookup_count: LookupCount::zero(),
            size: AtomicUsize::new(0),
            inner: RwMutex::new(InodeInner {
                page_cache: None,
                metadata,
                attr_valid_until: Duration::ZERO,
                attr_version: fs.conn().bump_attr_version(),
            }),
            entry_valid_until: Mutex::new(Duration::ZERO),
            pending_symlink: Mutex::new(Some(PendingSymlink {
                parent_nodeid,
                name: name.to_string(),
            })),
            open_handles: OpenHandles::new(),
            fs: Arc::downgrade(fs),
            extension: Extension::new(),
            weak_self: weak_self.clone(),
        })
    }

    fn fs_ref(&self) -> Result<Arc<FuseFs>> {
        self.fs
            .upgrade()
            .ok_or_else(|| Error::with_message(Errno::ENOTCONN, "FUSE mount is disconnected"))
    }

    pub(super) fn nodeid(&self) -> FuseNodeId {
        FuseNodeId::new(self.nodeid.load(Ordering::Acquire))
    }

    fn generation(&self) -> FuseGeneration {
        FuseGeneration::new(self.generation.load(Ordering::Acquire))
    }

    fn size_val(&self) -> usize {
        self.size.load(Ordering::Acquire)
    }

    fn set_size(&self, size: usize) {
        self.size.store(size, Ordering::Release);
    }

    fn expire_attr_cache(&self) {
        self.inner.write().attr_valid_until = MonotonicCoarseClock::get().read_time();
    }

    fn invalidate_whole_page_cache(&self) -> Result<()> {
        self.inner.write().invalidate_page_cache()
    }

    fn update_from_entry_reply(
        &self,
        entry_reply: &EntryReply,
        request_attr_version: AttrVersion,
    ) -> Result<()> {
        self.lookup_count.acquire();
        self.commit_attr_reply(
            FuseAttrReply::from(entry_reply),
            request_attr_version,
            StaleAttrAction::Discard,
        )?;
        *self.entry_valid_until.lock() =
            valid_until(entry_reply.entry_valid(), entry_reply.entry_valid_nsec());
        Ok(())
    }

    fn commit_attr_reply(
        &self,
        attr_reply: FuseAttrReply,
        request_attr_version: AttrVersion,
        stale_action: StaleAttrAction,
    ) -> Result<()> {
        let fs = self.fs_ref()?;
        let now = MonotonicCoarseClock::get().read_time();
        let metadata = metadata_from_attr(attr_reply.attr(), fs.container_device_id());
        let attr_valid_until = valid_until(attr_reply.attr_valid(), attr_reply.attr_valid_nsec());
        let session_flags = fs.conn().negotiated_flags();

        let mut inner = self.inner.write();
        let old_size = self.size_val();
        let old_mtime = inner.metadata.last_modify_at;

        if request_attr_version >= inner.attr_version {
            inner.metadata = metadata;
            inner.attr_valid_until = attr_valid_until;
            inner.attr_version = fs.conn().bump_attr_version();
        } else {
            match stale_action {
                StaleAttrAction::Discard => {}
                StaleAttrAction::MergeSetattr(valid) => {
                    merge_setattr_fields(&mut inner.metadata, metadata, valid);
                    inner.attr_valid_until = now;
                    inner.attr_version = fs.conn().bump_attr_version();
                }
                StaleAttrAction::MergeLink => {
                    inner.metadata.nr_hard_links = metadata.nr_hard_links;
                    inner.metadata.last_meta_change_at = metadata.last_meta_change_at;
                    inner.attr_valid_until = now;
                    inner.attr_version = fs.conn().bump_attr_version();
                }
            }
        }

        let new_size = inner.metadata.size;
        self.set_size(new_size);
        let is_mtime_changed = old_mtime != inner.metadata.last_modify_at;

        let Some(page_cache) = &inner.page_cache else {
            return Ok(());
        };
        if new_size != old_size {
            page_cache.resize(new_size, old_size)?;
        }
        if session_flags.contains(FuseInitFlags::AUTO_INVAL_DATA) && is_mtime_changed {
            inner.invalidate_page_cache()?;
        }
        Ok(())
    }

    fn revalidate_attr(&self, fh: Option<FuseFileHandle>) -> Result<()> {
        if self.nodeid().as_u64() == 0 {
            return_errno_with_message!(Errno::ENOENT, "uninitialized FUSE symlink");
        }
        let now = MonotonicCoarseClock::get().read_time();
        if now < self.inner.read().attr_valid_until {
            return Ok(());
        }
        let fs = self.fs_ref()?;
        let request_attr_version = fs.conn().snapshot_attr_version();
        let getattr_req = match fh {
            Some(fh) if fh.as_u64() != 0 => GetattrReq::new(GetattrFlags::GETATTR_FH, fh),
            _ => GetattrReq::new(GetattrFlags::empty(), FuseFileHandle::new(0)),
        };
        let attr_reply = fs
            .conn()
            .do_fuse_op(self.nodeid(), GetattrOperation::new(getattr_req))?;
        self.commit_attr_reply(attr_reply, request_attr_version, StaleAttrAction::Discard)
    }

    fn revalidate_lookup(&self, parent_nodeid: FuseNodeId, name: &str) -> Result<()> {
        if self.nodeid().as_u64() == 0 {
            return_errno_with_message!(Errno::ESTALE, "uninitialized FUSE symlink");
        }
        let now = MonotonicCoarseClock::get().read_time();
        if now < *self.entry_valid_until.lock() {
            return Ok(());
        }
        let fs = self.fs_ref()?;
        let request_attr_version = fs.conn().snapshot_attr_version();
        let lookup_reply = fs
            .conn()
            .do_fuse_op(parent_nodeid, LookupOperation::new(name))?;
        if lookup_reply.nodeid() != self.nodeid() || lookup_reply.generation() != self.generation()
        {
            let _ = fs.conn().forget(lookup_reply.nodeid(), 1);
            return_errno_with_message!(Errno::ESTALE, "FUSE stale dentry after revalidate");
        }
        self.update_from_entry_reply(&lookup_reply, request_attr_version)
    }

    fn setattr(&self, setattr_req: SetattrReq) -> Result<()> {
        let fs = self.fs_ref()?;
        let request_attr_version = fs.conn().snapshot_attr_version();
        let valid = setattr_req.valid();
        let attr_reply = fs
            .conn()
            .do_fuse_op(self.nodeid(), SetattrOperation::new(setattr_req))?;
        self.commit_attr_reply(
            attr_reply,
            request_attr_version,
            StaleAttrAction::MergeSetattr(valid),
        )
    }

    fn do_open_file_rpc(&self, flags: u32) -> Result<(FuseFileHandle, FuseOpenFlags, bool)> {
        let fs = self.fs_ref()?;
        if fs.conn().no_open() {
            return Ok((FuseFileHandle::new(0), FuseOpenFlags::empty(), false));
        }
        match fs
            .conn()
            .do_fuse_op(self.nodeid(), OpenOperation::new(OpenReq::new(flags)))
        {
            Ok(open_out) => Ok((open_out.fh(), open_out.open_flags(), true)),
            Err(FuseError::RemoteError(code)) if code == -(Errno::ENOSYS as i32) => {
                fs.conn().set_no_open();
                Ok((FuseFileHandle::new(0), FuseOpenFlags::empty(), false))
            }
            Err(err) => Err(Error::from(err)),
        }
    }

    fn do_opendir_rpc(&self, flags: u32) -> Result<(FuseFileHandle, FuseOpenFlags, bool)> {
        let fs = self.fs_ref()?;
        if fs.conn().no_opendir() {
            return Ok((FuseFileHandle::new(0), FuseOpenFlags::empty(), false));
        }
        match fs
            .conn()
            .do_fuse_op(self.nodeid(), OpendirOperation::new(OpenReq::new(flags)))
        {
            Ok(open_out) => Ok((open_out.fh(), open_out.open_flags(), true)),
            Err(FuseError::RemoteError(code)) if code == -(Errno::ENOSYS as i32) => {
                fs.conn().set_no_opendir();
                Ok((FuseFileHandle::new(0), FuseOpenFlags::empty(), false))
            }
            Err(err) => Err(Error::from(err)),
        }
    }

    fn open_transient_handle(&self, access_mode: AccessMode) -> Result<Arc<FuseOpenHandle>> {
        let (fh, open_flags, send_release) = self.do_open_file_rpc(access_mode as u32)?;
        Ok(FuseOpenHandle::new(
            fh,
            self.nodeid(),
            access_mode,
            StatusFlags::empty(),
            open_flags,
            send_release,
            self.fs.clone(),
            ReleaseOptions::new(ReleaseKind::File, ReleaseFlags::empty()),
        ))
    }

    fn open_file(
        &self,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        let inode = self
            .weak_self
            .upgrade()
            .ok_or_else(|| Error::with_message(Errno::EIO, "FUSE inode unavailable"))?;
        let (fh, open_flags, send_release) =
            self.do_open_file_rpc((access_mode as u32) | status_flags.bits())?;
        let use_cache = self.inner.read().page_cache.is_some()
            && !status_flags.contains(StatusFlags::O_DIRECT)
            && !open_flags.contains(FuseOpenFlags::FOPEN_DIRECT_IO);

        let open_handle = FuseOpenHandle::new(
            fh,
            self.nodeid(),
            access_mode,
            status_flags,
            open_flags,
            send_release,
            self.fs.clone(),
            ReleaseOptions::new(ReleaseKind::File, ReleaseFlags::RELEASE_FLUSH),
        );
        if !open_flags.contains(FuseOpenFlags::FOPEN_KEEP_CACHE) {
            self.invalidate_whole_page_cache()?;
        }
        if use_cache {
            self.open_handles.insert(&open_handle);
        }
        Ok(Box::new(FuseFile {
            inode,
            open_handle,
            use_cache,
        }))
    }

    fn open_directory(
        &self,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        let inode = self
            .weak_self
            .upgrade()
            .ok_or_else(|| Error::with_message(Errno::EIO, "FUSE inode unavailable"))?;
        let (fh, open_flags, send_release) = self.do_opendir_rpc(0)?;
        let open_handle = FuseOpenHandle::new(
            fh,
            self.nodeid(),
            access_mode,
            status_flags,
            open_flags,
            send_release,
            self.fs.clone(),
            ReleaseOptions::new(ReleaseKind::Directory, ReleaseFlags::empty()),
        );
        Ok(Box::new(FuseDir { inode, open_handle }))
    }

    fn cached_read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        fh: FuseFileHandle,
        flags: u32,
    ) -> Result<usize> {
        if self.inner.read().page_cache.is_none() {
            return self.direct_read_at(offset, writer, fh, flags);
        }
        self.revalidate_attr(Some(fh))?;
        let inner = self.inner.read();
        let file_size = self.size_val();
        let start = file_size.min(offset);
        let end = file_size.min(offset.saturating_add(writer.avail()));
        let read_len = end - start;
        if read_len == 0 {
            return Ok(0);
        }
        let mut limited_writer = writer.clone_exclusive();
        limited_writer.limit(read_len);
        inner
            .page_cache
            .as_ref()
            .unwrap()
            .read(start, &mut limited_writer)?;
        writer.skip(read_len);
        Ok(read_len)
    }

    fn direct_read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        fh: FuseFileHandle,
        flags: u32,
    ) -> Result<usize> {
        let to_read = writer.avail();
        if to_read == 0 {
            return Ok(0);
        }
        let fs = self.fs_ref()?;
        let max_chunk = (fs.conn().max_write() as usize).max(PAGE_SIZE);
        let mut total_copied = 0usize;
        while writer.avail() > 0 {
            let chunk = writer.avail().min(max_chunk);
            let cur_off = offset.saturating_add(total_copied) as u64;
            let data = fs
                .conn()
                .read(self.nodeid(), ReadReq::new(fh, cur_off, chunk as u32, flags))?;
            if data.is_empty() {
                break;
            }
            let mut reader = VmReader::from(data.as_slice());
            writer.write_fallible(&mut reader)?;
            total_copied += data.len();
            if data.len() < chunk {
                break;
            }
        }
        Ok(total_copied)
    }

    fn direct_write_at(
        &self,
        offset: Option<usize>,
        reader: &mut VmReader,
        fh: FuseFileHandle,
        flags: u32,
    ) -> Result<usize> {
        let write_len = reader.remain();
        if write_len == 0 {
            return Ok(0);
        }
        let fs = self.fs_ref()?;
        let mut inner = self.inner.write();
        let base_offset = offset.unwrap_or_else(|| self.size_val());
        let write_end = base_offset
            .checked_add(write_len)
            .ok_or_else(|| Error::with_message(Errno::EOVERFLOW, "FUSE write overflow"))?;
        if let Some(page_cache) = &inner.page_cache {
            page_cache.invalidate_range(base_offset..write_end)?;
        }

        let max_write = fs.conn().max_write() as usize;
        let mut total_written = 0usize;
        while reader.has_remain() {
            let chunk = reader.remain().min(max_write);
            let mut buf = vec![0u8; chunk];
            let mut chunk_reader = reader.clone();
            chunk_reader.limit(chunk);
            if let Err((err, _)) = VmWriter::from(buf.as_mut_slice()).write_fallible(&mut chunk_reader) {
                if total_written > 0 {
                    break;
                }
                return Err(err.into());
            }
            let req_off = base_offset + total_written;
            let written = match fs.conn().write(
                self.nodeid(),
                WriteReq::new(
                    fh,
                    req_off as u64,
                    chunk as u32,
                    flags,
                    WriteFlags::empty(),
                ),
                &buf,
            ) {
                Ok(n) => n,
                Err(_) if total_written > 0 => break,
                Err(err) => return Err(Error::from(err)),
            };
            if written == 0 {
                break;
            }
            reader.skip(written);
            total_written += written;
            if written < chunk {
                break;
            }
        }

        let new_size = self.size_val().max(base_offset + total_written);
        let now = RealTimeCoarseClock::get().read_time();
        if let Some(page_cache) = &inner.page_cache
            && new_size > self.size_val()
        {
            let _ = page_cache.resize(new_size, self.size_val());
        }
        inner.metadata.size = new_size;
        inner.metadata.nr_sectors_allocated = new_size.div_ceil(512);
        inner.metadata.last_modify_at = now;
        inner.metadata.last_meta_change_at = now;
        inner.attr_valid_until = MonotonicCoarseClock::get().read_time();
        inner.attr_version = fs.conn().bump_attr_version();
        self.set_size(new_size);

        Ok(total_written)
    }

    fn readdir(
        &self,
        fh: FuseFileHandle,
        offset: usize,
        flags: u32,
        visitor: &mut dyn DirentVisitor,
    ) -> Result<usize> {
        let fs = self.fs_ref()?;
        let entries = fs.conn().readdir(
            self.nodeid(),
            ReadReq::new(fh, offset as u64, FUSE_READDIR_BUF_SIZE, flags),
        )?;

        let mut iterate_offset = offset;
        let visit_res = (|| -> Result<()> {
            for entry in &entries {
                let raw_next = entry.offset().get() as usize;
                let next_offset = if raw_next > iterate_offset {
                    raw_next
                } else {
                    iterate_offset + 1
                };
                visitor.visit(entry.name(), entry.ino(), entry.type_().into(), next_offset)?;
                iterate_offset = next_offset;
            }
            Ok(())
        })();

        if let Err(err) = visit_res
            && iterate_offset == offset
        {
            return Err(err);
        }
        self.expire_attr_cache();
        Ok(iterate_offset - offset)
    }

    fn readable_page_handle(&self) -> Result<Arc<FuseOpenHandle>> {
        if let Some(handle) = self.open_handles.find_readable_handle() {
            return Ok(handle);
        }
        self.open_transient_handle(AccessMode::O_RDONLY)
    }

    fn writable_page_handle(&self) -> Result<Arc<FuseOpenHandle>> {
        if let Some(handle) = self.open_handles.find_writable_handle() {
            return Ok(handle);
        }
        self.open_transient_handle(AccessMode::O_RDWR)
    }
}

impl PageCacheBackend for FuseInode {
    fn read_page_async(
        &self,
        idx: usize,
        locked_page: LockedCachePage,
        io_batch: &mut IoBatch,
    ) -> Result<()> {
        let handle = self.readable_page_handle()?;
        let fs = self.fs_ref()?;
        let page_off = idx
            .checked_mul(PAGE_SIZE)
            .ok_or_else(|| Error::with_message(Errno::EOVERFLOW, "FUSE page offset overflow"))?;
        let read_req = ReadReq::new(
            handle.fh,
            page_off as u64,
            PAGE_SIZE as u32,
            handle.file_flags(),
        );
        let cache_page = locked_page.deref().clone();
        let waiter = fs.conn().read_page_async(self.nodeid(), read_req, move |res| {
            if let Ok(payload) = res
                && payload.len() <= PAGE_SIZE
            {
                let mut writer = cache_page.writer();
                let mut reader = VmReader::from(payload);
                writer.write(&mut reader);
                if payload.len() < PAGE_SIZE {
                    writer.fill_zeros(PAGE_SIZE - payload.len());
                }
                locked_page.set_up_to_date();
            }
            drop(handle);
        })?;
        io_batch.push(waiter);
        Ok(())
    }

    fn write_page_async(
        &self,
        idx: usize,
        locked_page: LockedCachePage,
        io_batch: &mut IoBatch,
    ) -> Result<()> {
        locked_page.wait_until_finish_writing_back();
        let page_start = idx
            .checked_mul(PAGE_SIZE)
            .ok_or_else(|| Error::with_message(Errno::EOVERFLOW, "FUSE page offset overflow"))?;
        let file_size = self.size_val();
        if page_start >= file_size {
            return_errno_with_message!(Errno::EINVAL, "FUSE writeback page is beyond EOF");
        }
        let writeback_len = PAGE_SIZE.min(file_size - page_start);
        let mut buf = vec![0u8; writeback_len];
        let mut page_reader = locked_page.reader();
        page_reader.limit(writeback_len);
        VmWriter::from(buf.as_mut_slice()).write(&mut page_reader);

        locked_page.set_writing_back();
        locked_page.set_up_to_date();
        let page = locked_page.unlock();

        let handle = match self.writable_page_handle() {
            Ok(h) => h,
            Err(err) => {
                let lp = page.lock();
                lp.set_dirty();
                lp.clear_writing_back();
                return Err(err);
            }
        };
        let fs = match self.fs_ref() {
            Ok(fs) => fs,
            Err(err) => {
                let lp = page.lock();
                lp.set_dirty();
                lp.clear_writing_back();
                return Err(err);
            }
        };
        let write_req = WriteReq::new(
            handle.fh,
            page_start as u64,
            writeback_len as u32,
            handle.file_flags(),
            WriteFlags::empty(),
        );
        let complete_page = page.clone();
        match fs.conn().write_page_async(self.nodeid(), write_req, &buf, move |_res| {
            complete_page.clear_writing_back();
            drop(handle);
        }) {
            Ok(waiter) => {
                io_batch.push(waiter);
                Ok(())
            }
            Err(err) => {
                let lp = page.lock();
                lp.set_dirty();
                lp.clear_writing_back();
                Err(Error::from(err))
            }
        }
    }
}

impl Inode for FuseInode {
    fn size(&self) -> usize {
        self.size_val()
    }

    fn resize(&self, new_size: usize) -> Result<()> {
        if self.type_ != InodeType::File {
            return_errno_with_message!(Errno::EISDIR, "resize on non-regular FUSE file");
        }
        let size = u64::try_from(new_size)
            .map_err(|_| Error::with_message(Errno::EFBIG, "FUSE resize too large"))?;
        self.setattr(SetattrReq::new(SetattrValid::FATTR_SIZE).set_size(size))
    }

    fn metadata(&self) -> Result<Metadata> {
        self.revalidate_attr(None)?;
        Ok(self.inner.read().metadata)
    }

    fn ino(&self) -> u64 {
        self.nodeid().as_u64()
    }

    fn type_(&self) -> InodeType {
        self.type_
    }

    fn mode(&self) -> Result<InodeMode> {
        Ok(self.metadata()?.mode)
    }

    fn set_mode(&self, mode: InodeMode) -> Result<()> {
        let mode_bits = self.type_ as u32 | u32::from(mode.bits());
        self.setattr(SetattrReq::new(SetattrValid::FATTR_MODE).set_mode(mode_bits))
    }

    fn owner(&self) -> Result<Uid> {
        Ok(self.metadata()?.uid)
    }

    fn set_owner(&self, uid: Uid) -> Result<()> {
        self.setattr(SetattrReq::new(SetattrValid::FATTR_UID).set_uid(uid.into()))
    }

    fn group(&self) -> Result<Gid> {
        Ok(self.metadata()?.gid)
    }

    fn set_group(&self, gid: Gid) -> Result<()> {
        self.setattr(SetattrReq::new(SetattrValid::FATTR_GID).set_gid(gid.into()))
    }

    fn atime(&self) -> Duration {
        self.inner.read().metadata.last_access_at
    }

    fn set_atime(&self, time: Duration) {
        let _ = self.setattr(
            SetattrReq::new(SetattrValid::empty()).set_atime(time.as_secs(), time.subsec_nanos()),
        );
    }

    fn mtime(&self) -> Duration {
        self.inner.read().metadata.last_modify_at
    }

    fn set_mtime(&self, time: Duration) {
        let _ = self.setattr(
            SetattrReq::new(SetattrValid::empty()).set_mtime(time.as_secs(), time.subsec_nanos()),
        );
    }

    fn ctime(&self) -> Duration {
        self.inner.read().metadata.last_meta_change_at
    }

    fn set_ctime(&self, time: Duration) {
        let _ = self.setattr(
            SetattrReq::new(SetattrValid::empty()).set_ctime(time.as_secs(), time.subsec_nanos()),
        );
    }

    fn page_cache(&self) -> Option<PageCache> {
        self.inner.read().page_cache.clone()
    }

    fn open(
        &self,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Option<Result<Box<dyn PerOpenFileOps>>> {
        match self.type_ {
            InodeType::File => Some(self.open_file(access_mode, status_flags)),
            InodeType::Dir => Some(self.open_directory(access_mode, status_flags)),
            _ => None,
        }
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>> {
        let fs = self.fs_ref()?;
        let request_attr_version = fs.conn().snapshot_attr_version();
        let reply = fs
            .conn()
            .do_fuse_op(self.nodeid(), LookupOperation::new(name))?;
        Ok(fs.lookup_inode_from_cache(reply, request_attr_version)?)
    }

    fn create(&self, name: &str, type_: InodeType, mode: InodeMode) -> Result<Arc<dyn Inode>> {
        let fs = self.fs_ref()?;
        let parent_nodeid = self.nodeid();
        if type_ == InodeType::SymLink {
            return Ok(FuseInode::new_pending_symlink(parent_nodeid, name, mode, &fs));
        }

        let create_reply = match type_ {
            InodeType::File => {
                let raw_mode = InodeType::File as u32 | u32::from(mode.bits());
                if !fs.conn().no_create() {
                    let create_flags =
                        AccessMode::O_WRONLY as u32 | CreationFlags::O_CREAT.bits();
                    match fs.conn().do_fuse_op(
                        parent_nodeid,
                        CreateOperation::new(CreateReq::new(create_flags, raw_mode), name),
                    ) {
                        Ok((entry, open_reply)) => {
                            let _ = fs.conn().release(
                                entry.nodeid(),
                                open_reply.fh(),
                                create_flags,
                                ReleaseOptions::new(ReleaseKind::File, ReleaseFlags::empty()),
                            );
                            entry
                        }
                        Err(FuseError::RemoteError(code)) if code == -(Errno::ENOSYS as i32) => {
                            fs.conn().set_no_create();
                            fs.conn().do_fuse_op(
                                parent_nodeid,
                                MknodOperation::new(MknodReq::new(raw_mode, 0), name),
                            )?
                        }
                        Err(err) => return Err(Error::from(err)),
                    }
                } else {
                    fs.conn().do_fuse_op(
                        parent_nodeid,
                        MknodOperation::new(MknodReq::new(raw_mode, 0), name),
                    )?
                }
            }
            InodeType::Dir => fs.conn().do_fuse_op(
                parent_nodeid,
                MkdirOperation::new(
                    MkdirReq::new(InodeType::Dir as u32 | u32::from(mode.bits())),
                    name,
                ),
            )?,
            InodeType::Socket | InodeType::NamedPipe => fs.conn().do_fuse_op(
                parent_nodeid,
                MknodOperation::new(MknodReq::new(type_ as u32 | u32::from(mode.bits()), 0), name),
            )?,
            _ => return_errno_with_message!(Errno::EOPNOTSUPP, "unsupported FUSE create type"),
        };

        self.expire_attr_cache();
        let child = FuseInode::new_from_entry_reply(create_reply, &fs);
        fs.insert_inode_to_cache(&child);
        Ok(child)
    }

    fn mknod(&self, name: &str, mode: InodeMode, type_: MknodType) -> Result<Arc<dyn Inode>> {
        let fs = self.fs_ref()?;
        let (inode_type, rdev) = match type_ {
            MknodType::NamedPipe => (InodeType::NamedPipe, 0u32),
            MknodType::CharDevice(dev) => (InodeType::CharDevice, dev as u32),
            MknodType::BlockDevice(dev) => (InodeType::BlockDevice, dev as u32),
        };
        let raw_mode = inode_type as u32 | u32::from(mode.bits());
        let reply = fs.conn().do_fuse_op(
            self.nodeid(),
            MknodOperation::new(MknodReq::new(raw_mode, rdev), name),
        )?;
        self.expire_attr_cache();
        let child = FuseInode::new_from_entry_reply(reply, &fs);
        fs.insert_inode_to_cache(&child);
        Ok(child)
    }

    fn link(&self, old: &Arc<dyn Inode>, name: &str) -> Result<()> {
        let old = old
            .downcast_ref::<FuseInode>()
            .ok_or_else(|| Error::with_message(Errno::EXDEV, "not same FUSE fs"))?;
        let fs = self.fs_ref()?;
        let request_attr_version = fs.conn().snapshot_attr_version();
        let reply = fs.conn().do_fuse_op(
            self.nodeid(),
            LinkOperation::new(LinkReq::new(old.nodeid()), name),
        )?;
        old.lookup_count.acquire();
        old.commit_attr_reply(
            FuseAttrReply::from(&reply),
            request_attr_version,
            StaleAttrAction::MergeLink,
        )?;
        self.expire_attr_cache();
        Ok(())
    }

    fn unlink(&self, name: &str) -> Result<()> {
        let fs = self.fs_ref()?;
        fs.conn()
            .do_fuse_op(self.nodeid(), UnlinkOperation::new(name))?;
        self.expire_attr_cache();
        Ok(())
    }

    fn rmdir(&self, name: &str) -> Result<()> {
        let fs = self.fs_ref()?;
        fs.conn()
            .do_fuse_op(self.nodeid(), RmdirOperation::new(name))?;
        self.expire_attr_cache();
        Ok(())
    }

    fn rename(
        &self,
        old_name: &str,
        target: &Arc<dyn Inode>,
        new_name: &str,
        mode: RenameMode,
    ) -> Result<()> {
        if mode == RenameMode::Exchange {
            return_errno_with_message!(Errno::EINVAL, "RENAME_EXCHANGE not supported on FUSE");
        }
        let target = target
            .downcast_ref::<FuseInode>()
            .ok_or_else(|| Error::with_message(Errno::EXDEV, "not same FUSE fs"))?;
        let fs = self.fs_ref()?;
        fs.conn().do_fuse_op(
            self.nodeid(),
            RenameOperation::new(RenameReq::new(target.nodeid()), old_name, new_name),
        )?;
        self.expire_attr_cache();
        if self.nodeid() != target.nodeid() {
            target.expire_attr_cache();
        }
        Ok(())
    }

    fn read_link(&self) -> Result<SymbolicLink> {
        if self.type_ != InodeType::SymLink {
            return_errno_with_message!(Errno::EINVAL, "read_link on non-symlink");
        }
        let fs = self.fs_ref()?;
        let target = fs.conn().readlink(self.nodeid())?;
        Ok(SymbolicLink::Plain(target))
    }

    fn write_link(&self, target: &str) -> Result<()> {
        if self.type_ != InodeType::SymLink {
            return_errno_with_message!(Errno::EINVAL, "write_link on non-symlink");
        }
        let pending = self
            .pending_symlink
            .lock()
            .take()
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "FUSE symlink already written"))?;
        let fs = self.fs_ref()?;
        let entry = fs
            .conn()
            .symlink(pending.parent_nodeid, &pending.name, target)?;
        self.nodeid
            .store(entry.nodeid().as_u64(), Ordering::Release);
        self.generation
            .store(entry.generation().as_u64(), Ordering::Release);
        self.lookup_count.acquire();
        {
            let mut inner = self.inner.write();
            inner.metadata = metadata_from_attr(entry.attr(), fs.container_device_id());
            inner.attr_valid_until = valid_until(entry.attr_valid(), entry.attr_valid_nsec());
            inner.attr_version = fs.conn().bump_attr_version();
            self.set_size(inner.metadata.size);
        }
        *self.entry_valid_until.lock() = valid_until(entry.entry_valid(), entry.entry_valid_nsec());
        if let Some(this) = self.weak_self.upgrade() {
            fs.insert_inode_to_cache(&this);
        }
        Ok(())
    }

    fn sync_all(&self) -> Result<()> {
        self.sync_data()?;
        if self.type_ == InodeType::File
            && let Ok(fs) = self.fs_ref()
        {
            let fh = self
                .open_handles
                .find_writable_handle()
                .or_else(|| self.open_handles.find_readable_handle())
                .map_or(FuseFileHandle::new(0), |h| h.fh);
            fs.conn().fsync(self.nodeid(), fh, false)?;
        }
        Ok(())
    }

    fn sync_data(&self) -> Result<()> {
        let inner = self.inner.write();
        if let Some(page_cache) = &inner.page_cache {
            let cached_size = page_cache.size();
            if cached_size > 0 {
                page_cache.flush_range(0..cached_size)?;
            }
        }
        Ok(())
    }

    fn get_xattr(&self, name: XattrName, value_writer: &mut VmWriter) -> Result<usize> {
        let fs = self.fs_ref()?;
        let avail = value_writer.avail().min(XATTR_VALUE_MAX_LEN);
        match fs
            .conn()
            .get_or_list_xattr(self.nodeid(), Some(name.full_name()), avail as u32)?
        {
            XattrReply::Size(sz) => Ok(sz),
            XattrReply::Data(data) => {
                let mut reader = VmReader::from(data.as_slice());
                value_writer.write_fallible(&mut reader)?;
                Ok(data.len())
            }
        }
    }

    fn list_xattr(&self, namespace: XattrNamespace, list_writer: &mut VmWriter) -> Result<usize> {
        let fs = self.fs_ref()?;
        let avail = list_writer.avail().min(XATTR_LIST_MAX_LEN);
        match fs
            .conn()
            .get_or_list_xattr(self.nodeid(), None, avail as u32)?
        {
            XattrReply::Size(sz) => Ok(sz),
            XattrReply::Data(data) => {
                if namespace == XattrNamespace::Trusted {
                    let mut reader = VmReader::from(data.as_slice());
                    list_writer.write_fallible(&mut reader)?;
                    return Ok(data.len());
                }
                let mut filtered = Vec::with_capacity(data.len());
                for item in data.split(|&b| b == 0) {
                    if item.is_empty() {
                        continue;
                    }
                    if let Ok(s) = core::str::from_utf8(item)
                        && XattrNamespace::try_from_full_name(s) != Some(XattrNamespace::Trusted)
                    {
                        filtered.extend_from_slice(item);
                        filtered.push(0);
                    }
                }
                let mut reader = VmReader::from(filtered.as_slice());
                list_writer.write_fallible(&mut reader)?;
                Ok(filtered.len())
            }
        }
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.fs.upgrade().expect("FuseInode outlived FuseFs")
    }

    fn revalidation_policy(&self) -> RevalidationPolicy {
        match self.type_ {
            InodeType::Dir => {
                RevalidationPolicy::REVALIDATE_EXISTS | RevalidationPolicy::REVALIDATE_ABSENT
            }
            _ => RevalidationPolicy::empty(),
        }
    }

    fn revalidate_exists(&self, name: &str, child: &dyn Inode) -> bool {
        let Some(child) = child.downcast_ref::<FuseInode>() else {
            return false;
        };
        child.revalidate_lookup(self.nodeid(), name).is_ok()
    }

    fn revalidate_absent(&self, _name: &str) -> bool {
        false
    }

    fn extension(&self) -> &Extension {
        &self.extension
    }
}

impl FileOps for FuseInode {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        if self.type_ != InodeType::File {
            return_errno_with_message!(Errno::EISDIR, "read on non-file FUSE inode");
        }
        let handle = self.open_transient_handle(AccessMode::O_RDONLY)?;
        let flags = AccessMode::O_RDONLY as u32 | status_flags.bits();
        self.direct_read_at(offset, writer, handle.fh, flags)
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        return_errno_with_message!(Errno::EOPNOTSUPP, "FUSE inode write requires open file")
    }

    fn readdir_at(&self, offset: usize, visitor: &mut dyn DirentVisitor) -> Result<usize> {
        let (fh, open_flags, send_release) = self.do_opendir_rpc(0)?;
        let dir_handle = FuseOpenHandle::new(
            fh,
            self.nodeid(),
            AccessMode::O_RDONLY,
            StatusFlags::empty(),
            open_flags,
            send_release,
            self.fs.clone(),
            ReleaseOptions::new(ReleaseKind::Directory, ReleaseFlags::empty()),
        );
        self.readdir(dir_handle.fh, offset, dir_handle.file_flags(), visitor)
    }
}

impl Drop for FuseInode {
    fn drop(&mut self) {
        if let Some(fs) = self.fs.upgrade() {
            fs.remove_inode_from_cache(self);
        }
        let nodeid = self.nodeid();
        let nlookup = self.lookup_count.drain();
        if nodeid != FUSE_ROOT_ID && nodeid.as_u64() != 0 && nlookup > 0 {
            let fs = self.fs.clone();
            work_queue::submit_work_func(
                move || {
                    if let Some(fs) = fs.upgrade() {
                        let _ = fs.conn().forget(nodeid, nlookup);
                    }
                },
                WorkPriority::Normal,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Per-open handles (`FuseOpenHandle`, `FuseFile`, `FuseDir`)
// ---------------------------------------------------------------------------

struct FuseOpenHandle {
    fh: FuseFileHandle,
    nodeid: FuseNodeId,
    access_mode: AccessMode,
    status_flags: StatusFlags,
    open_flags: FuseOpenFlags,
    send_release: bool,
    fs: Weak<FuseFs>,
    release_options: ReleaseOptions,
}

impl FuseOpenHandle {
    #[expect(clippy::too_many_arguments)]
    fn new(
        fh: FuseFileHandle,
        nodeid: FuseNodeId,
        access_mode: AccessMode,
        status_flags: StatusFlags,
        open_flags: FuseOpenFlags,
        send_release: bool,
        fs: Weak<FuseFs>,
        release_options: ReleaseOptions,
    ) -> Arc<Self> {
        Arc::new(Self {
            fh,
            nodeid,
            access_mode,
            status_flags,
            open_flags,
            send_release,
            fs,
            release_options,
        })
    }

    fn file_flags(&self) -> u32 {
        self.access_mode as u32 | self.status_flags.bits()
    }
}

impl Drop for FuseOpenHandle {
    fn drop(&mut self) {
        if !self.send_release {
            return;
        }
        let fs = self.fs.clone();
        let nodeid = self.nodeid;
        let fh = self.fh;
        let flags = self.file_flags();
        let release_options = self.release_options;
        work_queue::submit_work_func(
            move || {
                if let Some(fs) = fs.upgrade() {
                    let _ = fs.conn().release(nodeid, fh, flags, release_options);
                }
            },
            WorkPriority::Normal,
        );
    }
}

struct OpenHandles {
    handles: Mutex<Vec<Weak<FuseOpenHandle>>>,
}

impl OpenHandles {
    fn new() -> Self {
        Self {
            handles: Mutex::new(Vec::new()),
        }
    }

    fn insert(&self, handle: &Arc<FuseOpenHandle>) {
        let mut handles = self.handles.lock();
        handles.retain(|h| h.strong_count() > 0);
        handles.push(Arc::downgrade(handle));
    }

    fn find_readable_handle(&self) -> Option<Arc<FuseOpenHandle>> {
        self.find_where(AccessMode::is_readable)
    }

    fn find_writable_handle(&self) -> Option<Arc<FuseOpenHandle>> {
        self.find_where(AccessMode::is_writable)
    }

    fn find_where(&self, pred: impl Fn(&AccessMode) -> bool) -> Option<Arc<FuseOpenHandle>> {
        let mut handles = self.handles.lock();
        let mut found = None;
        handles.retain(|weak| {
            let Some(h) = weak.upgrade() else {
                return false;
            };
            if pred(&h.access_mode) {
                found = Some(h);
            }
            true
        });
        found
    }
}

struct FuseFile {
    inode: Arc<FuseInode>,
    open_handle: Arc<FuseOpenHandle>,
    use_cache: bool,
}

impl Drop for FuseFile {
    fn drop(&mut self) {
        let inode = self.inode.clone();
        let open_handle = self.open_handle.clone();
        let use_cache = self.use_cache;
        work_queue::submit_work_func(
            move || {
                if use_cache {
                    let _ = inode.invalidate_whole_page_cache();
                }
                if open_handle.send_release
                    && let Ok(fs) = inode.fs_ref()
                {
                    let _ = fs.conn().flush(inode.nodeid(), open_handle.fh);
                }
                let _ = &open_handle;
            },
            WorkPriority::Normal,
        );
    }
}

impl Pollable for FuseFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for FuseFile {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        let flags = self.open_handle.access_mode as u32 | status_flags.bits();
        if self.use_cache && !status_flags.contains(StatusFlags::O_DIRECT) {
            self.inode
                .cached_read_at(offset, writer, self.open_handle.fh, flags)
        } else {
            self.inode
                .direct_read_at(offset, writer, self.open_handle.fh, flags)
        }
    }

    fn write_at(
        &self,
        offset: usize,
        reader: &mut VmReader,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        let flags = self.open_handle.access_mode as u32 | status_flags.bits();
        let target_offset = if status_flags.contains(StatusFlags::O_APPEND) {
            let _ = self.inode.revalidate_attr(Some(self.open_handle.fh));
            None
        } else {
            Some(offset)
        };
        self.inode
            .direct_write_at(target_offset, reader, self.open_handle.fh, flags)
    }
}

impl PerOpenFileOps for FuseFile {
    fn check_seekable(&self) -> Result<()> {
        if self
            .open_handle
            .open_flags
            .intersects(FuseOpenFlags::FOPEN_STREAM | FuseOpenFlags::FOPEN_NONSEEKABLE)
        {
            return_errno_with_message!(Errno::ESPIPE, "FUSE file is not seekable");
        }
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }

    fn seek_end(&self) -> Result<Option<usize>> {
        self.inode.revalidate_attr(Some(self.open_handle.fh))?;
        Ok(Some(self.inode.size_val()))
    }
}

struct FuseDir {
    inode: Arc<FuseInode>,
    open_handle: Arc<FuseOpenHandle>,
}

impl Pollable for FuseDir {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for FuseDir {
    fn read_at(
        &self,
        _offset: usize,
        _writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        return_errno_with_message!(Errno::EISDIR, "the FUSE inode is a directory")
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        return_errno_with_message!(Errno::EISDIR, "the FUSE inode is a directory")
    }

    fn readdir_at(&self, offset: usize, visitor: &mut dyn DirentVisitor) -> Result<usize> {
        self.inode.readdir(
            self.open_handle.fh,
            offset,
            self.open_handle.file_flags(),
            visitor,
        )
    }
}

impl PerOpenFileOps for FuseDir {
    fn check_seekable(&self) -> Result<()> {
        if self
            .open_handle
            .open_flags
            .intersects(FuseOpenFlags::FOPEN_STREAM | FuseOpenFlags::FOPEN_NONSEEKABLE)
        {
            return_errno_with_message!(Errno::ESPIPE, "FUSE directory is not seekable");
        }
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

fn metadata_from_attr(attr: Attr, container_dev_id: DeviceId) -> Metadata {
    Metadata {
        ino: attr.ino(),
        size: attr.size() as usize,
        optimal_block_size: (attr.blksize() as usize).max(512),
        nr_sectors_allocated: attr.blocks() as usize,
        last_access_at: Duration::new(attr.atime(), attr.atimensec()),
        last_modify_at: Duration::new(attr.mtime(), attr.mtimensec()),
        last_meta_change_at: Duration::new(attr.ctime(), attr.ctimensec()),
        type_: InodeType::from_raw_mode(attr.mode() as u16).unwrap_or(InodeType::Unknown),
        mode: InodeMode::from_bits_truncate(attr.mode() as u16),
        nr_hard_links: attr.nlink() as usize,
        uid: Uid::new(attr.uid()),
        gid: Gid::new(attr.gid()),
        container_dev_id,
        self_dev_id: if attr.rdev() == 0 {
            None
        } else {
            DeviceId::from_encoded_u64(attr.rdev() as u64)
        },
        birth_at: None,
    }
}

fn merge_setattr_fields(dst: &mut Metadata, src: Metadata, valid: SetattrValid) {
    if valid.contains(SetattrValid::FATTR_MODE) {
        dst.type_ = src.type_;
        dst.mode = src.mode;
    }
    if valid.contains(SetattrValid::FATTR_UID) {
        dst.uid = src.uid;
    }
    if valid.contains(SetattrValid::FATTR_GID) {
        dst.gid = src.gid;
    }
    if valid.contains(SetattrValid::FATTR_SIZE) {
        dst.size = src.size;
        dst.nr_sectors_allocated = src.nr_sectors_allocated;
    }
    if valid.intersects(SetattrValid::FATTR_ATIME | SetattrValid::FATTR_ATIME_NOW) {
        dst.last_access_at = src.last_access_at;
    }
    if valid.intersects(SetattrValid::FATTR_MTIME | SetattrValid::FATTR_MTIME_NOW) {
        dst.last_modify_at = src.last_modify_at;
    }
    dst.last_meta_change_at = src.last_meta_change_at;
}

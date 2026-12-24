// SPDX-License-Identifier: MPL-2.0

//! FUSE inode identities and directory mutations.

use core::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use aster_fuse::{
    Attr, CreateOperation, CreateReq, EntryReply, FUSE_ROOT_ID, ForgetOperation, ForgetReq,
    FuseFileHandle, FuseNodeId, FuseOperation, GetattrFlags, GetattrOperation, GetattrReq,
    LookupOperation, MkdirOperation, MkdirReq, MknodOperation, MknodReq, ReadlinkOperation,
    RenameOperation, RenameReq, RmdirOperation, SetattrOperation, SetattrReq, SetattrValid,
    SymlinkOperation, UnlinkOperation,
};

use super::{FuseFs, handle::Handle};
use crate::{
    fs::{
        file::{AccessMode, InodeMode, InodeType, PerOpenFileOps, StatusFlags},
        vfs::{
            file_system::FileSystem,
            inode::{
                Extension, FileOps, Inode, Metadata, RenameMode, RevalidationPolicy, SymbolicLink,
            },
            path::Dentry,
        },
    },
    prelude::*,
    process::{Gid, Uid},
};

pub(super) struct Node {
    this: Weak<Self>,
    mount: Weak<FuseFs>,
    pub(super) id: FuseNodeId,
    kind: InodeType,
    cached: SpinLock<Metadata>,
    lookups: AtomicU64,
    extension: Extension,
}

impl Node {
    pub(super) fn new(mount: Weak<FuseFs>, id: FuseNodeId, metadata: Metadata) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            mount,
            id,
            kind: metadata.type_,
            cached: SpinLock::new(metadata),
            lookups: AtomicU64::new(1),
            extension: Extension::new(),
        })
    }

    pub(super) fn checked_mount(&self) -> Result<Arc<FuseFs>> {
        let fs = self.mount.upgrade().ok_or_else(|| errno!(ENOTCONN))?;
        fs.check_owner()?;
        Ok(fs)
    }

    pub(super) fn call<O: FuseOperation>(&self, op: O) -> Result<O::Output> {
        self.checked_mount()?.connection.call(self.id, op)
    }

    fn child(&self, entry: EntryReply) -> Result<Arc<dyn Inode>> {
        let fs = self.checked_mount()?;
        let id = entry.nodeid();
        if id.as_u64() == 0 {
            return Err(errno!(ENOENT));
        }
        if id == FUSE_ROOT_ID || id == self.id {
            return Err(errno!(EIO));
        }
        let attr = decode(&fs, id, entry.attr())?;
        let mut nodes = fs.nodes.lock();
        if let Some(existing) = nodes.get(&id.as_u64()).and_then(Weak::upgrade) {
            drop(nodes);
            if existing.kind != attr.type_ {
                return Err(errno!(EIO));
            }
            existing.lookups.fetch_add(1, Ordering::Relaxed);
            *existing.cached.lock() = attr;
            return Ok(existing);
        }
        let node = Self::new(self.mount.clone(), id, attr);
        nodes.insert(id.as_u64(), node.this.clone());
        Ok(node)
    }

    fn update(&self, attr: Attr) -> Result<Metadata> {
        let fs = self.checked_mount()?;
        let new = decode(&fs, self.id, attr)?;
        if new.type_ != self.kind {
            return Err(errno!(EIO));
        }
        *self.cached.lock() = new;
        Ok(new)
    }

    fn setattr(&self, req: SetattrReq) -> Result<()> {
        let attr = self.call(SetattrOperation::new(req))?.attr();
        self.update(attr)?;
        Ok(())
    }
}

fn decode(fs: &FuseFs, id: FuseNodeId, attr: Attr) -> Result<Metadata> {
    let kind = InodeType::from_raw_mode(attr.mode() as u16)?;
    if !matches!(kind, InodeType::Dir | InodeType::File | InodeType::SymLink)
        || attr.size() > i64::MAX as u64
        || [attr.atimensec(), attr.mtimensec(), attr.ctimensec()]
            .iter()
            .any(|n| *n >= 1_000_000_000)
    {
        return Err(errno!(EIO, "invalid FUSE attributes"));
    }
    let timestamp = |s: u64, n| Duration::new(if s > i64::MAX as u64 { 0 } else { s }, n);
    // A userspace server must never manufacture a privileged executable
    // or a device inode. Only ordinary permission bits are exposed.
    Ok(Metadata {
        ino: id.as_u64(),
        size: attr.size() as usize,
        type_: kind,
        mode: InodeMode::from_bits_truncate(attr.mode() as u16 & 0o1777),
        uid: Uid::new(attr.uid()),
        gid: Gid::new(attr.gid()),
        nr_hard_links: attr.nlink() as usize,
        nr_sectors_allocated: attr.blocks() as usize,
        optimal_block_size: PAGE_SIZE,
        container_dev_id: fs.sb.container_dev_id,
        self_dev_id: None,
        last_access_at: timestamp(attr.atime(), attr.atimensec()),
        last_modify_at: timestamp(attr.mtime(), attr.mtimensec()),
        last_meta_change_at: timestamp(attr.ctime(), attr.ctimensec()),
        birth_at: None,
    })
}

impl Drop for Node {
    fn drop(&mut self) {
        if self.id == FUSE_ROOT_ID {
            return;
        }
        if let Some(fs) = self.mount.upgrade() {
            let mut nodes = fs.nodes.lock();
            if nodes
                .get(&self.id.as_u64())
                .is_some_and(|node| node.ptr_eq(&self.this))
            {
                nodes.remove(&self.id.as_u64());
            }
            drop(nodes);
            fs.connection.send(
                self.id,
                ForgetOperation::new(ForgetReq::new(*self.lookups.get_mut())),
            );
        }
    }
}

impl Inode for Node {
    fn ino(&self) -> u64 {
        self.id.as_u64()
    }
    fn type_(&self) -> InodeType {
        self.kind
    }
    fn size(&self) -> usize {
        self.cached.lock().size
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        self.mount.upgrade().unwrap()
    }
    fn extension(&self) -> &Extension {
        &self.extension
    }

    fn metadata(&self) -> Result<Metadata> {
        let op = GetattrOperation::new(GetattrReq::new(
            GetattrFlags::empty(),
            FuseFileHandle::new(0),
        ));
        self.update(self.call(op)?.attr())
    }

    fn mode(&self) -> Result<InodeMode> {
        Ok(self.metadata()?.mode)
    }
    fn owner(&self) -> Result<Uid> {
        Ok(self.metadata()?.uid)
    }
    fn group(&self) -> Result<Gid> {
        Ok(self.metadata()?.gid)
    }
    fn atime(&self) -> Duration {
        self.cached.lock().last_access_at
    }
    fn mtime(&self) -> Duration {
        self.cached.lock().last_modify_at
    }
    fn ctime(&self) -> Duration {
        self.cached.lock().last_meta_change_at
    }
    fn set_atime(&self, _: &Dentry, t: Duration) {
        let _ = self.setattr(
            SetattrReq::new(SetattrValid::FATTR_ATIME).set_atime(t.as_secs(), t.subsec_nanos()),
        );
    }
    fn set_mtime(&self, _: &Dentry, t: Duration) {
        let _ = self.setattr(
            SetattrReq::new(SetattrValid::FATTR_MTIME).set_mtime(t.as_secs(), t.subsec_nanos()),
        );
    }
    fn set_ctime(&self, _: &Dentry, _: Duration) {
        // The daemon owns ctime.
    }
    fn set_mode(&self, _: &Dentry, mode: InodeMode) -> Result<()> {
        self.setattr(
            SetattrReq::new(SetattrValid::FATTR_MODE)
                .set_mode(self.kind as u32 | u32::from(mode.bits())),
        )
    }
    fn set_owner(&self, _: &Dentry, uid: Uid) -> Result<()> {
        self.setattr(SetattrReq::new(SetattrValid::FATTR_UID).set_uid(uid.into()))
    }
    fn set_group(&self, _: &Dentry, gid: Gid) -> Result<()> {
        self.setattr(SetattrReq::new(SetattrValid::FATTR_GID).set_gid(gid.into()))
    }
    fn resize(&self, _: &Dentry, size: usize) -> Result<()> {
        if self.kind != InodeType::File {
            return Err(errno!(EISDIR));
        }
        self.setattr(SetattrReq::new(SetattrValid::FATTR_SIZE).set_size(size as u64))
    }
    fn open(
        &self,
        _: &Dentry,
        access: AccessMode,
        status: StatusFlags,
    ) -> Option<Result<Box<dyn PerOpenFileOps>>> {
        Some(Handle::open(
            self.this.upgrade().unwrap(),
            access,
            status,
            false,
        ))
    }

    fn supports_atomic_truncate(&self) -> bool {
        self.mount
            .upgrade()
            .is_some_and(|fs| fs.connection.atomic_truncate())
    }

    fn open_truncated(
        &self,
        access: AccessMode,
        status: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        Handle::open(self.this.upgrade().unwrap(), access, status, true)
    }
    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>> {
        self.child(self.call(LookupOperation::new(name))?)
    }
    fn create(
        &self,
        _: &Dentry,
        name: &str,
        kind: InodeType,
        mode: InodeMode,
    ) -> Result<Arc<dyn Inode>> {
        let bits = kind as u32 | u32::from(mode.bits());
        match kind {
            InodeType::Dir => {
                self.child(self.call(MkdirOperation::new(MkdirReq::new(bits), name))?)
            }
            InodeType::File => {
                let flags = AccessMode::O_WRONLY as u32 | 0o100 | 0o200;
                match self.call(CreateOperation::new(CreateReq::new(flags, bits), name)) {
                    Ok((entry, open)) => {
                        // VFS calls create and open separately.
                        let fs = self.checked_mount()?;
                        Handle::release(&fs, entry.nodeid(), false, open.fh(), flags);
                        self.child(entry)
                    }
                    Err(err) if err.error() == Errno::ENOSYS => {
                        self.child(self.call(MknodOperation::new(MknodReq::new(bits, 0), name))?)
                    }
                    Err(err) => Err(err),
                }
            }
            _ => Err(errno!(EOPNOTSUPP)),
        }
    }
    fn create_symlink(
        &self,
        _: &Dentry,
        name: &str,
        target: &str,
        _: InodeMode,
    ) -> Result<Arc<dyn Inode>> {
        self.child(self.call(SymlinkOperation::new(name, target))?)
    }
    fn read_link(&self) -> Result<SymbolicLink> {
        if self.kind != InodeType::SymLink {
            return Err(errno!(EINVAL));
        }
        Ok(SymbolicLink::Plain(self.call(ReadlinkOperation)?))
    }
    fn unlink(&self, child: &Dentry) -> Result<()> {
        self.call(UnlinkOperation::new(&child.name()))
    }
    fn rmdir(&self, child: &Dentry) -> Result<()> {
        self.call(RmdirOperation::new(&child.name()))
    }
    fn rename(
        &self,
        old: &Dentry,
        new_dir: &Dentry,
        name: &str,
        _: Option<&Arc<dyn Inode>>,
        mode: RenameMode,
    ) -> Result<()> {
        if mode == RenameMode::Exchange {
            return Err(errno!(EOPNOTSUPP));
        }
        let dest = new_dir
            .inode()
            .downcast_ref::<Self>()
            .ok_or_else(|| errno!(EXDEV))?;
        if !self.mount.ptr_eq(&dest.mount) {
            return Err(errno!(EXDEV));
        }
        self.call(RenameOperation::new(
            RenameReq::new(dest.id),
            &old.name(),
            name,
        ))
    }
    fn revalidation_policy(&self) -> RevalidationPolicy {
        RevalidationPolicy::REVALIDATE_EXISTS | RevalidationPolicy::REVALIDATE_ABSENT
    }
    fn revalidate_exists(&self, name: &str, child: &dyn Inode) -> bool {
        self.lookup(name)
            .is_ok_and(|fresh| fresh.ino() == child.ino())
    }
    fn revalidate_absent(&self, _: &str) -> bool {
        false
    }
}

impl FileOps for Node {
    fn read_at(&self, _: usize, _: &mut VmWriter, _: StatusFlags) -> Result<usize> {
        Err(errno!(EBADF))
    }
    fn write_at(&self, _: usize, _: &mut VmReader, _: StatusFlags) -> Result<usize> {
        Err(errno!(EBADF))
    }
}

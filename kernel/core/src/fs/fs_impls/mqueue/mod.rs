// SPDX-License-Identifier: MPL-2.0

//! POSIX message queue virtual filesystem (`mqueue`), normally mounted at `/dev/mqueue`.
//!
//! Reference: <https://man7.org/linux/man-pages/man7/mq_overview.7.html>

use core::time::Duration;

use aster_util::printer::VmPrinter;
use device_id::DeviceId;
use ostd::task::Task;

use crate::{
    fs::{
        file::{InodeMode, InodeType, StatusFlags},
        pseudofs::AnonDeviceId,
        utils::{DirentVisitor, NAME_MAX},
        vfs::{
            file_system::{FileSystem, FsEventSubscriberStats, SuperBlock},
            inode::{
                Extension, FileOps, Inode, Metadata, MknodType, RenameMode, RevalidationPolicy,
            },
            path::Dentry,
            registry::{FsCreationCtx, FsProperties, FsType},
        },
    },
    ipc::{IpcNamespace, posix_queue::Queue},
    prelude::*,
    process::{Gid, Uid},
    time::clocks::RealTimeCoarseClock,
};

const MQUEUE_MAGIC: u64 = 0x1980_0202;
const BLOCK_SIZE: usize = 1024;
const ROOT_INO: u64 = 1;

struct MqueueFs {
    _anon_device_id: AnonDeviceId,
    ipc_ns: Arc<IpcNamespace>,
    sb: SuperBlock,
    root: Arc<RootInode>,
    fs_event_subscriber_stats: FsEventSubscriberStats,
    this: Weak<Self>,
}

impl MqueueFs {
    fn new() -> Arc<Self> {
        let anon_device_id =
            AnonDeviceId::acquire().expect("no device ID is available for mqueuefs");
        let sb = SuperBlock::new(MQUEUE_MAGIC, BLOCK_SIZE, NAME_MAX, anon_device_id.id());
        let ipc_ns = Task::current()
            .and_then(|task| {
                task.as_thread_local()
                    .map(|tl| tl.borrow_ns_proxy().ipc_ns().clone())
            })
            .unwrap_or_else(|| IpcNamespace::get_init_singleton().clone());
        Arc::new_cyclic(|weak_fs| Self {
            _anon_device_id: anon_device_id,
            ipc_ns,
            sb: sb.clone(),
            root: RootInode::new(weak_fs.clone(), &sb),
            fs_event_subscriber_stats: FsEventSubscriberStats::new(),
            this: weak_fs.clone(),
        })
    }
}

impl FileSystem for MqueueFs {
    fn name(&self) -> &'static str {
        "mqueue"
    }

    fn max_name_len(&self) -> usize {
        NAME_MAX
    }

    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn Inode> {
        self.root.clone()
    }

    fn sb(&self) -> SuperBlock {
        self.sb.clone()
    }

    fn fs_event_subscriber_stats(&self) -> &FsEventSubscriberStats {
        &self.fs_event_subscriber_stats
    }
}

struct MqueueFsType;

impl FsType for MqueueFsType {
    type Key = ();

    fn name(&self) -> &'static str {
        "mqueue"
    }

    fn properties(&self) -> FsProperties {
        FsProperties::empty()
    }

    fn create(&self, _fs_creation_ctx: &mut FsCreationCtx) -> Result<Arc<dyn FileSystem>> {
        Ok(MqueueFs::new())
    }

    fn sysnode(&self) -> Option<Arc<dyn aster_systree::SysNode>> {
        None
    }
}

pub(super) fn init() {
    crate::fs::vfs::registry::register(&MqueueFsType).unwrap();
}

struct RootInode {
    metadata: RwLock<Metadata>,
    extension: Extension,
    fs: Weak<MqueueFs>,
}

impl RootInode {
    fn new(fs: Weak<MqueueFs>, sb: &SuperBlock) -> Arc<Self> {
        let meta = Metadata::new_dir(
            ROOT_INO,
            InodeMode::from_bits_truncate(0o1777),
            BLOCK_SIZE,
            sb.container_dev_id,
        );
        Arc::new(Self {
            metadata: RwLock::new(meta),
            extension: Extension::new(),
            fs,
        })
    }

    fn mqueue_fs(&self) -> Arc<MqueueFs> {
        self.fs.upgrade().unwrap()
    }
}

impl FileOps for RootInode {
    fn read_at(
        &self,
        _offset: usize,
        _writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(Errno::EISDIR.into())
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(Errno::EISDIR.into())
    }

    fn readdir_at(&self, offset: usize, visitor: &mut dyn DirentVisitor) -> Result<usize> {
        let mqueue_fs = self.mqueue_fs();
        let entries = mqueue_fs.ipc_ns.posix_queues().entries();
        let try_readdir = |offset: &mut usize, visitor: &mut dyn DirentVisitor| -> Result<()> {
            if *offset == 0 {
                visitor.visit(".", self.ino(), InodeType::Dir, 0)?;
                *offset += 1;
            }
            if *offset == 1 {
                visitor.visit("..", self.ino(), InodeType::Dir, 1)?;
                *offset += 1;
            }
            let start = *offset;
            for (idx, (name, queue)) in entries
                .iter()
                .enumerate()
                .map(|(i, item)| (i + 2, item))
                .skip_while(|(idx, _)| *idx < start)
            {
                visitor.visit(name.as_str(), queue.ino(), InodeType::File, idx)?;
                *offset = idx + 1;
            }
            Ok(())
        };

        let mut iterate_offset = offset;
        match try_readdir(&mut iterate_offset, visitor) {
            Err(e) if offset == iterate_offset => Err(e),
            _ => Ok(iterate_offset - offset),
        }
    }
}

impl Inode for RootInode {
    fn size(&self) -> usize {
        self.metadata.read().size
    }

    fn resize(&self, _self_dentry: &Dentry, _new_size: usize) -> Result<()> {
        Err(Errno::EISDIR.into())
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(*self.metadata.read())
    }

    fn extension(&self) -> &Extension {
        &self.extension
    }

    fn ino(&self) -> u64 {
        ROOT_INO
    }

    fn type_(&self) -> InodeType {
        InodeType::Dir
    }

    fn mode(&self) -> Result<InodeMode> {
        Ok(self.metadata.read().mode)
    }

    fn set_mode(&self, _self_dentry: &Dentry, mode: InodeMode) -> Result<()> {
        self.metadata.write().mode = mode;
        Ok(())
    }

    fn owner(&self) -> Result<Uid> {
        Ok(self.metadata.read().uid)
    }

    fn set_owner(&self, _self_dentry: &Dentry, uid: Uid) -> Result<()> {
        self.metadata.write().uid = uid;
        Ok(())
    }

    fn group(&self) -> Result<Gid> {
        Ok(self.metadata.read().gid)
    }

    fn set_group(&self, _self_dentry: &Dentry, gid: Gid) -> Result<()> {
        self.metadata.write().gid = gid;
        Ok(())
    }

    fn atime(&self) -> Duration {
        self.metadata.read().last_access_at
    }

    fn set_atime(&self, _self_dentry: &Dentry, time: Duration) {
        self.metadata.write().last_access_at = time;
    }

    fn mtime(&self) -> Duration {
        self.metadata.read().last_modify_at
    }

    fn set_mtime(&self, _self_dentry: &Dentry, time: Duration) {
        self.metadata.write().last_modify_at = time;
    }

    fn ctime(&self) -> Duration {
        self.metadata.read().last_meta_change_at
    }

    fn set_ctime(&self, _self_dentry: &Dentry, time: Duration) {
        self.metadata.write().last_meta_change_at = time;
    }

    fn create(
        &self,
        _self_dentry: &Dentry,
        _name: &str,
        _type_: InodeType,
        _mode: InodeMode,
    ) -> Result<Arc<dyn Inode>> {
        Err(Errno::EPERM.into())
    }

    fn mknod(
        &self,
        _self_dentry: &Dentry,
        _name: &str,
        _mode: InodeMode,
        _type_: MknodType,
    ) -> Result<Arc<dyn Inode>> {
        Err(Errno::EPERM.into())
    }

    fn link(&self, _self_dentry: &Dentry, _old_dentry: &Dentry, _name: &str) -> Result<()> {
        Err(Errno::EPERM.into())
    }

    fn unlink(&self, child: &Dentry) -> Result<()> {
        self.mqueue_fs()
            .ipc_ns
            .posix_queues()
            .remove_entry(child.name().as_bytes(), child.inode().ino())
    }

    fn rmdir(&self, _child: &Dentry) -> Result<()> {
        Err(Errno::EPERM.into())
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>> {
        let fs = self.mqueue_fs();
        if name == "." || name == ".." {
            return Ok(fs.root_inode());
        }
        let queue = fs
            .ipc_ns
            .posix_queues()
            .lookup(name.as_bytes())
            .ok_or(Errno::ENOENT)?;
        Ok(QueueInode::new(queue, fs.this.clone(), &fs.sb))
    }

    fn rename(
        &self,
        _old_child: &Dentry,
        _target: &Dentry,
        _new_name: &str,
        _replaced_inode: Option<&Arc<dyn Inode>>,
        _mode: RenameMode,
    ) -> Result<()> {
        Err(Errno::EPERM.into())
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.mqueue_fs()
    }

    fn revalidation_policy(&self) -> RevalidationPolicy {
        RevalidationPolicy::REVALIDATE_EXISTS | RevalidationPolicy::REVALIDATE_ABSENT
    }

    fn revalidate_exists(&self, _name: &str, _child: &dyn Inode) -> bool {
        false
    }

    fn revalidate_absent(&self, _name: &str) -> bool {
        false
    }
}

struct QueueInode {
    queue: Arc<Queue>,
    timestamps: RwLock<(Duration, Duration, Duration)>,
    container_dev_id: DeviceId,
    extension: Extension,
    fs: Weak<MqueueFs>,
}

impl QueueInode {
    fn new(queue: Arc<Queue>, fs: Weak<MqueueFs>, sb: &SuperBlock) -> Arc<Self> {
        let now = RealTimeCoarseClock::get().read_time();
        Arc::new(Self {
            queue,
            timestamps: RwLock::new((now, now, now)),
            container_dev_id: sb.container_dev_id,
            extension: Extension::new(),
            fs,
        })
    }
}

impl FileOps for QueueInode {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        write!(printer, "{}", self.queue.status_line())?;
        Ok(printer.bytes_written())
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(Errno::EINVAL.into())
    }
}

impl Inode for QueueInode {
    fn size(&self) -> usize {
        self.queue.queued_bytes()
    }

    fn resize(&self, _self_dentry: &Dentry, _new_size: usize) -> Result<()> {
        Ok(())
    }

    fn metadata(&self) -> Result<Metadata> {
        let perm = self.queue.perm();
        let (atime, mtime, ctime) = *self.timestamps.read();
        let mut meta = Metadata::new_file(
            self.queue.ino(),
            InodeMode::from_bits_truncate(perm.mode),
            BLOCK_SIZE,
            self.container_dev_id,
        );
        meta.uid = perm.owner;
        meta.gid = perm.group;
        meta.size = self.queue.queued_bytes();
        meta.last_access_at = atime;
        meta.last_modify_at = mtime;
        meta.last_meta_change_at = ctime;
        Ok(meta)
    }

    fn extension(&self) -> &Extension {
        &self.extension
    }

    fn ino(&self) -> u64 {
        self.queue.ino()
    }

    fn type_(&self) -> InodeType {
        InodeType::File
    }

    fn mode(&self) -> Result<InodeMode> {
        Ok(InodeMode::from_bits_truncate(self.queue.perm().mode))
    }

    fn set_mode(&self, _self_dentry: &Dentry, mode: InodeMode) -> Result<()> {
        self.queue.set_mode(mode.bits());
        Ok(())
    }

    fn owner(&self) -> Result<Uid> {
        Ok(self.queue.perm().owner)
    }

    fn set_owner(&self, _self_dentry: &Dentry, uid: Uid) -> Result<()> {
        self.queue.set_owner(uid);
        Ok(())
    }

    fn group(&self) -> Result<Gid> {
        Ok(self.queue.perm().group)
    }

    fn set_group(&self, _self_dentry: &Dentry, gid: Gid) -> Result<()> {
        self.queue.set_group(gid);
        Ok(())
    }

    fn atime(&self) -> Duration {
        self.timestamps.read().0
    }

    fn set_atime(&self, _self_dentry: &Dentry, time: Duration) {
        self.timestamps.write().0 = time;
    }

    fn mtime(&self) -> Duration {
        self.timestamps.read().1
    }

    fn set_mtime(&self, _self_dentry: &Dentry, time: Duration) {
        self.timestamps.write().1 = time;
    }

    fn ctime(&self) -> Duration {
        self.timestamps.read().2
    }

    fn set_ctime(&self, _self_dentry: &Dentry, time: Duration) {
        self.timestamps.write().2 = time;
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.fs.upgrade().unwrap()
    }
}

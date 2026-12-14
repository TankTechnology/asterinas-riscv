// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicU64, Ordering};

use aster_systree::{SysAttr, SysStr};

use super::{
    fs::CgroupFs,
    systree_node::{CgroupSysNode, CgroupSystem, move_process_from_file},
};
use crate::{
    events::IoEvents,
    fs::{
        cgroupfs::CgroupNode,
        file::{AccessMode, InodeMode, InodeType, PerOpenFileOps, StatusFlags},
        utils::{
            NAME_MAX,
            systree_inode::{SysTreeInodeTy, SysTreeNodeKind},
        },
        vfs::{
            file_system::FileSystem,
            inode::{Extension, FileOps, Inode, Metadata, RevalidationPolicy},
            inode_ext::InodeExt,
            notify::FsEvents,
            path::Dentry,
        },
    },
    prelude::*,
    process::{
        Gid, Uid, UserNamespace,
        credentials::{Credentials, capabilities::CapSet},
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable, Pollee},
    },
    security::lsm::hooks as lsm_hooks,
};

#[derive(Clone, Copy)]
pub(super) struct Access {
    uid: Uid,
    gid: Gid,
    mode: InodeMode,
}

/// Ownership and modes belong to the cgroup, including across dentry revalidation
/// and mounts that expose the same cgroup through different namespace roots.
pub(crate) struct CgroupPermissions {
    creator: (Uid, Gid),
    directory: Arc<RwLock<Access>>,
    attributes: Mutex<BTreeMap<SysStr, Arc<RwLock<Access>>>>,
}

impl CgroupPermissions {
    pub(super) fn new(creator: (Uid, Gid), mode: InodeMode) -> Self {
        let (uid, gid) = creator;
        Self {
            creator,
            directory: Arc::new(RwLock::new(Access { uid, gid, mode })),
            attributes: Mutex::new(BTreeMap::new()),
        }
    }

    fn attribute(&self, attribute: &SysAttr) -> Arc<RwLock<Access>> {
        self.attributes
            .lock()
            .entry(attribute.name().clone())
            .or_insert_with(|| {
                let (uid, gid) = self.creator;
                Arc::new(RwLock::new(Access {
                    uid,
                    gid,
                    mode: attribute.perms().into(),
                }))
            })
            .clone()
    }

    pub(super) fn procs_access(&self, attr: &SysAttr) -> Access {
        *self.attribute(attr).read()
    }
}

fn cgroup_node(node: Arc<dyn Any + Send + Sync>) -> Arc<dyn CgroupSysNode> {
    match Arc::downcast::<CgroupNode>(node) {
        Ok(node) => node,
        Err(node) => Arc::downcast::<CgroupSystem>(node).unwrap(),
    }
}

/// The credentials of the opener govern migration even when a descriptor is
/// inherited or transferred to a process with different credentials.
pub(super) struct MigrationAccess {
    credentials: Credentials,
    may_override_dac: bool,
}

impl MigrationAccess {
    pub(super) fn current() -> Self {
        let thread = current_thread!();
        let posix_thread = thread.as_posix_thread().unwrap();
        let credentials = Credentials::new_from(&posix_thread.credentials());
        let may_override_dac = lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton(),
            posix_thread,
            CapSet::DAC_OVERRIDE,
        ))
        .is_ok();
        Self {
            credentials,
            may_override_dac,
        }
    }

    pub(super) fn may_write(&self, access: Access) -> bool {
        let writable = if self.credentials.fsuid() == access.uid {
            access.mode.is_owner_writable()
        } else if self.credentials.fsgid() == access.gid
            || self.credentials.groups().contains(&access.gid)
        {
            access.mode.is_group_writable()
        } else {
            access.mode.is_other_writable()
        };
        writable || self.may_override_dac
    }
}

struct ProcsFile {
    inode: Arc<CgroupInode>,
    target: Arc<dyn CgroupSysNode>,
    access: MigrationAccess,
}

impl FileOps for ProcsFile {
    fn read_at(&self, offset: usize, writer: &mut VmWriter, flags: StatusFlags) -> Result<usize> {
        self.inode.read_at(offset, writer, flags)
    }

    fn write_at(
        &self,
        _offset: usize,
        reader: &mut VmReader,
        _flags: StatusFlags,
    ) -> Result<usize> {
        Ok(move_process_from_file(&self.target, reader, &self.access)?)
    }
}

impl Pollable for ProcsFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl PerOpenFileOps for ProcsFile {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

/// Each open file description tracks changes independently. Duplicated
/// descriptors share the cursor and acknowledge changes on a fresh read.
struct EventsFile {
    inode: Arc<CgroupInode>,
    node: Arc<CgroupNode>,
    observed: AtomicU64,
}

impl FileOps for EventsFile {
    fn read_at(&self, offset: usize, writer: &mut VmWriter, flags: StatusFlags) -> Result<usize> {
        // A change during the read must still be visible to the next poll.
        let generation = self.node.events_inode.generation.load(Ordering::Acquire);
        let count = self.inode.read_at(offset, writer, flags)?;
        if offset == 0 && count != 0 {
            self.observed.fetch_max(generation, Ordering::Release);
        }
        Ok(count)
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader, flags: StatusFlags) -> Result<usize> {
        self.inode.write_at(offset, reader, flags)
    }
}

impl Pollable for EventsFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        let cache = &self.node.events_inode;
        let mask = mask | IoEvents::ALWAYS_POLL;
        if let Some(poller) = poller {
            cache.pollee.register_poller(poller, mask);
        }
        let mut events = IoEvents::IN | IoEvents::OUT;
        if self.observed.load(Ordering::Acquire) != cache.generation.load(Ordering::Acquire) {
            events |= IoEvents::PRI | IoEvents::ERR;
        }
        mask & events
    }
}

impl PerOpenFileOps for EventsFile {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }
}

/// The canonical events attribute, including its removal state.
///
/// The weak reference avoids a cycle through the inode's owning cgroup node.
/// Its mutex must be released before publishing filesystem events.
pub(super) struct EventsInodeCache {
    state: Mutex<EventsInodeState>,
    generation: AtomicU64,
    pollee: Pollee,
}

struct EventsInodeState {
    inode: Weak<CgroupInode>,
    removed: bool,
}

impl EventsInodeCache {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(EventsInodeState {
                inode: Weak::new(),
                removed: false,
            }),
            generation: AtomicU64::new(0),
            pollee: Pollee::new(),
        }
    }

    fn get_or_init(&self, create: impl FnOnce() -> Arc<CgroupInode>) -> Arc<CgroupInode> {
        let (inode, removed) = {
            let mut state = self.state.lock();
            if let Some(inode) = state.inode.upgrade() {
                return inode;
            }
            let inode = create();
            if !state.removed {
                state.inode = Arc::downgrade(&inode);
            }
            (inode, state.removed)
        };
        if removed {
            Self::retire(&inode);
        }
        inode
    }

    fn notify_pollers(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        self.pollee.notify(IoEvents::PRI | IoEvents::ERR);
    }

    pub(super) fn notify_modified(&self) {
        self.notify_pollers();
        let inode = self.state.lock().inode.upgrade();
        if let Some(inode) = inode {
            let inode: &dyn Inode = inode.as_ref();
            if let Some(publisher) = inode.fs_event_publisher() {
                publisher.publish_event(FsEvents::MODIFY, None);
            }
        }
    }

    pub(super) fn remove(&self) {
        let inode = {
            let mut state = self.state.lock();
            if state.removed {
                return;
            }
            state.removed = true;
            state.inode.upgrade()
        };
        self.notify_pollers();
        if let Some(inode) = inode {
            Self::retire(&inode);
        }
    }

    fn retire(inode: &CgroupInode) {
        let inode: &dyn Inode = inode;
        let publisher = inode.fs_event_publisher_or_init();
        publisher.publish_event(FsEvents::DELETE_SELF, None);
        let removed = publisher.disable_new_and_remove_subscribers();
        inode
            .fs()
            .fs_event_subscriber_stats()
            .remove_subscribers(removed);
    }
}

/// An inode abstraction used in the cgroup file system.
pub(super) struct CgroupInode {
    /// The corresponding node in the SysTree.
    node_kind: SysTreeNodeKind,
    /// The metadata of this inode.
    metadata: Metadata,
    /// The extension of this inode.
    extension: Extension,
    /// Ownership and permission bits shared with the backing cgroup node.
    access: Arc<RwLock<Access>>,
    /// Weak reference to the parent inode.
    parent: Weak<CgroupInode>,
    /// Weak self-reference for cyclic data structures.
    this: Weak<CgroupInode>,
}

impl SysTreeInodeTy for CgroupInode {
    fn new_arc(
        node_kind: SysTreeNodeKind,
        metadata: Metadata,
        _mode: InodeMode,
        parent: Weak<Self>,
    ) -> Arc<Self>
    where
        Self: Sized,
    {
        if let SysTreeNodeKind::Attr(attr, node) = &node_kind
            && attr.name().as_ref() == "cgroup.events"
        {
            let cgroup = Arc::downcast::<CgroupNode>(node.clone()).unwrap();
            return cgroup
                .events_inode
                .get_or_init(|| Self::new_uncached(node_kind, metadata, parent));
        }
        Self::new_uncached(node_kind, metadata, parent)
    }

    fn node_kind(&self) -> &SysTreeNodeKind {
        &self.node_kind
    }

    fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    fn extension(&self) -> &Extension {
        &self.extension
    }

    fn mode(&self) -> Result<InodeMode> {
        Ok(self.access.read().mode)
    }

    fn set_mode(&self, mode: InodeMode) -> Result<()> {
        self.access.write().mode = mode;
        Ok(())
    }

    fn parent(&self) -> &Weak<Self> {
        &self.parent
    }

    fn this(&self) -> Arc<Self> {
        self.this
            .upgrade()
            .expect("invalid weak reference to `self`")
    }
}

impl CgroupInode {
    fn new_uncached(
        node_kind: SysTreeNodeKind,
        metadata: Metadata,
        parent: Weak<Self>,
    ) -> Arc<Self> {
        let access = match &node_kind {
            SysTreeNodeKind::Branch(node) => {
                cgroup_node(node.clone()).permissions().directory.clone()
            }
            SysTreeNodeKind::Attr(attr, node) => {
                cgroup_node(node.clone()).permissions().attribute(attr)
            }
            _ => unreachable!("cgroupfs has only directories and attributes"),
        };
        Arc::new_cyclic(|this| Self {
            node_kind,
            metadata,
            extension: Extension::new(),
            access,
            parent,
            this: this.clone(),
        })
    }
}

impl Inode for CgroupInode {
    fn supports_poll_events(&self) -> bool {
        self.type_().is_regular_file()
    }

    fn metadata(&self) -> Result<Metadata> {
        let access = self.access.read();
        Ok(Metadata {
            uid: access.uid,
            gid: access.gid,
            mode: access.mode,
            ..self.metadata
        })
    }

    fn owner(&self) -> Result<Uid> {
        Ok(self.access.read().uid)
    }

    fn set_owner(&self, _self_dentry: &Dentry, uid: Uid) -> Result<()> {
        self.access.write().uid = uid;
        Ok(())
    }

    fn group(&self) -> Result<Gid> {
        Ok(self.access.read().gid)
    }

    fn set_group(&self, _self_dentry: &Dentry, gid: Gid) -> Result<()> {
        self.access.write().gid = gid;
        Ok(())
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        CgroupFs::singleton().clone()
    }

    fn create(
        &self,
        _self_dentry: &Dentry,
        name: &str,
        _type_: InodeType,
        mode: InodeMode,
    ) -> Result<Arc<dyn Inode>> {
        if name.len() > NAME_MAX {
            return Err(errno!(ENAMETOOLONG));
        }
        let SysTreeNodeKind::Branch(node) = self.node_kind() else {
            return Err(errno!(ENOTDIR));
        };
        let child = cgroup_node(node.clone()).create_cgroup(name, mode)?;
        let kind = SysTreeNodeKind::Branch(child);
        Ok(Self::new_branch_dir(
            kind,
            Some(mode),
            self.this.clone(),
            &self.fs().sb(),
        ))
    }

    fn open(
        &self,
        _self_dentry: &Dentry,
        access_mode: AccessMode,
        _status_flags: StatusFlags,
    ) -> Option<Result<Box<dyn PerOpenFileOps>>> {
        let SysTreeNodeKind::Attr(attr, node) = self.node_kind() else {
            return None;
        };
        if attr.name().as_ref() == "cgroup.events" {
            let node = Arc::downcast::<CgroupNode>(node.clone()).unwrap();
            let generation = node.events_inode.generation.load(Ordering::Acquire);
            return Some(Ok(Box::new(EventsFile {
                inode: self.this(),
                node,
                observed: AtomicU64::new(generation),
            })));
        }
        if !access_mode.is_writable() || attr.name().as_ref() != "cgroup.procs" {
            return None;
        }
        Some(Ok(Box::new(ProcsFile {
            inode: self.this(),
            target: cgroup_node(node.clone()),
            access: MigrationAccess::current(),
        })))
    }

    fn rmdir(&self, child_dentry: &Dentry) -> Result<()> {
        let name = child_dentry.name();
        let SysTreeNodeKind::Branch(branch_node) = self.node_kind() else {
            return Err(errno!(ENOTDIR, "the current node is not a branch node"));
        };

        let Some(child) = branch_node.child(&name) else {
            return Err(errno!(ENOENT, "the child node does not exist"));
        };

        let target_node = Arc::downcast::<CgroupNode>(child).unwrap();

        // This will succeed only if the child is empty and has not been removed.
        target_node.mark_as_dead()?;

        // This is guaranteed to remove `child` because the dentry lock prevents
        // concurrent modification to the children, and there are no races because
        // `mark_as_dead` can succeed at most once.
        branch_node.remove_child(&name).unwrap();

        Ok(())
    }

    fn revalidation_policy(&self) -> RevalidationPolicy {
        match self.node_kind() {
            SysTreeNodeKind::Branch(_) | SysTreeNodeKind::Leaf(_) => {
                RevalidationPolicy::REVALIDATE_EXISTS | RevalidationPolicy::REVALIDATE_ABSENT
            }
            SysTreeNodeKind::Attr(..) | SysTreeNodeKind::Symlink(_) => RevalidationPolicy::empty(),
        }
    }

    fn revalidate_exists(&self, name: &str, child: &dyn Inode) -> bool {
        let Some(child) = child.downcast_ref::<Self>() else {
            return false;
        };

        match child.node_kind() {
            // Another mount may have removed and recreated this directory.
            SysTreeNodeKind::Branch(cached) => {
                let SysTreeNodeKind::Branch(parent) = self.node_kind() else {
                    return false;
                };
                parent
                    .child(name)
                    .is_some_and(|live| live.id() == cached.id())
            }
            // Preserve watches on the fixed events inode only while its group
            // is alive. Controller attributes may appear or disappear dynamically.
            SysTreeNodeKind::Attr(_, node) => name == "cgroup.events" && !node.is_attr_absent(name),
            _ => false,
        }
    }

    fn revalidate_absent(&self, _name: &str) -> bool {
        false
    }
}

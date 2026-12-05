// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use atomic_integer_wrapper::define_atomic_version_of_integer_like_type;
use hashbrown::{HashMap, HashSet};
use sparse_id_alloc::SparseIdAlloc;

pub(super) use super::mount_propagation::MountTopology;
use super::{
    UnmountMode,
    mount_propagation::{
        MountPropType, MountPropagation, PeerGroup, PeerGroupId, PendingPropagationChanges,
    },
    try_get_mnt_ns_inode,
};
use crate::{
    fs::{
        file::InodeType,
        vfs::{
            file_system::{FileSystem, FsFlags, register_live_file_system, schedule_detached_sync},
            path::{
                Path,
                dentry::{Dentry, DentryKey},
                mount_namespace::{MountNamespace, MountNamespaceRef},
            },
            registry::FsAndRoot,
        },
    },
    prelude::*,
};

/// Selects the mount-tree copy rules of the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MountTreeCopy {
    Bind { preserve_propagation: bool },
    Namespace { lock_inherited: bool },
    SharedPropagation,
    SlavePropagation,
}

/// 32-bit recyclable mount IDs.
///
/// IDs start at 1; 0 is never issued and denotes an invalid mount.
/// Exhaustion returns `ENOMEM`.
/// Reference: <https://elixir.bootlin.com/linux/v6.17/source/fs/namespace.c#L282>
static MOUNT_ID_ALLOCATOR: SpinLock<SparseIdAlloc> =
    SpinLock::new(SparseIdAlloc::new(1, i32::MAX as u32));

/// The first 64-bit unique mount ID.
///
/// The minimum keeps unique IDs above the recyclable ID range, ensuring
/// the two ID spaces never overlap numerically.
///
/// This value is chosen to align with Linux.
/// Reference: <https://elixir.bootlin.com/linux/v6.17/source/fs/namespace.c#L73>
pub const MNT_UNIQUE_ID_MIN: u64 = (1 << 31) + 1;

/// Monotonically increasing 64-bit unique mount IDs.
static NEXT_FREE_UNIQUE_ID: AtomicU64 = AtomicU64::new(MNT_UNIQUE_ID_MIN);

pub(super) fn init() {}

/// A mount's pair of identifiers.
///
/// Allocates from [`MOUNT_ID_ALLOCATOR`] and [`NEXT_FREE_UNIQUE_ID`] on
/// construction; on drop, releases the recyclable ID back to the pool.
/// The unique ID is monotonic and is not freed.
pub(super) struct MountId {
    recyclable_id: u32,
    unique_id: u64,
}

impl MountId {
    /// Allocates a new pair of mount identifiers.
    ///
    /// Returns `None` if the recyclable ID range is exhausted.
    pub(super) fn alloc() -> Option<Self> {
        let recyclable_id = MOUNT_ID_ALLOCATOR.lock().alloc()?;
        let unique_id = NEXT_FREE_UNIQUE_ID.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            recyclable_id,
            unique_id,
        })
    }

    pub(super) fn recyclable_id(&self) -> u32 {
        self.recyclable_id
    }

    pub(super) fn unique_id(&self) -> u64 {
        self.unique_id
    }
}

impl Drop for MountId {
    fn drop(&mut self) {
        MOUNT_ID_ALLOCATOR.lock().free(self.recyclable_id);
    }
}

bitflags! {
    pub struct PerMountFlags: u32 {
        /// Mount read-only.
        const RDONLY         = 1 << 0;
        /// Ignore suid and sgid bits.
        const NOSUID         = 1 << 1;
        /// Disallow access to device special files.
        const NODEV          = 1 << 2;
        /// Disallow program execution.
        const NOEXEC         = 1 << 3;
        /// Do not follow symlinks.
        const NOSYMFOLLOW    = 1 << 8;
        /// Do not update access times.
        const NOATIME        = 1 << 10;
        /// Do not update directory access times.
        const NODIRATIME     = 1 << 11;
        /// Update atime relative to mtime/ctime.
        const RELATIME       = 1 << 21;
        /// Kernel (pseudo) mount.
        const KERNMOUNT      = 1 << 22;
        /// Always perform atime updates.
        const STRICTATIME    = 1 << 24;
    }
}

impl Default for PerMountFlags {
    fn default() -> Self {
        let empty = Self::empty();
        empty | Self::RELATIME
    }
}

impl PerMountFlags {
    /// Gets the atime policy.
    fn atime_policy(&self) -> AtimePolicy {
        if self.contains(PerMountFlags::STRICTATIME) {
            AtimePolicy::Strictatime
        } else if self.contains(PerMountFlags::NOATIME) {
            AtimePolicy::Noatime
        } else {
            AtimePolicy::Relatime
        }
    }
}

/// The policy for updating access times (atime).
///
/// A Mount can only have one of the following atime policies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AtimePolicy {
    Relatime,
    Noatime,
    Strictatime,
}

impl core::fmt::Display for PerMountFlags {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.contains(PerMountFlags::RDONLY) {
            write!(f, "ro")?;
        } else {
            write!(f, "rw")?;
        };
        if self.contains(PerMountFlags::NOSUID) {
            write!(f, ",nosuid")?;
        }
        if self.contains(PerMountFlags::NODEV) {
            write!(f, ",nodev")?;
        }
        if self.contains(PerMountFlags::NOEXEC) {
            write!(f, ",noexec")?;
        }
        if self.contains(PerMountFlags::NODIRATIME) {
            write!(f, ",nodiratime")?;
        }
        let atime_policy = match self.atime_policy() {
            AtimePolicy::Relatime => "relatime",
            AtimePolicy::Noatime => "noatime",
            AtimePolicy::Strictatime => "strictatime",
        };
        write!(f, ",{}", atime_policy)
    }
}

impl From<u32> for PerMountFlags {
    fn from(value: u32) -> Self {
        Self::from_bits_truncate(value)
    }
}

impl From<PerMountFlags> for u32 {
    fn from(value: PerMountFlags) -> Self {
        value.bits()
    }
}

define_atomic_version_of_integer_like_type!(PerMountFlags, {
    /// An atomic version of `PerMountFlags`.
    #[derive(Debug)]
    pub struct AtomicPerMountFlags(AtomicU32);
});

/// A `Mount` represents a mounted filesystem instance in the VFS.
///
/// Each `Mount` can be viewed as a node in the mount tree, maintaining
/// mount-related information and the structure of the mount tree.
pub struct Mount {
    /// Pair of recyclable and unique mount identifiers; the recyclable
    /// half is returned to the pool when the `Mount` drops.
    id: MountId,
    /// Root dentry.
    root_dentry: Arc<Dentry>,
    /// Mountpoint dentry. A mount node can be mounted on one dentry of another mount node,
    /// which makes the mount being the child of the mount node.
    mountpoint: RwLock<Option<Arc<Dentry>>>,
    /// The associated mounted filesystem.
    fs: Arc<dyn FileSystem>,
    /// The mount source (e.g., a device path like "/dev/vda" or a filesystem name like "proc").
    ///
    /// The source is stored in `Mount` instead of requiring each filesystem to provide it.
    /// If a filesystem does not provide a source, it falls back to the value stored in `Mount`.
    /// This behavior aligns with that of Linux. Concrete examples can be found here:
    /// <https://github.com/asterinas/asterinas/pull/2929#discussion_r2729739818>.
    ///
    /// Reference: <https://elixir.bootlin.com/linux/v6.17/source/fs/mount.h#L68>
    source: Option<String>,
    /// The parent mount node.
    parent: RwLock<Option<Weak<Mount>>>,
    /// Child mount nodes which are mounted on one dentry of self.
    pub(super) children: RwLock<HashMap<DentryKey, Arc<Self>>>,
    /// The associated mount namespace.
    mnt_ns: MountNamespaceRef,
    /// Propagation type of this mount (e.g., private, shared).
    propagation: RwLock<MountPropagation>,
    /// Identity shared only by corresponding copies of an attachment.
    attachment_id: u64,
    /// An inherited overmount that a recursive bind must not prune.
    locked_against_pruning: bool,
    /// The flags of this mount.
    flags: AtomicPerMountFlags,
    sync_on_release: AtomicBool,
    expiry_mark: AtomicBool,
    /// Reference to self.
    this: Weak<Self>,
}

impl Mount {
    /// Creates a root mount node with an associated FS.
    ///
    /// The root mount node is not mounted on other mount nodes (which means it has no
    /// parent). The root inode of the fs will form the inner root dentry.
    ///
    /// It is allowed to create a mount node even if the fs has been provided to another
    /// mount node. It is the fs's responsibility to ensure the data consistency.
    pub(super) fn new_root(
        fs: Arc<dyn FileSystem>,
        mnt_ns: MountNamespaceRef,
    ) -> Result<Arc<Self>> {
        let source = fs.name().to_string();
        let root_dentry = Dentry::new_root(fs.root_inode());
        Self::new(
            root_dentry,
            fs,
            PerMountFlags::default(),
            None,
            mnt_ns,
            Some(source),
        )
    }

    /// Creates a pseudo mount node with an associated FS.
    ///
    /// This pseudo mount is not mounted on other mount nodes, has no parent, and does not
    /// belong to any mount namespace.
    pub(in crate::fs) fn new_pseudo(fs: Arc<dyn FileSystem>) -> Result<Arc<Self>> {
        let root_dentry = Dentry::new_root(fs.root_inode());
        Self::new(
            root_dentry,
            fs,
            PerMountFlags::KERNMOUNT,
            None,
            MountNamespaceRef::default(),
            None,
        )
    }

    /// Creates a mount node that is not attached to the mount tree.
    //
    // FIXME: Linux creates detached mounts in an anonymous mount namespace
    // and moves them into the target namespace when they are attached. Asterinas
    // currently records the caller's namespace here because `Mount::mnt_ns` is
    // immutable. This should be changed once mount namespaces can be updated
    // during attach.
    pub fn new_detached(
        fs_and_root: FsAndRoot,
        flags: PerMountFlags,
        mnt_ns: &Arc<MountNamespace>,
        source: Option<String>,
    ) -> Result<Arc<Self>> {
        let (fs, root_dentry) = fs_and_root.into_parts();
        Self::new(root_dentry, fs, flags, None, mnt_ns.weak_ref(), source)
    }

    /// The internal constructor.
    ///
    /// A root mount node has no mountpoint, while other mount nodes must have one.
    ///
    /// Here, a `Mount` is instantiated without an initial mountpoint,
    /// avoiding fixed mountpoint limitations. This allows the root mount node to
    /// exist without a mountpoint, ensuring uniformity and security, while all other
    /// mount nodes must be explicitly assigned a mountpoint to maintain structural integrity.
    fn new(
        root_dentry: Arc<Dentry>,
        fs: Arc<dyn FileSystem>,
        flags: PerMountFlags,
        parent_mount: Option<Weak<Mount>>,
        mnt_ns: MountNamespaceRef,
        source: Option<String>,
    ) -> Result<Arc<Self>> {
        let id = MountId::alloc()
            .ok_or_else(|| Error::with_message(Errno::ENOMEM, "mount ID space exhausted"))?;

        let mount = Arc::new_cyclic(|weak_self| Self {
            attachment_id: id.unique_id(),
            id,
            root_dentry,
            mountpoint: RwLock::new(None),
            fs,
            source,
            parent: RwLock::new(parent_mount),
            children: RwLock::new(HashMap::new()),
            mnt_ns,
            propagation: RwLock::new(MountPropagation::default()),
            locked_against_pruning: false,
            flags: AtomicPerMountFlags::new(flags),
            sync_on_release: AtomicBool::new(false),
            expiry_mark: AtomicBool::new(false),
            this: weak_self.clone(),
        });
        mount.mnt_ns.register_mount(&mount);
        register_live_file_system(mount.fs());
        Ok(mount)
    }

    /// Gets the recyclable 32-bit mount ID.
    pub fn id(&self) -> u32 {
        self.id.recyclable_id()
    }

    /// Gets the unique 64-bit mount ID.
    ///
    /// Unique IDs start at [`MNT_UNIQUE_ID_MIN`], increase monotonically,
    /// and are never reused.
    pub fn unique_id(&self) -> u64 {
        self.id.unique_id()
    }

    /// Returns the mount source.
    pub(in crate::fs) fn source(&self) -> Option<&str> {
        self.fs.source().or(self.source.as_deref())
    }

    /// Mounts a fs on the mountpoint, it will create a new child mount node.
    ///
    /// If the given mountpoint has already been mounted, then its mounted child mount
    /// node will be updated.
    ///
    /// The mountpoint should belong to this mount node, or an error is returned.
    ///
    /// It is allowed to mount a fs even if the fs has been provided to another
    /// mountpoint. It is the fs's responsibility to ensure the data consistency.
    ///
    /// If the source is provided by user, it will be recorded in the new mount.
    ///
    /// Returns the mounted child mount.
    pub(super) fn do_mount(
        self: &Arc<Self>,
        fs_and_root: FsAndRoot,
        flags: PerMountFlags,
        mountpoint: &Arc<Dentry>,
        source: Option<String>,
        topology: &mut MountTopology,
    ) -> Result<(Arc<Self>, Vec<Weak<MountNamespace>>)> {
        if mountpoint.type_() != InodeType::Dir {
            return_errno!(Errno::ENOTDIR);
        }

        let (fs, root_dentry) = fs_and_root.into_parts();
        let child_mount = Self::new(root_dentry, fs, flags, None, self.mnt_ns.clone(), source)?;
        let target_path = Path::new(self.clone(), mountpoint.clone());
        let pending_changes = PendingPropagationChanges::default();
        let attachment =
            child_mount.prepare_mount_tree_attachment(target_path, pending_changes, topology)?;
        let copied_to = attachment.attach(topology);

        Ok((child_mount, copied_to))
    }

    pub(super) fn clear_expiry_mark(&self) {
        // The topology read lock excludes the writer which sets this mark.
        if self.expiry_mark.load(Ordering::Relaxed) {
            self.expiry_mark.store(false, Ordering::Relaxed);
        }
    }

    /// Unmounts the child at `mountpoint` and returns the requested child mount.
    ///
    /// If this mount is shared,
    /// corresponding children below its propagation receivers are also unmounted.
    ///
    /// The operation is atomic: an error leaves the mount tree and propagation topology
    /// unchanged.
    /// The caller must hold the mount-topology write lock in `topology`.
    pub(super) fn do_unmount(
        self: &Arc<Self>,
        mountpoint: &Arc<Dentry>,
        mode: UnmountMode,
        topology: &mut MountTopology,
    ) -> Result<Vec<Arc<Self>>> {
        let child_mount = self
            .get(mountpoint)
            .ok_or_else(|| Error::with_message(Errno::ENOENT, "can not find child mount"))?;
        // The parent map, the caller's Path, and this local variable are the
        // three expected strong references. Children hold weak parent links.
        if child_mount.locked_against_pruning {
            return_errno!(Errno::EINVAL);
        }
        let lazy = mode == UnmountMode::Lazy;
        if !lazy && (!child_mount.children.read().is_empty() || Arc::strong_count(&child_mount) > 3)
        {
            return_errno!(Errno::EBUSY);
        }

        if mode == UnmountMode::Expire && !child_mount.expiry_mark.swap(true, Ordering::Relaxed) {
            return_errno!(Errno::EAGAIN);
        }

        let attachment_id = child_mount.attachment_id;
        let mut targets = vec![(child_mount, None)];
        for receiver in topology.propagation_receivers(self, mountpoint) {
            let Some(child) = receiver.get(mountpoint) else {
                continue;
            };
            if child.locked_against_pruning || child.attachment_id != attachment_id {
                continue;
            }
            let cover = {
                let children = child.children.read();
                if children.is_empty() {
                    None
                } else if children.len() == 1 && children.contains_key(&child.root_dentry().key()) {
                    children.get(&child.root_dentry().key()).cloned()
                } else {
                    // A local submount keeps the receiver attached, even
                    // during propagated lazy unmount.
                    continue;
                }
            };
            if !lazy && Arc::strong_count(&child) > 2 {
                return_errno!(Errno::EBUSY);
            }
            targets.push((child, cover));
        }

        for (target, cover) in &targets {
            if let Some(cover) = cover {
                cover.detach_from_parent(topology);
            }
            target.try_walk_tree(|mount| {
                if lazy {
                    mount.sync_on_release.store(true, Ordering::Relaxed);
                }
                mount.clear_propagation(topology);
                Ok(())
            })?;
            let restore_at = cover.as_ref().map(|_| {
                Path::new(
                    target.parent().unwrap().upgrade().unwrap(),
                    mountpoint.clone(),
                )
            });
            target.detach_from_parent(topology);
            if let Some((cover, path)) = cover.as_ref().zip(restore_at) {
                cover.attach_to_path(&path, topology);
            }
        }

        Ok(targets.into_iter().map(|(target, _)| target).collect())
    }

    /// Clones a mount node with the an root `Dentry`.
    ///
    /// The new mount node will have the same fs as the original one and
    /// have no parent and children. We should set the parent and children manually.
    ///
    /// The new mount will belong to the given mount namespace.
    fn clone_mount(
        &self,
        root_dentry: &Arc<Dentry>,
        new_ns: &MountNamespaceRef,
        copy: MountTreeCopy,
        propagation: MountPropagation,
        is_tree_root: bool,
    ) -> Result<Arc<Self>> {
        let id = MountId::alloc()
            .ok_or_else(|| Error::with_message(Errno::ENOMEM, "mount ID space exhausted"))?;

        let lock_inherited = matches!(
            copy,
            MountTreeCopy::Namespace {
                lock_inherited: true
            }
        );
        let carry_lock = self.locked_against_pruning
            && !(is_tree_root && matches!(copy, MountTreeCopy::Bind { .. }));
        let mount = Arc::new_cyclic(|weak_self| Self {
            attachment_id: if matches!(copy, MountTreeCopy::Bind { .. }) {
                id.unique_id()
            } else {
                self.attachment_id
            },
            id,
            root_dentry: root_dentry.clone(),
            mountpoint: RwLock::new(None),
            fs: self.fs.clone(),
            source: self.source.clone(),
            parent: RwLock::new(None),
            children: RwLock::new(HashMap::new()),
            mnt_ns: new_ns.clone(),
            propagation: RwLock::new(propagation),
            locked_against_pruning: carry_lock || lock_inherited,
            flags: AtomicPerMountFlags::new(self.flags.load(Ordering::Relaxed)),
            sync_on_release: AtomicBool::new(false),
            expiry_mark: AtomicBool::new(false),
            this: weak_self.clone(),
        });
        mount.mnt_ns.register_mount(&mount);
        Ok(mount)
    }

    /// Clones a mount tree starting from the specified root `Dentry`.
    ///
    /// The new mount tree will replicate the structure of the original tree.
    /// The new tree is a separate entity rooted at the given `Dentry`,
    /// and the original tree remains unchanged.
    ///
    /// If `recursive` is set to `true`, the entire tree will be copied.
    /// Otherwise, only the root mount node will be copied.
    ///
    /// A bind rejects an unbindable source and prunes unbindable descendants.
    /// Namespace cloning omits mounts of mount-namespace files.
    ///
    /// The new mount tree will belong to the given mount namespace.
    pub(super) fn clone_mount_tree(
        &self,
        root_dentry: &Arc<Dentry>,
        new_ns: &MountNamespaceRef,
        recursive: bool,
        copy: MountTreeCopy,
        pending: &mut PendingPropagationChanges,
    ) -> Result<Arc<Self>> {
        if matches!(copy, MountTreeCopy::Bind { .. }) && self.is_unbindable() {
            return_errno_with_message!(Errno::EINVAL, "cannot bind an unbindable mount");
        }
        if matches!(
            copy,
            MountTreeCopy::SharedPropagation | MountTreeCopy::SlavePropagation
        ) && try_get_mnt_ns_inode(root_dentry).is_some()
        {
            return_errno_with_message!(Errno::EINVAL, "cannot propagate a mount namespace file");
        }
        if matches!(copy, MountTreeCopy::Bind { .. })
            && !recursive
            && self.children.read().values().any(|child| {
                child.locked_against_pruning
                    && child
                        .mountpoint()
                        .is_some_and(|point| point.is_equal_or_descendant_of(root_dentry))
            })
        {
            return_errno_with_message!(Errno::EINVAL, "cannot omit a locked descendant mount");
        }
        let mut clone_mount = |source: &Self, dentry: &Arc<Dentry>, is_root| -> Result<Arc<Self>> {
            let original = source.propagation();
            let propagation = match copy {
                MountTreeCopy::Bind {
                    preserve_propagation: true,
                } => original,
                MountTreeCopy::Bind {
                    preserve_propagation: false,
                } => MountPropagation::private(),
                MountTreeCopy::Namespace { .. } if original.is_unbindable() => {
                    MountPropagation::private()
                }
                MountTreeCopy::Namespace {
                    lock_inherited: true,
                } => {
                    // Copying into a different user namespace requires locking
                    // inherited mount attributes as well as descendants before
                    // the new namespace can receive topology changes.
                    MountPropagation::private()
                }
                MountTreeCopy::Namespace {
                    lock_inherited: false,
                } => original,
                MountTreeCopy::SharedPropagation => pending.make_shared_for_clone(source)?,
                MountTreeCopy::SlavePropagation => {
                    let master = pending
                        .make_shared_for_clone(source)?
                        .peer_group_id()
                        .unwrap();
                    MountPropagation::slave(master)
                }
            };

            let mount = source.clone_mount(dentry, new_ns, copy, propagation, is_root)?;
            pending.add_register_op(mount.clone())?;
            Ok(mount)
        };

        let new_root_mount = clone_mount(self, root_dentry, true)?;
        if !recursive {
            return Ok(new_root_mount);
        }

        let mut stack = vec![self.this()];
        let mut new_stack = vec![new_root_mount.clone()];
        while let Some(old_mount) = stack.pop() {
            let new_parent_mount = new_stack.pop().unwrap();
            let old_children = old_mount.children.read();
            for old_child_mount in old_children.values() {
                let mountpoint = old_child_mount.mountpoint().unwrap();
                if !mountpoint.is_equal_or_descendant_of(new_parent_mount.root_dentry()) {
                    continue;
                }
                let prune = match copy {
                    MountTreeCopy::Bind { .. } => old_child_mount.is_unbindable(),
                    MountTreeCopy::Namespace { .. }
                    | MountTreeCopy::SharedPropagation
                    | MountTreeCopy::SlavePropagation => {
                        try_get_mnt_ns_inode(old_child_mount.root_dentry()).is_some()
                    }
                };
                if prune {
                    if matches!(copy, MountTreeCopy::Bind { .. })
                        && old_child_mount.locked_against_pruning
                    {
                        return_errno_with_message!(
                            Errno::EPERM,
                            "cannot prune a locked mount from a cloned tree"
                        );
                    }
                    continue;
                }
                let new_child_mount =
                    clone_mount(old_child_mount, old_child_mount.root_dentry(), false)?;
                let key = mountpoint.key();
                new_parent_mount
                    .children
                    .write()
                    .insert(key, new_child_mount.clone());
                new_child_mount.set_parent(Some(&new_parent_mount));
                new_child_mount.set_mountpoint(&old_child_mount.mountpoint().unwrap());
                stack.push(old_child_mount.clone());
                new_stack.push(new_child_mount);
            }
        }

        Ok(new_root_mount)
    }

    /// Queues a propagation-policy change for this mount.
    ///
    /// If `recursive` is `true`,
    /// the requested transition is queued independently for every mount in this subtree.
    /// The changes become visible only when `pending_changes` is committed, either directly
    /// or by transferring it to [`Self::prepare_mount_tree_attachment`].
    pub(super) fn set_propagation_deferred(
        self: &Arc<Self>,
        prop: MountPropType,
        recursive: bool,
        pending_changes: &mut PendingPropagationChanges,
    ) -> Result<()> {
        let mut queue_transition_fn = |mount: Arc<Mount>| -> Result<()> {
            let new_propagation = match prop {
                MountPropType::Shared => {
                    let old_propagation = mount.propagation();
                    if old_propagation.is_shared() {
                        return Ok(());
                    } else {
                        let peer_group = PeerGroup::new()?;
                        let new_propagation = old_propagation.make_shared(peer_group.id());
                        pending_changes.add_peer_group(mount.unique_id(), peer_group);
                        new_propagation
                    }
                }
                MountPropType::Slave => {
                    pending_changes.add_make_slave_op(mount);
                    return Ok(());
                }
                MountPropType::Private => MountPropagation::private(),
                MountPropType::Unbindable => MountPropagation::unbindable(),
            };
            pending_changes.add_set_op(mount, new_propagation);
            Ok(())
        };
        if recursive {
            self.try_walk_tree(queue_transition_fn)?;
        } else {
            queue_transition_fn(self.this())?;
        }

        Ok(())
    }

    /// Returns the space-prefixed propagation fields for `/proc/PID/mountinfo`.
    pub(in crate::fs) fn propagation_mountinfo_fields(&self) -> String {
        let propagation = self.propagation.read();
        let peer_group_id = propagation.peer_group_id();
        let master_id = propagation.master_id();
        match (peer_group_id, master_id) {
            (Some(peer_group_id), Some(master_id)) => {
                alloc::format!(" shared:{} master:{}", peer_group_id, master_id)
            }
            (Some(peer_group_id), None) => alloc::format!(" shared:{}", peer_group_id),
            (None, Some(master_id)) => alloc::format!(" master:{}", master_id),
            (None, None) if propagation.is_unbindable() => " unbindable".to_string(),
            (None, None) => String::new(),
        }
    }

    /// Returns whether this mount cannot be bind-cloned.
    pub(in crate::fs) fn is_unbindable(&self) -> bool {
        self.propagation.read().is_unbindable()
    }

    /// Returns whether this mount belongs to a peer group.
    pub(super) fn is_shared(&self) -> bool {
        self.propagation.read().is_shared()
    }

    pub(super) fn is_locked_against_pruning(&self) -> bool {
        self.locked_against_pruning
    }

    /// Returns a snapshot of this mount's propagation state.
    pub(super) fn propagation(&self) -> MountPropagation {
        *self.propagation.read()
    }

    /// Changes the propagation master without changing other propagation state.
    pub(super) fn set_propagation_master(&self, master_id: Option<PeerGroupId>) {
        self.propagation.write().set_master_id(master_id);
    }

    /// Publishes this mount's propagation state and updates the topology indexes.
    ///
    /// The referenced peer and master groups must already be published.
    /// The caller must hold the mount-topology write lock in `topology`.
    pub(super) fn publish_propagation(
        self: &Arc<Self>,
        propagation: MountPropagation,
        topology: &mut MountTopology,
    ) {
        let old_propagation = self.propagation();
        let propagation = topology.replace_mount_propagation(self, old_propagation, propagation);
        *self.propagation.write() = propagation;
    }

    /// Removes this mount from propagation topology and makes it private.
    pub(super) fn clear_propagation(&self, topology: &mut MountTopology) {
        let old_propagation = self.propagation();
        topology.unregister_mount_propagation(self, old_propagation);
        *self.propagation.write() = MountPropagation::default();
    }

    pub(super) fn try_walk_tree(
        self: &Arc<Self>,
        mut visit_fn: impl FnMut(Arc<Self>) -> Result<()>,
    ) -> Result<()> {
        let mut pending = vec![self.clone()];

        while let Some(mount) = pending.pop() {
            let children = mount.children.read();
            pending.extend(children.values().cloned());
            drop(children);

            visit_fn(mount)?;
        }

        Ok(())
    }

    /// Detaches the mount node from the parent mount node.
    pub(super) fn detach_from_parent(&self, topology: &mut MountTopology) {
        if let Some(parent) = self.parent() {
            let parent = parent.upgrade().unwrap();
            let child = parent
                .children
                .write()
                .remove(&self.mountpoint().unwrap().key());

            if let Some(child) = child {
                child.clear_topology_link(topology);
            }
        }
    }

    /// Clears this mount node's topology link.
    ///
    /// The parent pointer and mountpoint describe the same topology edge, so
    /// they must be cleared together while holding the mount topology lock.
    ///
    /// This only mutates this mount node's own link state.
    pub(super) fn clear_topology_link(&self, _topology: &mut MountTopology) {
        self.set_parent(None);
        self.clear_mountpoint();
    }

    /// Attaches the mount node to the mountpoint.
    fn attach_to_path(&self, target_path: &Path, _topology: &mut MountTopology) {
        let key = target_path.dentry.key();
        target_path
            .mount_node()
            .children
            .write()
            .insert(key, self.this());
        self.set_parent(Some(target_path.mount_node()));
        self.set_mountpoint(&target_path.dentry);
    }

    /// Grafts the mount node tree to the mountpoint.
    pub(super) fn graft_mount_tree(&self, target_path: &Path, topology: &mut MountTopology) {
        self.detach_from_parent(topology);
        self.attach_to_path(target_path, topology);
    }

    /// Prepares this mount tree's attachment and its propagation copies.
    ///
    /// If the destination parent is shared,
    /// the tree is also cloned below every reachable peer and slave receiver.
    /// A receiver participates only if the target dentry is at or below its root dentry;
    /// a bind mount rooted elsewhere cannot address the event location.
    /// Corresponding mounts below peer receivers join the same peer groups;
    /// copies below slave receivers become slaves of the corresponding source mounts.
    ///
    /// This method takes ownership of any propagation-topology changes already prepared by
    /// the enclosing operation without changing existing mount-tree links or publishing
    /// propagation changes. The caller must retain the mount-topology write lock until
    /// the returned attachment is attached or dropped.
    pub(super) fn prepare_mount_tree_attachment(
        self: &Arc<Self>,
        target_path: Path,
        mut pending_changes: PendingPropagationChanges,
        topology: &MountTopology,
    ) -> Result<PendingMountTreeAttachment> {
        let target_path = target_path.get_top_path_locked(super::MountLookup::Access);
        if target_path
            .mount_node()
            .is_equal_or_descendant_of(self, topology)
        {
            return_errno!(Errno::ELOOP);
        }
        let mut copies = Vec::new();
        let mut propagation_layers = Vec::new();
        if let Some(peer_group_id) = target_path.mount_node().propagation().peer_group_id() {
            propagation_layers.push((
                target_path.mount_node().clone(),
                self.clone(),
                peer_group_id,
            ));
        }

        while let Some((source_parent, source_mount, peer_group_id)) = propagation_layers.pop() {
            let copies_before_layer = copies.len();

            for receiver in topology.group_peers_of(peer_group_id) {
                if receiver.unique_id() == source_parent.unique_id()
                    || !target_path
                        .dentry()
                        .is_equal_or_descendant_of(receiver.root_dentry())
                {
                    continue;
                }
                let copy = source_mount.clone_mount_tree(
                    source_mount.root_dentry(),
                    &receiver.mnt_ns,
                    true,
                    MountTreeCopy::SharedPropagation,
                    &mut pending_changes,
                )?;
                copies.push((receiver, copy));
            }

            let mut seen_slave_peer_groups = HashSet::new();
            for receiver in topology.slave_mounts_of(peer_group_id) {
                if !target_path
                    .dentry()
                    .is_equal_or_descendant_of(receiver.root_dentry())
                {
                    continue;
                }
                let receiver_peer_group_id = receiver.propagation().peer_group_id();
                if receiver_peer_group_id
                    .is_some_and(|peer_group_id| !seen_slave_peer_groups.insert(peer_group_id))
                {
                    continue;
                }

                let copy = source_mount.clone_mount_tree(
                    source_mount.root_dentry(),
                    &receiver.mnt_ns,
                    true,
                    MountTreeCopy::SlavePropagation,
                    &mut pending_changes,
                )?;
                if let Some(peer_group_id) = receiver_peer_group_id {
                    propagation_layers.push((receiver.clone(), copy.clone(), peer_group_id));
                }
                copies.push((receiver, copy));
            }

            // Each propagation layer has its own source tree. Cloning any receiver makes
            // that tree shared as a side effect. If this layer has no eligible receiver,
            // perform the transition explicitly; copies from earlier layers do not count.
            if copies.len() == copies_before_layer {
                source_mount.set_propagation_deferred(
                    MountPropType::Shared,
                    true,
                    &mut pending_changes,
                )?;
            }
        }

        Ok(PendingMountTreeAttachment {
            mount: self.clone(),
            target_path,
            copies,
            pending_changes,
        })
    }

    /// Gets a child mount node from the mountpoint if any.
    pub(super) fn get(&self, mountpoint: &Dentry) -> Option<Arc<Self>> {
        self.children.read().get(&mountpoint.key()).cloned()
    }

    /// Gets the root `Dentry` of this mount node.
    pub(in crate::fs) fn root_dentry(&self) -> &Arc<Dentry> {
        &self.root_dentry
    }

    /// Gets the mountpoint `Dentry` of this mount node if any.
    pub(in crate::fs) fn mountpoint(&self) -> Option<Arc<Dentry>> {
        self.mountpoint.read().clone()
    }

    /// Sets the mountpoint.
    fn set_mountpoint(&self, dentry: &Arc<Dentry>) {
        let mut mountpoint = self.mountpoint.write();
        if let Some(mountpoint) = mountpoint.as_deref() {
            mountpoint.dec_mount_count();
        }

        dentry.inc_mount_count();
        *mountpoint = Some(dentry.clone());
    }

    /// Clears the mountpoint.
    fn clear_mountpoint(&self) {
        let mut mountpoint = self.mountpoint.write();
        if let Some(mountpoint) = mountpoint.as_deref() {
            mountpoint.dec_mount_count();
        }

        *mountpoint = None;
    }

    /// Flushes all pending filesystem metadata and cached file data to the device.
    pub(super) fn sync(&self) -> Result<()> {
        self.fs.sync()?;
        Ok(())
    }

    pub(super) fn remount(
        &self,
        mount_flags: PerMountFlags,
        fs_flags: Option<FsFlags>,
        data: Option<&str>,
        ctx: &Context,
        _topology: &mut MountTopology,
    ) -> Result<()> {
        if let Some(flags) = fs_flags {
            self.fs.set_fs_flags(flags, data, ctx)?;
        }

        // The logics here are consistent with Linux.
        // In Linux, `NOATIME`, `RELATIME`, and `STRICTATIME` are mutually exclusive.
        // If none of them nor `NODIRATIME` are set, the atime policy will be inherited
        // from the old flags.
        // Reference: https://elixir.bootlin.com/linux/v6.17/source/fs/namespace.c#L4097
        const ATIME_MASK: PerMountFlags = PerMountFlags::NOATIME
            .union(PerMountFlags::RELATIME)
            .union(PerMountFlags::STRICTATIME);

        let need_inherit_atime = !mount_flags.intersects(ATIME_MASK | PerMountFlags::NODIRATIME);

        if need_inherit_atime {
            let old_flags = self.flags.load(Ordering::Relaxed);
            let new_flags = mount_flags | (old_flags & ATIME_MASK);
            self.flags.store(new_flags, Ordering::Relaxed);
        } else {
            self.flags.store(mount_flags, Ordering::Relaxed);
        }

        Ok(())
    }

    /// Gets the parent mount node if any.
    pub(in crate::fs) fn parent(&self) -> Option<Weak<Self>> {
        self.parent.read().as_ref().cloned()
    }

    /// Returns whether `self` is `ancestor` or a descendant of it in the mount tree.
    pub(super) fn is_equal_or_descendant_of(
        &self,
        ancestor: &Arc<Self>,
        _topology: &MountTopology,
    ) -> bool {
        let mut current = self.this();
        loop {
            if Arc::ptr_eq(&current, ancestor) {
                return true;
            }

            let Some(parent) = current.parent().and_then(|parent| parent.upgrade()) else {
                return false;
            };
            current = parent;
        }
    }

    /// Gets the associated mount namespace.
    pub(super) fn mnt_ns(&self) -> &Weak<MountNamespace> {
        &self.mnt_ns.namespace
    }

    /// Gets the associated FS.
    pub fn fs(&self) -> &Arc<dyn FileSystem> {
        &self.fs
    }

    /// Gets the associated mount flags.
    pub fn flags(&self) -> PerMountFlags {
        self.flags.load(Ordering::Relaxed)
    }

    /// Sets the parent mount node.
    ///
    /// In some cases we may need to reset the parent of
    /// the created Mount, such as move mount.
    fn set_parent(&self, mount: Option<&Arc<Mount>>) {
        let mut parent = self.parent.write();
        *parent = mount.map(Arc::downgrade);
    }

    /// Finds the corresponding `Mount` in the given mount namespace.
    pub(super) fn find_corresponding_mount(
        &self,
        mnt_ns: &Arc<MountNamespace>,
        _topology: &MountTopology,
    ) -> Option<Arc<Self>> {
        // Collect the ancestors from self to the root mount (The root mount is not included).
        let mut ancestors = VecDeque::new();
        let mut current = self.this();
        while let Some(weak_parent) = current.parent() {
            ancestors.push_front(current.clone());
            current = weak_parent.upgrade().unwrap();
        }

        let mut target_mount = mnt_ns.root().clone();
        while let Some(ancestor) = ancestors.pop_front() {
            // Find the child mount that matches the mountpoint of ancestor.
            let mount_point = ancestor.mountpoint().unwrap();
            let child_mount = target_mount
                .children
                .read()
                .get(&mount_point.key())
                .cloned()?;
            target_mount = child_mount;
        }

        Some(target_mount)
    }

    pub(super) fn this(&self) -> Arc<Self> {
        self.this.upgrade().unwrap()
    }
}

impl Debug for Mount {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.debug_struct("Mount")
            .field("root", &self.root_dentry)
            .field("mountpoint", &self.mountpoint)
            .field("fs", &self.fs)
            .finish()
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if *self.sync_on_release.get_mut() {
            schedule_detached_sync(self.fs.clone());
        }
        self.clear_mountpoint();
        self.mnt_ns.deregister_mount(self.id.unique_id());
        // The recyclable ID is returned to the pool by `MountId`'s `Drop`.
    }
}

/// A prepared mount-tree attachment whose remaining steps cannot fail.
///
/// Dropping it leaves existing mount-tree links and propagation relationships unchanged.
pub(super) struct PendingMountTreeAttachment {
    mount: Arc<Mount>,
    target_path: Path,
    copies: Vec<(Arc<Mount>, Arc<Mount>)>,
    pending_changes: PendingPropagationChanges,
}

impl PendingMountTreeAttachment {
    /// Attaches the prepared trees and publishes their propagation changes.
    ///
    /// The caller must retain the mount-topology write lock from preparation through attachment.
    pub(super) fn attach(self, topology: &mut MountTopology) -> Vec<Weak<MountNamespace>> {
        self.mount.detach_from_parent(topology);

        let mut copied_to = Vec::new();
        for (receiver, copy) in self.copies {
            copied_to.push(receiver.mnt_ns().clone());
            let mount_point = self.target_path.dentry.clone();
            debug_assert!(Arc::ptr_eq(&receiver.fs, &mount_point.inode().fs()));
            // Propagation stacks the new copy below an existing mount at this
            // dentry. Preserve the existing mount so it can be uncovered again
            // when the propagated copy is unmounted, as on Linux.
            if let Some(existing_mount) = receiver.get(&mount_point) {
                let copy_root = Path::new(copy.clone(), copy.root_dentry().clone())
                    .get_top_path_locked(super::MountLookup::Access);
                existing_mount.graft_mount_tree(&copy_root, topology);
            }
            let target_path = Path::new(receiver, mount_point);

            copy.attach_to_path(&target_path, topology);
        }
        self.mount.attach_to_path(&self.target_path, topology);
        self.pending_changes.commit(topology);
        copied_to
    }
}

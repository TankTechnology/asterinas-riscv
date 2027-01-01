// SPDX-License-Identifier: MPL-2.0

//! Implements the cgroup nodes for the unified cgroup hierarchy (cgroup v2).
//!
//! This module defines the structures for cgroup nodes ([`CgroupNode`]) and the cgroup
//! root ([`CgroupSystem`]), integrating them into the `systree`. It handles process
//! management within cgroups and the logic for reading and writing cgroup attributes.
//!
//! ## Locks and Lock Ordering
//!
//! To ensure thread safety during concurrent operations, this module uses several
//! locks within the cgroup nodes. Adhering to the correct lock ordering is crucial
//! to prevent deadlocks.
//!
//! ### Lock Types
//!
//! 1. **Inner Lock**: Each non-root [`CgroupNode`] has an `RwMutex` that protects its
//!    `inner` data.
//!
//! 2. **Children Lock**: Each cgroup node ([`CgroupNode`] and [`CgroupSystem`]) inherits
//!    an `RwMutex` from `BranchNodeFields`. This lock protects access to and
//!    modification of the list of child cgroup nodes.
//!
//! 3. **Cgroup Membership Lock**: A global `RwMutex` managed by [`CgroupMembership`]
//!    that serializes updates to process-to-cgroup associations and sub-controller
//!    activation states. Only a writer can change cgroup associations for _existing_
//!    processes or modify sub-controller activation, leaving readers with a stable
//!    view of those states. Note that because readers cannot block _new_ processes
//!    from joining, only a writer has a truly stable view of all the processes
//!    within a cgroup subtree.
//!
//!    For example, fork and cgroup child creation use the read lock, while explicit
//!    migration, process exit, and sub-controller activation use the write lock.
//!
//! ### Locking Rules
//!
//! To avoid deadlocks, the following lock ordering must be strictly followed:
//!
//! 1. **Parent Before Child**:
//!    When operating on both a parent and a child node, the lock on the parent
//!    node must be acquired before the lock on the child node.
//!
//! 2. **Order Within a Single Node**:
//!    When multiple locks are needed on the same cgroup node, they must be
//!    acquired in this specific order:
//!    `Inner Lock` -> `Children Lock`
//!
//! 3. **Global Lock First**:
//!    When acquiring the `Cgroup Membership Lock` along with any other cgroup locks,
//!    the `Cgroup Membership Lock` must be acquired first.

use core::{
    str::FromStr,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use aster_systree::{
    BranchNodeFields, Error, MAX_ATTR_SIZE, Result, SysAttrSetBuilder, SysBranchNode, SysObj,
    SysPerms, SysStr, inherit_sys_branch_node,
};
use aster_util::printer::VmPrinter;
use inherit_methods_macro::inherit_methods;
use ostd::sync::{RwMutexReadGuard, RwMutexWriteGuard};
use spin::Once;

use super::inode::{CgroupPermissions, EventsInodeCache, MigrationAccess};
use crate::{
    fs::{
        cgroupfs::controller::{Controller, PidsPreCharge, SubCtrlSet, SubCtrlType},
        file::InodeMode,
        utils::current_fs_ids,
    },
    prelude::*,
    process::{
        Gid, Pid, Process, Uid, pid_table,
        signal::{
            constants::{SIGCONT, SIGKILL, SIGSTOP},
            signals::kernel::KernelSignal,
        },
    },
};

/// A type that provides synchronized access to cgroup membership and sub-controller state.
///
/// See the module-level documentation for the lock model.
///
/// # Usage
///
/// ```rust,ignore
/// // Acquire the write lock for explicit migration.
/// let membership = CgroupMembership::write_lock();
///
/// // Move a process to a new cgroup node.
/// membership.move_process_to_node(process, &new_cgroup);
///
/// // The lock is automatically released when `membership` is dropped.
/// ```
pub(crate) struct CgroupMembership {
    _private: (),
}

fn global_cgroup_membership() -> &'static RwMutex<CgroupMembership> {
    static CGROUP_MEMBERSHIP: RwMutex<CgroupMembership> =
        RwMutex::new(CgroupMembership { _private: () });
    &CGROUP_MEMBERSHIP
}

impl CgroupMembership {
    /// Acquires the write side of the membership lock.
    ///
    /// Use this for operations that may reassign an existing process, update
    /// active sub-controllers, or need an exclusive snapshot of those states.
    pub(crate) fn write_lock() -> RwMutexWriteGuard<'static, Self> {
        global_cgroup_membership().write()
    }

    /// Acquires the read side of the membership lock.
    ///
    /// Use this for snapshot-based operations that need stable cgroup
    /// memberships or active sub-controllers without mutating them.
    pub(crate) fn read_lock() -> RwMutexReadGuard<'static, Self> {
        global_cgroup_membership().read()
    }

    /// Counts the total number of processes in a cgroup subtree.
    ///
    /// This is used when the pids sub-controller is activated to initialize
    /// `pids.current` with the correct value reflecting already-existing
    /// processes.
    pub(super) fn count_subtree_processes(&mut self, cgroup_node: &CgroupNode) -> u32 {
        let mut total: u32 = 0;
        let mut stack: Vec<Arc<dyn SysObj>> = vec![];

        total += cgroup_node
            .with_inner(|procs| procs.len() as u32)
            .unwrap_or(0);
        cgroup_node.visit_children_with(0, &mut |child| {
            stack.push(child.clone());
            Some(())
        });

        while let Some(node) = stack.pop() {
            let cgroup_node = Arc::downcast::<CgroupNode>(node).unwrap();

            total += cgroup_node
                .with_inner(|procs| procs.len() as u32)
                .unwrap_or(0);

            cgroup_node.visit_children_with(0, &mut |child| {
                stack.push(child.clone());
                Some(())
            });
        }

        total
    }

    /// Moves a process to the new cgroup node via explicit migration.
    ///
    /// A process can only belong to one cgroup at a time.
    /// When moved to a new cgroup, it's automatically removed from the
    /// previous one.
    pub(crate) fn move_process_to_node(
        &mut self,
        process: Arc<Process>,
        new_cgroup: &CgroupNode,
    ) -> Result<()> {
        let old_cgroup = if let Some(old_cgroup) = process.cgroup().get() {
            // Fast path: If the process is already in this cgroup, do nothing.
            if new_cgroup.id() == old_cgroup.id() {
                return Ok(());
            }

            Some(old_cgroup.clone())
        } else {
            None
        };

        // Try to add the process to the new cgroup first.
        self.add_process_to_node(&process, new_cgroup)?;
        new_cgroup.controller.charge_pids();

        // Remove the process from the old cgroup second.
        if let Some(old_cgroup) = old_cgroup {
            let changed = old_cgroup
                .with_inner_mut(|old_cgroup_processes| {
                    old_cgroup_processes.remove(&process.pid()).unwrap();
                    if old_cgroup_processes.is_empty()
                        && old_cgroup.populated_count.fetch_sub(1, Ordering::Relaxed) == 1
                    {
                        old_cgroup.propagate_sub_populated()
                    } else {
                        Vec::new()
                    }
                })
                .unwrap();
            for node in changed {
                node.events_inode.notify_modified();
            }

            // Uncharge the pids sub-controller for the old cgroup.
            old_cgroup.controller.uncharge_pids();
        }

        Ok(())
    }

    /// Moves a newly forked process into its inherited cgroup node.
    ///
    /// This is the fork-path variant of [`CgroupMembership::move_process_to_node`].
    /// It assumes the caller already holds the read side of the membership lock,
    /// and that the `CgroupNode` has already reserved a pids slot during fork.
    pub(crate) fn move_forked_process_to_node(
        &self,
        process: Arc<Process>,
        new_cgroup: &CgroupNode,
        pids_charge: PidsPreCharge<'_>,
    ) {
        debug_assert!(process.cgroup().get().is_none());

        pids_charge.apply();
        self.add_process_to_node(&process, new_cgroup).unwrap();
    }

    fn add_process_to_node(&self, process: &Arc<Process>, new_cgroup: &CgroupNode) -> Result<()> {
        // According to "no internal processes" rule of cgroupv2, if a non-root
        // cgroup node has activated some sub-controls, it cannot bind any process.
        //
        // Reference: <https://man7.org/linux/man-pages/man7/cgroups.7.html>
        if !new_cgroup.controller.active_set().is_empty() {
            return Err(Error::ResourceUnavailable);
        }
        let changed = new_cgroup
            .with_inner_mut(|current_processes| {
                let became_populated = current_processes.is_empty()
                    && new_cgroup.populated_count.fetch_add(1, Ordering::Relaxed) == 0;

                current_processes.insert(process.pid(), Arc::downgrade(process));
                process.set_cgroup(Some(new_cgroup.fields.weak_self().upgrade().unwrap()));
                if became_populated {
                    new_cgroup.propagate_add_populated()
                } else {
                    Vec::new()
                }
            })
            .ok_or(Error::IsDead)?;
        for node in changed {
            node.events_inode.notify_modified();
        }

        Ok(())
    }

    /// Moves a process to the root cgroup.
    pub(crate) fn move_process_to_root(&mut self, process: &Process) {
        let old_cgroup = if let Some(old_cgroup) = process.cgroup().get() {
            old_cgroup.clone()
        } else {
            // The process is already in the root cgroup. Do nothing.
            return;
        };

        process.set_cgroup(None);

        let changed = old_cgroup
            .with_inner_mut(|old_cgroup_processes| {
                old_cgroup_processes.remove(&process.pid()).unwrap();
                if old_cgroup_processes.is_empty()
                    && old_cgroup.populated_count.fetch_sub(1, Ordering::Relaxed) == 1
                {
                    old_cgroup.propagate_sub_populated()
                } else {
                    Vec::new()
                }
            })
            .unwrap();
        for node in changed {
            node.events_inode.notify_modified();
        }

        // Uncharge the pids sub-controller for the old cgroup.
        old_cgroup.controller.uncharge_pids();
    }
}

/// The root of a cgroup hierarchy, serving as the entry point to
/// the entire cgroup control system.
///
/// The cgroup system provides v2 unified hierarchy, and is also used as a root
/// node in the cgroup systree.
pub(in crate::fs) struct CgroupSystem {
    fields: BranchNodeFields<CgroupNode, Self>,
    controller: Controller,
    permissions: CgroupPermissions,
}

impl Debug for CgroupSystem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CgroupSystem")
            .field("fields", &self.fields)
            .finish_non_exhaustive()
    }
}

/// A control group node in the cgroup systree.
///
/// Each node can bind a group of processes together for purpose of resource
/// management. Except for the root node, all nodes in the cgroup tree are of
/// this type.
pub(crate) struct CgroupNode {
    fields: BranchNodeFields<CgroupNode, Self>,
    permissions: CgroupPermissions,
    /// The controller of this cgroup node.
    controller: Controller,
    /// The inner data. If it is `None`, then the cgroup node is dead.
    inner: RwMutex<Option<Inner>>,
    /// The depth of the node in the cgroupfs [`SysTree`], where the child of
    /// the root node has a depth of 1.
    ///
    /// [`SysTree`]: aster_systree::SysTree
    depth: usize,
    /// Tracks the "populated" status of this node and its direct children.
    ///
    /// The count is the sum of:
    /// - The number of its direct children that are populated.
    /// - A value of 1 if this node itself contains processes.
    ///
    /// "populated": A node is considered populated if it has bound processes
    /// either on itself or in any of its descendant nodes. Consequently,
    /// a count > 0 indicates that this node is populated.
    populated_count: AtomicUsize,
    /// Whether this cgroup subtree is frozen via `cgroup.freeze`.
    frozen: AtomicBool,
    /// Stable identity for the fixed `cgroup.events` attribute and its watches.
    pub(super) events_inode: EventsInodeCache,
}

impl Debug for CgroupNode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CgroupNode")
            .field("fields", &self.fields)
            .field("populated_count", &self.populated_count)
            .field("depth", &self.depth)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Inner {
    /// Processes bound to the cgroup node.
    processes: BTreeMap<Pid, Weak<Process>>,
}

#[inherit_methods(from = "self.fields")]
impl CgroupSystem {
    /// Adds a child node.
    fn add_child(&self, new_child: Arc<CgroupNode>) -> Result<()>;
}

#[inherit_methods(from = "self.fields")]
impl CgroupNode {
    /// Adds a child node.
    fn add_child(&self, new_child: Arc<CgroupNode>) -> Result<()>;
}

impl CgroupSystem {
    /// Returns the `CgroupSystem` singleton.
    pub(in crate::fs) fn singleton() -> &'static Arc<CgroupSystem> {
        static SINGLETON: Once<Arc<CgroupSystem>> = Once::new();

        SINGLETON.call_once(Self::new)
    }

    fn new() -> Arc<Self> {
        let name = SysStr::from("cgroup");

        let mut builder = SysAttrSetBuilder::new();
        // TODO: Add more attributes as needed.
        builder.add(
            SysStr::from("cgroup.controllers"),
            SysPerms::DEFAULT_RO_ATTR_PERMS,
        );
        builder.add(
            SysStr::from("cgroup.max.depth"),
            SysPerms::DEFAULT_RW_ATTR_PERMS,
        );
        builder.add(
            SysStr::from("cgroup.procs"),
            SysPerms::DEFAULT_RW_ATTR_PERMS,
        );
        builder.add(
            SysStr::from("cgroup.subtree_control"),
            SysPerms::DEFAULT_RW_ATTR_PERMS,
        );
        builder.add(
            SysStr::from("cgroup.threads"),
            SysPerms::DEFAULT_RW_ATTR_PERMS,
        );

        Controller::init_attr_set(&mut builder, true);

        let attrs = builder.build().expect("Failed to build attribute set");
        Arc::new_cyclic(|weak_self| {
            let fields = BranchNodeFields::new(name, attrs, weak_self.clone());
            CgroupSystem {
                fields,
                controller: Controller::new(None),
                permissions: CgroupPermissions::new(
                    (Uid::new_root(), Gid::new_root()),
                    SysPerms::DEFAULT_RW_PERMS.into(),
                ),
            }
        })
    }
}

impl CgroupSysNode for CgroupSystem {
    fn controller(&self) -> &Controller {
        &self.controller
    }

    fn permissions(&self) -> &CgroupPermissions {
        &self.permissions
    }

    fn depth(&self) -> usize {
        0
    }

    fn create_cgroup(&self, name: &str, mode: InodeMode) -> Result<Arc<CgroupNode>> {
        let _cgroup_read_guard = CgroupMembership::read_lock();
        let child = CgroupNode::new(name.to_string().into(), 1, &self.controller, mode);
        child.publish(|node| self.add_child(node))?;
        Ok(child)
    }
}

// All controllers share a single hierarchy. Count the root once, regardless
// of how many cgroupfs mounts or namespace views expose it.
static CGROUP_COUNT: AtomicUsize = AtomicUsize::new(1);

pub(in crate::fs) fn cgroup_count() -> usize {
    CGROUP_COUNT.load(Ordering::Relaxed)
}

impl CgroupNode {
    fn publish(self: &Arc<Self>, add: impl FnOnce(Arc<Self>) -> Result<()>) -> Result<()> {
        // A second mount can remove the new directory immediately after add.
        // Keep mark_as_dead out until we have charged the successful insertion.
        let _inner = self.inner.write();
        add(self.clone())?;
        CGROUP_COUNT.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub(self) fn new(
        name: SysStr,
        depth: usize,
        parent_controller: &Controller,
        mode: InodeMode,
    ) -> Arc<Self> {
        let mut builder = SysAttrSetBuilder::new();
        // TODO: Add more attributes as needed. The normal cgroup node may have
        // more attributes than the unified one.
        builder.add(
            SysStr::from("cgroup.controllers"),
            SysPerms::DEFAULT_RO_ATTR_PERMS,
        );
        builder.add(
            SysStr::from("cgroup.events"),
            SysPerms::DEFAULT_RO_ATTR_PERMS,
        );
        builder.add(
            SysStr::from("cgroup.freeze"),
            SysPerms::DEFAULT_RW_ATTR_PERMS,
        );
        builder.add(SysStr::from("cgroup.kill"), SysPerms::OWNER_W);
        builder.add(
            SysStr::from("cgroup.max.depth"),
            SysPerms::DEFAULT_RW_ATTR_PERMS,
        );
        builder.add(
            SysStr::from("cgroup.procs"),
            SysPerms::DEFAULT_RW_ATTR_PERMS,
        );
        builder.add(
            SysStr::from("cgroup.subtree_control"),
            SysPerms::DEFAULT_RW_ATTR_PERMS,
        );
        builder.add(
            SysStr::from("cgroup.threads"),
            SysPerms::DEFAULT_RW_ATTR_PERMS,
        );

        Controller::init_attr_set(&mut builder, false);

        let attrs = builder.build().expect("Failed to build attribute set");
        Arc::new_cyclic(|weak_self| {
            let fields = BranchNodeFields::new(name, attrs, weak_self.clone());
            CgroupNode {
                fields,
                permissions: CgroupPermissions::new(current_fs_ids(), mode),
                controller: Controller::new(Some(parent_controller)),
                inner: RwMutex::new(Some(Inner::default())),
                depth,
                populated_count: AtomicUsize::new(0),
                frozen: AtomicBool::new(false),
                events_inode: EventsInodeCache::new(),
            }
        })
    }
}

impl CgroupSysNode for CgroupNode {
    fn controller(&self) -> &Controller {
        &self.controller
    }

    fn permissions(&self) -> &CgroupPermissions {
        &self.permissions
    }

    fn depth(&self) -> usize {
        self.depth
    }

    fn create_cgroup(&self, name: &str, mode: InodeMode) -> Result<Arc<CgroupNode>> {
        let _cgroup_read_guard = CgroupMembership::read_lock();
        self.with_inner(|_| {
            let child = CgroupNode::new(
                name.to_string().into(),
                self.depth + 1,
                &self.controller,
                mode,
            );
            child.publish(|node| self.add_child(node))?;
            Ok(child)
        })
        .ok_or(Error::NotFound)?
    }
}

// For process management
impl CgroupNode {
    fn propagate_add_populated(&self) -> Vec<Arc<Self>> {
        let mut changed = vec![self.fields.weak_self().upgrade().unwrap()];
        if self.depth <= 1 {
            return changed;
        }

        let mut current_parent = Arc::downcast::<CgroupNode>(self.parent().unwrap()).unwrap();
        loop {
            let old_count = current_parent
                .populated_count
                .fetch_add(1, Ordering::Relaxed);
            if old_count > 0 {
                break;
            }
            changed.push(current_parent.clone());

            if current_parent.depth == 1 {
                break;
            }

            current_parent = Arc::downcast::<CgroupNode>(current_parent.parent().unwrap()).unwrap();
        }
        changed
    }

    fn propagate_sub_populated(&self) -> Vec<Arc<Self>> {
        let mut changed = vec![self.fields.weak_self().upgrade().unwrap()];
        if self.depth <= 1 {
            return changed;
        }

        let mut current_parent = Arc::downcast::<CgroupNode>(self.parent().unwrap()).unwrap();
        loop {
            let old_count = current_parent
                .populated_count
                .fetch_sub(1, Ordering::Relaxed);
            if old_count != 1 {
                break;
            }
            changed.push(current_parent.clone());

            if current_parent.depth == 1 {
                break;
            }

            current_parent = Arc::downcast::<CgroupNode>(current_parent.parent().unwrap()).unwrap();
        }
        changed
    }

    /// Performs a read-only operation on the inner data.
    ///
    /// If the cgroup node is dead, returns `None`.
    #[must_use]
    fn with_inner<F, R>(&self, op: F) -> Option<R>
    where
        F: FnOnce(&BTreeMap<Pid, Weak<Process>>) -> R,
    {
        let inner = self.inner.read();
        let inner_ref = inner.as_ref()?;

        Some(op(&inner_ref.processes))
    }

    /// Performs a mutable operation on the inner data.
    ///
    /// If the cgroup node is dead, returns `None`.
    #[must_use]
    fn with_inner_mut<F, R>(&self, op: F) -> Option<R>
    where
        F: FnOnce(&mut BTreeMap<Pid, Weak<Process>>) -> R,
    {
        let mut inner = self.inner.write();
        let inner_ref = inner.as_mut()?;

        Some(op(&mut inner_ref.processes))
    }

    /// Collects all live processes in this cgroup and its descendant cgroups.
    ///
    /// Callers must hold [`CgroupMembership::write_lock`] to prevent concurrent
    /// forks or migrations from escaping the traversal.
    fn collect_subtree_processes(&self, out: &mut Vec<Arc<Process>>) -> Result<()> {
        let inner = self.inner.read();
        let Some(inner_ref) = inner.as_ref() else {
            return Err(Error::IsDead);
        };
        for process in inner_ref.processes.values().filter_map(Weak::upgrade) {
            out.push(process);
        }
        let children: Vec<Arc<CgroupNode>> = {
            let children_guard = self.fields.children_ref().read();
            children_guard
                .values()
                .filter_map(|child| Arc::downcast::<CgroupNode>(child.clone()).ok())
                .collect()
        };
        drop(inner);

        for child in children {
            let _ = child.collect_subtree_processes(out);
        }
        Ok(())
    }

    /// Atomically sends `SIGKILL` to all processes in this cgroup subtree.
    fn kill_subtree(&self) -> Result<()> {
        let _membership = CgroupMembership::write_lock();
        let mut processes = Vec::new();
        self.collect_subtree_processes(&mut processes)?;
        for process in processes {
            process.enqueue_signal(Box::new(KernelSignal::forced(SIGKILL)));
        }
        Ok(())
    }

    /// Freezes (`freeze == true`) or thaws (`freeze == false`) all processes in this cgroup subtree.
    fn set_frozen(&self, freeze: bool) -> Result<()> {
        let _membership = CgroupMembership::write_lock();
        let mut processes = Vec::new();
        self.collect_subtree_processes(&mut processes)?;
        self.frozen.store(freeze, Ordering::Release);
        let sig = if freeze { SIGSTOP } else { SIGCONT };
        for process in processes {
            process.enqueue_signal(Box::new(KernelSignal::forced(sig)));
        }
        self.events_inode.notify_modified();
        Ok(())
    }

    /// Marks this cgroup node as dead.
    ///
    /// This will succeed only if the cgroup node is empty and is alive.
    /// Here, a cgroup node is considered empty if it has no child nodes and no
    /// processes bound to it.
    pub(super) fn mark_as_dead(&self) -> crate::prelude::Result<()> {
        let mut inner = self.inner.write();
        let Some(inner_ref) = inner.as_ref() else {
            return Err(errno!(ENOENT, "the cgroup node is already dead"));
        };

        if !inner_ref.processes.is_empty() {
            return Err(errno!(EBUSY, "the cgroup hierarchy still has processes"));
        }

        let children = self.fields.children_ref().read();
        if !children.is_empty() {
            return Err(errno!(EBUSY, "the cgroup hierarchy still has child groups"));
        }

        *inner = None;
        CGROUP_COUNT.fetch_sub(1, Ordering::Relaxed);
        drop(children);
        drop(inner);
        self.events_inode.remove();

        Ok(())
    }

    /// Verifies that a newly forked process (`CLONE_INTO_CGROUP`) can be bound
    /// directly to this non-root cgroup node under cgroup-v2's
    /// "no internal processes" rule.
    pub(crate) fn check_can_bind_process(
        &self,
        _membership: &CgroupMembership,
    ) -> crate::prelude::Result<()> {
        if !self.controller.active_set().is_empty() {
            return Err(errno!(
                EBUSY,
                "cannot bind a process to a non-root cgroup with active sub-controllers"
            ));
        }
        if self.with_inner(|_| ()).is_none() {
            return Err(errno!(ENODEV, "the target cgroup node has been removed"));
        }
        Ok(())
    }
}

inherit_sys_branch_node!(CgroupSystem, fields, {
    fn is_root(&self) -> bool {
        true
    }

    fn init_parent(&self, _parent: Weak<dyn SysBranchNode>) {
        // This method should be a no-op for `RootNode`.
    }

    fn is_attr_absent(&self, name: &str) -> bool {
        if name.starts_with("cgroup.") {
            false
        } else {
            self.controller.is_attr_absent(name)
        }
    }

    fn read_attr_at(&self, name: &str, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        match name {
            "cgroup.controllers" => {
                writeln!(printer, "{}", SubCtrlSet::all())?;
            }
            "cgroup.procs" => {
                let observer = current!();
                let processes: Vec<_> = pid_table::pid_table_mut().iter_processes().collect();
                for process in processes {
                    if process.cgroup().is_none()
                        && let Some(pid) = process.pid_in(observer.pid_ns())
                    {
                        writeln!(printer, "{}", pid)?;
                    }
                }
            }
            "cgroup.subtree_control" => {
                let active_set = self.controller.active_set();
                writeln!(printer, "{}", active_set)?;
            }
            // TODO: Add support for reading other attributes.
            _ => return self.controller.read_attr_at(name, offset, writer),
        }

        Ok(printer.bytes_written())
    }

    fn write_attr(&self, name: &str, reader: &mut VmReader) -> Result<usize> {
        if reader.remain() == 0 {
            if !self.fields.attr_set().contains(name) || self.is_attr_absent(name) {
                return Err(Error::IsDead);
            }
            return Ok(0);
        }

        match name {
            "cgroup.procs" => {
                let target: Arc<dyn CgroupSysNode> = CgroupSystem::singleton().clone();
                move_process_as_current(&target, reader)
            }
            "cgroup.subtree_control" => {
                let (activate_set, deactivate_set, len) = read_subtree_control_from_reader(reader)?;

                let mut cgroup_guard = CgroupMembership::write_lock();
                for ctrl_type in activate_set.iter_types() {
                    self.controller
                        .activate(ctrl_type, self, None, &mut cgroup_guard)?;
                }
                for ctrl_type in deactivate_set.iter_types() {
                    self.controller
                        .deactivate(ctrl_type, self, &mut cgroup_guard)?;
                }

                Ok(len)
            }
            // TODO: Add support for writing other attributes.
            _ => self.controller.write_attr(name, reader),
        }
    }

    fn perms(&self) -> SysPerms {
        SysPerms::DEFAULT_RW_PERMS
    }

    fn create_child(&self, name: &str) -> Result<Arc<dyn SysObj>> {
        Ok(self.create_cgroup(name, self.perms().into())?)
    }
});

inherit_sys_branch_node!(CgroupNode, fields, {
    fn is_attr_absent(&self, name: &str) -> bool {
        if self.with_inner(|_| ()).is_none() {
            return true;
        }

        if name.starts_with("cgroup.") {
            false
        } else {
            self.controller.is_attr_absent(name)
        }
    }

    fn read_attr_at(&self, name: &str, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        match name {
            "cgroup.controllers" => {
                let active_set = self
                    .cgroup_parent()
                    .ok_or(Error::IsDead)?
                    .controller()
                    .active_set();
                self.with_inner(|_| {
                    writeln!(printer, "{}", active_set)?;

                    Ok::<usize, Error>(printer.bytes_written())
                })
                .ok_or(Error::IsDead)?
            }
            "cgroup.events" => self
                .with_inner(|_| {
                    let res = if self.populated_count.load(Ordering::Relaxed) > 0 {
                        1
                    } else {
                        0
                    };

                    writeln!(printer, "populated {}", res)?;
                    let frozen = usize::from(self.frozen.load(Ordering::Acquire));
                    writeln!(printer, "frozen {}", frozen)?;

                    Ok::<usize, Error>(printer.bytes_written())
                })
                .ok_or(Error::IsDead)?,
            "cgroup.freeze" => self
                .with_inner(|_| {
                    let frozen = usize::from(self.frozen.load(Ordering::Acquire));
                    writeln!(printer, "{}", frozen)?;

                    Ok::<usize, Error>(printer.bytes_written())
                })
                .ok_or(Error::IsDead)?,
            "cgroup.kill" => return Err(Error::PermissionDenied),
            "cgroup.procs" => self
                .with_inner(|processes| {
                    let observer = current!();
                    for process in processes.values().filter_map(Weak::upgrade) {
                        if let Some(pid) = process.pid_in(observer.pid_ns()) {
                            writeln!(printer, "{}", pid)?;
                        }
                    }

                    Ok::<usize, Error>(printer.bytes_written())
                })
                .ok_or(Error::IsDead)?,
            "cgroup.subtree_control" => {
                let active_set = self.controller.active_set();
                self.with_inner(|_| {
                    writeln!(printer, "{}", active_set)?;

                    Ok::<usize, Error>(printer.bytes_written())
                })
                .ok_or(Error::IsDead)?
            }
            // TODO: Add support for reading other attributes.
            _ => self
                // This read may target a stale controller if the cgroup's sub-controllers
                // are being concurrently updated. It is the duty of user-space programs
                // to use proper synchronization to avoid such races.
                .with_inner(|_| self.controller.read_attr_at(name, offset, writer))
                .ok_or(Error::IsDead)?,
        }
    }

    fn write_attr(&self, name: &str, reader: &mut VmReader) -> Result<usize> {
        if reader.remain() == 0 {
            if !self.fields.attr_set().contains(name) || self.is_attr_absent(name) {
                return Err(Error::IsDead);
            }
            return Ok(0);
        }

        match name {
            "cgroup.freeze" => {
                let (content, len) = reader
                    .read_cstring_until_end(MAX_ATTR_SIZE)
                    .map_err(|_| Error::PageFault)?;
                match content.to_str().ok().map(str::trim) {
                    Some("1") => self.set_frozen(true)?,
                    Some("0") => self.set_frozen(false)?,
                    _ => return Err(Error::InvalidOperation),
                }
                Ok(len)
            }
            "cgroup.kill" => {
                let (content, len) = reader
                    .read_cstring_until_end(MAX_ATTR_SIZE)
                    .map_err(|_| Error::PageFault)?;
                let val = content.to_str().ok().map(str::trim);
                if val != Some("1") {
                    return Err(Error::InvalidOperation);
                }
                self.kill_subtree()?;
                Ok(len)
            }
            "cgroup.procs" => {
                let target: Arc<dyn CgroupSysNode> =
                    self.fields.weak_self().upgrade().ok_or(Error::IsDead)?;
                move_process_as_current(&target, reader)
            }
            "cgroup.subtree_control" => {
                let (activate_set, deactivate_set, len) = read_subtree_control_from_reader(reader)?;

                let mut cgroup_guard = CgroupMembership::write_lock();
                let parent_node = self.cgroup_parent().ok_or(Error::IsDead)?;
                let parent_controller = parent_node.controller();

                self.with_inner(|processes| {
                    // According to "no internal processes" rule of cgroupv2, if a non-root
                    // cgroup node has bound processes, it cannot activate any sub-control.
                    //
                    // Reference: <https://man7.org/linux/man-pages/man7/cgroups.7.html>
                    if !processes.is_empty() {
                        return Err(Error::ResourceUnavailable);
                    }

                    for ctrl_type in activate_set.iter_types() {
                        self.controller.activate(
                            ctrl_type,
                            self,
                            Some(parent_controller),
                            &mut cgroup_guard,
                        )?;
                    }
                    for ctrl_type in deactivate_set.iter_types() {
                        self.controller
                            .deactivate(ctrl_type, self, &mut cgroup_guard)?;
                    }

                    Ok(len)
                })
                .ok_or(Error::IsDead)?
            }
            // TODO: Add support for writing other attributes.
            _ => self
                // This write may target a stale controller if the cgroup's sub-controllers
                // are being concurrently updated. It is the duty of user-space programs
                // to use proper synchronization to avoid such races.
                .with_inner(|_| self.controller.write_attr(name, reader))
                .ok_or(Error::IsDead)?,
        }
    }

    fn perms(&self) -> SysPerms {
        SysPerms::DEFAULT_RW_PERMS
    }

    fn create_child(&self, name: &str) -> Result<Arc<dyn SysObj>> {
        Ok(self.create_cgroup(name, self.perms().into())?)
    }
});

fn move_process_as_current(
    target: &Arc<dyn CgroupSysNode>,
    reader: &mut VmReader,
) -> Result<usize> {
    let access = MigrationAccess::current();
    if !may_write_procs(&access, target.as_ref()) {
        return Err(Error::PermissionDenied);
    }
    move_process_from_file(target, reader, &access)
}

fn may_write_procs(access: &MigrationAccess, node: &dyn CgroupSysNode) -> bool {
    let attrs = node.node_attrs();
    let procs = attrs.get("cgroup.procs").unwrap();
    access.may_write(node.permissions().procs_access(procs))
}

pub(super) fn move_process_from_file(
    target: &Arc<dyn CgroupSysNode>,
    reader: &mut VmReader,
    access: &MigrationAccess,
) -> Result<usize> {
    let (content, len) = reader
        .read_cstring_until_end(MAX_ATTR_SIZE)
        .map_err(|_| Error::PageFault)?;
    let pid = content
        .to_str()
        .ok()
        .and_then(|string| string.trim().parse::<Pid>().ok())
        .ok_or(Error::InvalidOperation)?;
    with_process_cgroup_locked(pid, |process, membership| {
        let source: Arc<dyn CgroupSysNode> = match process.cgroup().get() {
            Some(group) => group.clone(),
            None => CgroupSystem::singleton().clone(),
        };
        let ancestor = common_ancestor(source, target.clone())?;
        // A delegated subtree cannot import or export a process through an
        // ancestor whose cgroup.procs the opener cannot write.
        if !may_write_procs(access, ancestor.as_ref()) {
            return Err(Error::PermissionDenied);
        }
        if let Some(node) = target.as_any().downcast_ref::<CgroupNode>() {
            membership.move_process_to_node(process, node)
        } else {
            membership.move_process_to_root(&process);
            Ok(())
        }
    })?;
    Ok(len)
}

fn common_ancestor(
    mut source: Arc<dyn CgroupSysNode>,
    mut target: Arc<dyn CgroupSysNode>,
) -> Result<Arc<dyn CgroupSysNode>> {
    while source.depth() > target.depth() {
        source = source.cgroup_parent().ok_or(Error::IsDead)?;
    }
    while target.depth() > source.depth() {
        target = target.cgroup_parent().ok_or(Error::IsDead)?;
    }
    while source.id() != target.id() {
        source = source.cgroup_parent().ok_or(Error::IsDead)?;
        target = target.cgroup_parent().ok_or(Error::IsDead)?;
    }
    Ok(source)
}

/// A helper function to safely perform an operation on a process's cgroup.
///
/// The given `pid` means the PID of the target process. A PID of 0 refers to the
/// current process.
///
/// Returns `Error::InvalidOperation` if the PID is not found or if the target
/// process is a zombie.
fn with_process_cgroup_locked<F>(pid: Pid, op: F) -> Result<()>
where
    F: FnOnce(Arc<Process>, &mut CgroupMembership) -> Result<()>,
{
    let process = if pid == 0 {
        current!()
    } else {
        current!()
            .pid_ns()
            .process_of_vpid(pid)
            .ok_or(Error::InvalidOperation)?
    };

    let mut cgroup_guard = CgroupMembership::write_lock();
    if process.status().is_zombie() {
        return Err(Error::InvalidOperation);
    }

    op(process, &mut cgroup_guard)
}

/// Reads the actions for sub-control from the given reader.
///
/// Returns the sets of controllers to be activated and deactivated,
/// along with the number of bytes read. The two sets will not overlap.
fn read_subtree_control_from_reader(
    reader: &mut VmReader,
) -> Result<(SubCtrlSet, SubCtrlSet, usize)> {
    let (content, len) = reader
        .read_cstring_until_end(MAX_ATTR_SIZE)
        .map_err(|_| Error::PageFault)?;
    let content = content.to_str().map_err(|_| Error::InvalidOperation)?;

    let mut activate_set = SubCtrlSet::empty();
    let mut deactivate_set = SubCtrlSet::empty();

    let actions = content.split_whitespace();
    for action in actions {
        if action.len() < 2 {
            return Err(Error::InvalidOperation);
        }

        match action.chars().next() {
            Some('+') => {
                let ctrl_type = SubCtrlType::from_str(&action[1..])?;
                activate_set.add_type(ctrl_type);
                deactivate_set.remove_type(ctrl_type);
            }
            Some('-') => {
                let ctrl_type = SubCtrlType::from_str(&action[1..])?;
                deactivate_set.add_type(ctrl_type);
                activate_set.remove_type(ctrl_type);
            }
            _ => return Err(Error::InvalidOperation),
        };
    }

    Ok((activate_set, deactivate_set, len))
}

/// A trait that abstracts over different types of cgroup nodes (`CgroupNode`, `CgroupSystem`)
/// to provide a common API for controller logics.
pub(crate) trait CgroupSysNode: SysBranchNode {
    fn controller(&self) -> &Controller;

    fn permissions(&self) -> &CgroupPermissions;

    fn depth(&self) -> usize;

    fn create_cgroup(&self, name: &str, mode: InodeMode) -> Result<Arc<CgroupNode>>;

    fn cgroup_parent(&self) -> Option<Arc<dyn CgroupSysNode>> {
        let parent = self.parent()?;
        if parent.is_root() {
            Some(Arc::downcast::<CgroupSystem>(parent).unwrap())
        } else {
            Some(Arc::downcast::<CgroupNode>(parent).unwrap())
        }
    }
}

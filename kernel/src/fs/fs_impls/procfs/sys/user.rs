// SPDX-License-Identifier: MPL-2.0

use super::kernel::overflow::ConstIntSysctlFileOps;
use crate::{
    fs::{
        file::{InodeType, mkmod},
        procfs::{
            ProcDir, StaticEntry,
            template::{
                ProcDirOps, ReaddirEntry, listed_entries_from_table, lookup_child_from_table,
                visit_listed_entries,
            },
        },
        vfs::inode::Inode,
    },
    prelude::*,
};

/// Represents `/proc/sys/user` (namespace limit sysctls queried by `bubblewrap` / containers).
pub struct UserDirOps;

impl UserDirOps {
    pub fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(Self, parent, mkmod!(a+rx))
    }

    const STATIC_ENTRIES: &'static [StaticEntry] = &[
        (
            "max_cgroup_namespaces",
            InodeType::File,
            ConstIntSysctlFileOps::max_namespaces_inode,
        ),
        (
            "max_ipc_namespaces",
            InodeType::File,
            ConstIntSysctlFileOps::max_namespaces_inode,
        ),
        (
            "max_mnt_namespaces",
            InodeType::File,
            ConstIntSysctlFileOps::max_namespaces_inode,
        ),
        (
            "max_net_namespaces",
            InodeType::File,
            ConstIntSysctlFileOps::max_namespaces_inode,
        ),
        (
            "max_pid_namespaces",
            InodeType::File,
            ConstIntSysctlFileOps::max_namespaces_inode,
        ),
        (
            "max_time_namespaces",
            InodeType::File,
            ConstIntSysctlFileOps::max_namespaces_inode,
        ),
        (
            "max_user_namespaces",
            InodeType::File,
            ConstIntSysctlFileOps::max_namespaces_inode,
        ),
        (
            "max_uts_namespaces",
            InodeType::File,
            ConstIntSysctlFileOps::max_namespaces_inode,
        ),
    ];
}

impl ProcDirOps for UserDirOps {
    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        if let Some(child) = lookup_child_from_table(name, Self::STATIC_ENTRIES, |f| {
            (f)(this_dir.this_weak().clone())
        }) {
            return Ok(child);
        }

        return_errno_with_message!(Errno::ENOENT, "the file does not exist");
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        visit_listed_entries(
            offset,
            listed_entries_from_table(Self::STATIC_ENTRIES),
            visit_fn,
        )
    }
}

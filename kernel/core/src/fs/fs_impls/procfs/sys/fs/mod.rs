// SPDX-License-Identifier: MPL-2.0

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

mod file_limits;
mod inotify;
mod mqueue;
mod pipe_max_size;
mod protected_links;

/// Represents the inode at `/proc/sys/fs`.
pub(super) struct FsDirOps;

impl FsDirOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        // Reference:
        // <https://elixir.bootlin.com/linux/v6.16.5/source/fs/file_table.c#L139>
        // <https://elixir.bootlin.com/linux/v6.16.5/source/fs/proc/proc_sysctl.c#L978>
        ProcDir::new(Self, parent, mkmod!(a+rx))
    }

    const STATIC_ENTRIES: &'static [StaticEntry] = &[
        ("inotify", InodeType::Dir, inotify::InotifyDirOps::new_inode),
        ("mqueue", InodeType::Dir, mqueue::QueueLimitsDir::new_inode),
        ("nr_open", InodeType::File, file_limits::nr_open),
        ("file-max", InodeType::File, file_limits::file_max),
        ("file-nr", InodeType::File, file_limits::file_nr),
        (
            "pipe-max-size",
            InodeType::File,
            pipe_max_size::PipeMaxSizeFileOps::new_inode,
        ),
        (
            "protected_hardlinks",
            InodeType::File,
            protected_links::ProtectedLinksFileOps::hardlinks_inode,
        ),
        (
            "protected_symlinks",
            InodeType::File,
            protected_links::ProtectedLinksFileOps::symlinks_inode,
        ),
    ];
}

impl ProcDirOps for FsDirOps {
    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        if let Some(child) = lookup_child_from_table(name, Self::STATIC_ENTRIES, |f| {
            (f)(this_dir.this_weak().clone())
        }) {
            return Ok(child);
        }

        Err(errno!(ENOENT, "the file does not exist"))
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

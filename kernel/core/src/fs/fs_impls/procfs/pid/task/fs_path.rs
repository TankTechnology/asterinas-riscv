// SPDX-License-Identifier: MPL-2.0

//! Magic links to a task's working and root directories.

use super::TidDirOps;
use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcSym, ProcSymOps},
        vfs::inode::{Inode, SymbolicLink},
    },
    prelude::*,
    process::posix_thread::{AsPosixThread, alien_access::AlienAccessMode},
    thread::Thread,
};

enum FsPathKind {
    Cwd,
    Root,
}

pub(super) struct FsPathSymOps {
    dir: TidDirOps,
    kind: FsPathKind,
}

impl FsPathSymOps {
    pub(super) fn new_cwd_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        Self::new_inode(dir, parent, FsPathKind::Cwd)
    }

    pub(super) fn new_root_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        Self::new_inode(dir, parent, FsPathKind::Root)
    }

    fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>, kind: FsPathKind) -> Arc<dyn Inode> {
        ProcSym::new(
            Self {
                dir: dir.clone(),
                kind,
            },
            parent,
            mkmod!(a+rwx),
        )
    }
}

impl ProcSymOps for FsPathSymOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.dir.thread()
    }

    fn read_link(&self) -> Result<SymbolicLink> {
        let thread = self
            .dir
            .thread()
            .ok_or_else(|| errno!(ESRCH, "the task no longer exists"))?;
        if thread.is_exited() {
            return Err(errno!(ENOENT, "the task has exited"));
        }
        let target = thread.as_posix_thread().unwrap();
        target
            .check_alien_access_from(
                current_thread!().as_posix_thread().unwrap(),
                AlienAccessMode::READ_WITH_FS_CREDS,
            )
            .map_err(|_| errno!(EACCES, "alien access is denied"))?;
        let fs = target.read_fs();
        let resolver = fs
            .as_ref()
            .ok_or_else(|| errno!(ESRCH, "the task has exited"))?
            .resolver()
            .read();
        let path = match self.kind {
            FsPathKind::Cwd => resolver.cwd(),
            FsPathKind::Root => resolver.root(),
        };
        // A path object preserves magic-link semantics across renames and
        // the reader's chroot; returning a pathname string would not.
        Ok(SymbolicLink::Path(path.clone()))
    }
}

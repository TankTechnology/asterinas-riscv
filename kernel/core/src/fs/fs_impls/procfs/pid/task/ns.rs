// SPDX-License-Identifier: MPL-2.0

use crate::{
    fs::{
        file::{InodeType, mkmod},
        procfs::{
            pid::TidDirOps,
            template::{
                ListedEntry, ProcDir, ProcDirOps, ProcSym, ProcSymOps, ReaddirEntry,
                visit_listed_entries,
            },
        },
        pseudofs::NsCommonOps,
        vfs::{
            inode::{Inode, RevalidationPolicy, SymbolicLink},
            path::Path,
        },
    },
    prelude::*,
    process::{
        Process,
        posix_thread::{AsPosixThread, alien_access::AlienAccessMode},
    },
    thread::Thread,
};

/// Represents the inode at `/proc/[pid]/task/[tid]/ns` (and also `/proc/[pid]/ns`).
pub(super) struct NsDirOps {
    dir: TidDirOps,
}

impl NsDirOps {
    /// Creates a new directory inode for the `ns` directory.
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(
            Self { dir: dir.clone() },
            parent,
            // Reference: <https://elixir.bootlin.com/linux/v6.18/source/fs/proc/base.c#L3321>
            mkmod!(u+r, a+x),
        )
    }
}

#[derive(Clone, Copy)]
enum NsEntry {
    Cgroup,
    Ipc,
    Mnt,
    Net,
    Pid,
    PidForChildren,
    Time,
    TimeForChildren,
    User,
    Uts,
}

impl NsEntry {
    const ALL: &[(&str, Self)] = &[
        ("cgroup", Self::Cgroup),
        ("ipc", Self::Ipc),
        ("mnt", Self::Mnt),
        ("net", Self::Net),
        ("pid", Self::Pid),
        ("pid_for_children", Self::PidForChildren),
        ("time", Self::Time),
        ("time_for_children", Self::TimeForChildren),
        ("user", Self::User),
        ("uts", Self::Uts),
    ];

    /// Resolve against the task each time. A procfs symlink held across setns or
    /// exit follows the task; opening the namespace itself pins that namespace.
    fn path(self, thread: &Thread, process: &Process) -> Result<Path> {
        let proxy = || {
            thread
                .as_posix_thread()
                .unwrap()
                .ns_proxy()
                .lock()
                .clone()
                .ok_or_else(|| errno!(ENOENT, "the thread has exited"))
        };
        match self {
            Self::Pid => Ok(process.pid_ns().get_path()),
            Self::User => Ok(process.user_ns().lock().get_path()),
            Self::Cgroup => Ok(proxy()?.cgroup_ns().get_path()),
            Self::Ipc => Ok(proxy()?.ipc_ns().get_path()),
            Self::Mnt => Ok(proxy()?.mnt_ns().get_path()),
            Self::Net => Ok(proxy()?.net_ns().get_path()),
            Self::PidForChildren => {
                let proxy = proxy()?;
                let ns = proxy.pid_ns_for_children();
                if !ns.has_init() {
                    return Err(errno!(ENOENT));
                }
                Ok(ns.get_path())
            }
            Self::Time => Ok(proxy()?.time_ns().get_path()),
            Self::TimeForChildren => Ok(proxy()?.time_ns_for_children().get_path()),
            Self::Uts => Ok(proxy()?.uts_ns().get_path()),
        }
    }

    fn available(self, has_proxy: bool) -> bool {
        has_proxy || matches!(self, Self::User | Self::Pid)
    }
}

impl ProcDirOps for NsDirOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.dir.thread()
    }

    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        let (_, entry) = NsEntry::ALL
            .iter()
            .find(|(label, _)| *label == name)
            .ok_or_else(|| errno!(ENOENT, "the file does not exist"))?;
        let thread = self
            .dir
            .thread()
            .ok_or_else(|| errno!(ESRCH, "the thread does not exist"))?;
        if !entry.available(
            thread
                .as_posix_thread()
                .unwrap()
                .ns_proxy()
                .lock()
                .is_some(),
        ) {
            return Err(errno!(ENOENT, "the thread has exited"));
        }
        Ok(ProcSym::new(
            NsSymOps {
                dir: self.dir.clone(),
                entry: *entry,
            },
            this_dir.this_weak().clone(),
            mkmod!(a+rwx),
        ))
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        let thread = self
            .dir
            .thread()
            .ok_or_else(|| errno!(ENOENT, "the thread does not exist"))?;
        let has_proxy = thread
            .as_posix_thread()
            .unwrap()
            .ns_proxy()
            .lock()
            .is_some();
        let entries = NsEntry::ALL
            .iter()
            .filter(|(_, entry)| entry.available(has_proxy))
            .map(|(name, _)| ListedEntry::new(*name, InodeType::SymLink));
        visit_listed_entries(offset, entries, visit_fn)
    }

    fn revalidation_policy(&self) -> RevalidationPolicy {
        RevalidationPolicy::REVALIDATE_EXISTS
    }

    fn revalidate_exists(&self, _name: &str, child: &dyn Inode) -> bool {
        let Some(sym) = child.downcast_ref::<ProcSym<NsSymOps>>() else {
            return false;
        };
        let Some(thread) = self.dir.thread() else {
            return false;
        };
        let has_proxy = thread
            .as_posix_thread()
            .unwrap()
            .ns_proxy()
            .lock()
            .is_some();
        sym.inner().entry.available(has_proxy)
    }
}

/// Represents a namespace magic link under the task's procfs directory.
struct NsSymOps {
    dir: TidDirOps,
    entry: NsEntry,
}

impl ProcSymOps for NsSymOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.dir.thread()
    }

    fn read_link(&self) -> Result<SymbolicLink> {
        let (thread, process) = self
            .dir
            .thread_and_process()
            .ok_or_else(|| errno!(ENOENT, "the thread does not exist"))?;
        thread
            .as_posix_thread()
            .unwrap()
            .check_alien_access_from(
                current_thread!().as_posix_thread().unwrap(),
                AlienAccessMode::READ_WITH_FS_CREDS,
            )
            .map_err(|_| errno!(EACCES, "alien access is denied"))?;
        Ok(SymbolicLink::Path(self.entry.path(&thread, &process)?))
    }
}

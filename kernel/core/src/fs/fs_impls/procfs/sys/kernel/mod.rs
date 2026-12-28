// SPDX-License-Identifier: MPL-2.0

#![short_vis_path::add(procfs)]

use crate::{
    fs::{
        file::{InodeType, mkmod},
        procfs::{
            ProcDir, StaticEntry,
            sys::kernel::{
                asterinas_reboot_watchdog::AsterinasRebootWatchdogFileOps,
                cap_last_cap::CapLastCapFileOps,
                dmesg_restrict::DmesgRestrictFileOps,
                overflow_gid::OverflowGidFileOps,
                overflow_uid::OverflowUidFileOps,
                pid_max::PidMaxFileOps,
                random::RandomDirOps,
                tainted::TaintedFileOps,
                uts::{DomainnameFileOps, HostnameFileOps, OsReleaseFileOps, VersionFileOps},
                yama::YamaDirOps,
            },
            template::{
                ListedEntry, ProcDirOps, ReaddirEntry, listed_entries_from_table,
                lookup_child_from_table, visit_listed_entries,
            },
        },
        vfs::inode::Inode,
    },
    prelude::*,
    security::lsm::is_yama_enabled,
};

mod asterinas_rcu;
mod asterinas_reboot_watchdog;
mod asterinas_tlb_flush_stats;
mod cap_last_cap;
mod core_pattern;
mod dmesg_restrict;
mod msg;
mod overflow_gid;
mod overflow_uid;
mod perf_policy;
mod pid_max;
mod random;
mod sem;
mod shm;
mod tainted;
mod uts;
mod yama;

/// Represents the inode at `/proc/sys/kernel`.
pub(in procfs) struct KernelDirOps;

impl KernelDirOps {
    pub(in procfs) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        // Reference:
        // <https://elixir.bootlin.com/linux/v6.16.5/source/kernel/sysctl.c#L1765>
        // <https://elixir.bootlin.com/linux/v6.16.5/source/fs/proc/proc_sysctl.c#L978>
        ProcDir::new(Self, parent, mkmod!(a+rx))
    }

    const STATIC_ENTRIES: &'static [StaticEntry] = &[
        (
            "asterinas_tlb_flush_stats",
            InodeType::File,
            asterinas_tlb_flush_stats::FlushStatsFileOps::new_inode,
        ),
        (
            "asterinas_rcu",
            InodeType::File,
            asterinas_rcu::RcuFileOps::new_inode,
        ),
        (
            "perf_event_paranoid",
            InodeType::File,
            perf_policy::PerfPolicy::new_inode,
        ),
        (
            "core_pattern",
            InodeType::File,
            core_pattern::CorePatternFileOps::new_inode,
        ),
        ("shm_next_id", InodeType::File, shm::NextIdFile::new_inode),
        ("shmmax", InodeType::File, shm::ShmLimitFileOps::max_inode),
        ("shmall", InodeType::File, shm::ShmLimitFileOps::all_inode),
        ("shmmni", InodeType::File, shm::ShmLimitFileOps::mni_inode),
        (
            "msgmax",
            InodeType::File,
            msg::MessageLimitFileOps::max_inode,
        ),
        (
            "msgmnb",
            InodeType::File,
            msg::MessageLimitFileOps::capacity_inode,
        ),
        (
            "msgmni",
            InodeType::File,
            msg::MessageLimitFileOps::count_inode,
        ),
        (
            "msg_next_id",
            InodeType::File,
            msg::MessageLimitFileOps::next_id_inode,
        ),
        ("sem", InodeType::File, sem::SemLimitsFileOps::new_inode),
        (
            "asterinas_reboot_watchdog",
            InodeType::File,
            AsterinasRebootWatchdogFileOps::new_inode,
        ),
        (
            "cap_last_cap",
            InodeType::File,
            CapLastCapFileOps::new_inode,
        ),
        ("domainname", InodeType::File, DomainnameFileOps::new_inode),
        ("hostname", InodeType::File, HostnameFileOps::new_inode),
        ("osrelease", InodeType::File, OsReleaseFileOps::new_inode),
        (
            "overflowgid",
            InodeType::File,
            OverflowGidFileOps::new_inode,
        ),
        (
            "overflowuid",
            InodeType::File,
            OverflowUidFileOps::new_inode,
        ),
        ("pid_max", InodeType::File, PidMaxFileOps::new_inode),
        ("random", InodeType::Dir, RandomDirOps::new_inode),
        (
            "dmesg_restrict",
            InodeType::File,
            DmesgRestrictFileOps::new_inode,
        ),
        ("tainted", InodeType::File, TaintedFileOps::new_inode),
        ("version", InodeType::File, VersionFileOps::new_inode),
    ];
}

impl ProcDirOps for KernelDirOps {
    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        if let Some(child) = lookup_child_from_table(name, Self::STATIC_ENTRIES, |f| {
            (f)(this_dir.this_weak().clone())
        }) {
            return Ok(child);
        }

        if name == "yama" && is_yama_enabled() {
            return Ok(YamaDirOps::new_inode(this_dir.this_weak().clone()));
        }

        Err(errno!(ENOENT, "the file does not exist"))
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        let yama_entry = is_yama_enabled().then(|| ListedEntry::new("yama", InodeType::Dir));

        visit_listed_entries(
            offset,
            listed_entries_from_table(Self::STATIC_ENTRIES).chain(yama_entry),
            visit_fn,
        )
    }
}

// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use super::TidDirOps;
use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, PerOpenFileOps, StatusFlags, mkmod},
        procfs::template::{ProcFile, ProcFileOps, ProcFileOpsByHandle},
        vfs::inode::{FileOps, Inode},
    },
    prelude::*,
    process::{
        ResourceType, UserNamespace,
        posix_thread::{AsPosixThread, SleepingState},
        signal::{PollHandle, Pollable},
    },
    thread::Thread,
    vm::{
        perms::VmPerms,
        vmar::{RssType, VMAR_CAP_ADDR, VMAR_LOWEST_ADDR},
    },
};

/// Represents the inode at `/proc/[pid]/task/[tid]/status` (and also `/proc/[pid]/status`).
/// See <https://elixir.bootlin.com/linux/v6.16.5/source/fs/proc/array.c#L148>.
/// FIXME: Some fields are not implemented yet.
///
/// Fields:
/// - Name:   The name of the process.
/// - State:  The current state of the process (e.g., R for running, S for sleeping).
/// - Tgid:   The Thread Group ID, which is the same as the process ID for the main thread.
/// - Pid:    The process ID.
/// - PPid:   The parent process ID.
/// - TracerPid: The PID of the process tracing this process, or 0 if not being traced.
/// - Uid:    Real, effective, saved set, and filesystem UIDs.
/// - Gid:    Real, effective, saved set, and filesystem GIDs.
/// - FDSize: The number of file descriptor slots currently allocated.
/// - Groups: Supplementary group IDs.
/// - VmPeak: Peak virtual memory size.
/// - VmSize: Current virtual memory size.
/// - VmLck:  Locked memory size.
/// - VmPin:  Pinned memory size.
/// - VmHWM:  Peak resident set size ("high water mark").
/// - VmRSS:  Resident set size.
/// - VmData: Size of data segment.
/// - VmStk:  Size of stack segment.
/// - VmExe:  Size of text segment.
/// - VmLib:  Shared library code size.
/// - VmPTE:  Page table entries size.
/// - VmSwap: Swapped-out virtual memory size by anonymous private pages.
/// - Threads: Number of threads in this process.
/// - SigQ:   Current signal queue size and limit.
/// - SigPnd: Threads pending signals.
/// - ShdPnd: Shared pending signals.
/// - SigBlk: Blocked signals.
/// - SigIgn: Ignored signals.
/// - SigCgt: Caught signals.
/// - CapInh: Inheritable capabilities.
/// - CapPrm: Permitted capabilities.
/// - CapEff: Effective capabilities.
/// - CapBnd: Bounding set.
/// - CapAmb: Ambient capabilities.
/// - Seccomp: Seccomp mode.
/// - Cpus_allowed: CPUs allowed for this process.
/// - Cpus_allowed_list: List of CPUs allowed for this process.
/// - Mems_allowed: Memory nodes allowed for this process.
/// - Mems_allowed_list: List of memory nodes allowed for this process.
/// - voluntary_ctxt_switches: Number of voluntary context switches.
/// - nonvoluntary_ctxt_switches: Number of nonvoluntary context switches.
pub(super) struct StatusFileOps(TidDirOps);

impl StatusFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        // Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/fs/proc/base.c#L3326>
        ProcFile::new(Self(dir.clone()), parent, mkmod!(a+r))
    }
}

impl ProcFileOpsByHandle for StatusFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn open(&self, _access: AccessMode, _flags: StatusFlags) -> Result<Box<dyn PerOpenFileOps>> {
        let user_ns = current!().user_ns().lock().clone();
        Ok(Box::new(StatusHandle(self.0.clone(), user_ns)))
    }
}

struct StatusHandle(TidDirOps, Arc<UserNamespace>);

impl Pollable for StatusHandle {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl PerOpenFileOps for StatusHandle {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }
    fn is_offset_aware(&self) -> bool {
        true
    }
}

impl FileOps for StatusHandle {
    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _flags: StatusFlags,
    ) -> Result<usize> {
        return Err(errno!(EPERM));
    }

    fn read_at(&self, offset: usize, writer: &mut VmWriter, _flags: StatusFlags) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);

        let Some((thread, process)) = self.0.thread_and_process() else {
            return Err(errno!(ESRCH, "the thread or the process does not exist"));
        };
        let posix_thread = thread.as_posix_thread().unwrap();
        let credentials = posix_thread.credentials();

        // According to the Linux implementation, a process's `/proc/<pid>/status`
        // is exactly the same as its main thread's `/proc/<pid>/task/<pid>/status`.
        //
        // Reference:
        // <https://elixir.bootlin.com/linux/v6.16.5/source/fs/proc/base.c#L3326>
        // <https://elixir.bootlin.com/linux/v6.16.5/source/fs/proc/base.c#L3675>

        writeln!(
            printer,
            "Name:\t{}",
            posix_thread
                .thread_name()
                .lock()
                .as_cstr()
                .to_string_lossy()
        )?;

        let state = if thread.is_exited() {
            "Z (zombie)"
        } else {
            match posix_thread.sleeping_state() {
                SleepingState::Running => "R (running)",
                SleepingState::Interruptible => "S (sleeping)",
                SleepingState::Uninterruptible => "D (disk sleep)",
                SleepingState::StopBySignal => "T (stopped)",
                SleepingState::StopByPtrace => "t (tracing stop)",
            }
        };
        writeln!(printer, "State:\t{}", state)?;

        writeln!(
            printer,
            "Tgid:\t{}",
            process.pid_in(&self.0.pid_ns).unwrap_or(0)
        )?;
        writeln!(
            printer,
            "Pid:\t{}",
            posix_thread.tid_in(&process, &self.0.pid_ns).unwrap_or(0)
        )?;
        writeln!(printer, "PPid:\t{}", process.ppid_in(&self.0.pid_ns))?;
        // Linux lists identifiers from the proc mount's PID namespace inward.
        let mut levels = Vec::new();
        let mut level = process.pid_ns();
        while !Arc::ptr_eq(level, &self.0.pid_ns) {
            levels.push(level);
            level = level.parent_ns().ok_or(Errno::ESRCH)?;
        }
        for (name, is_thread) in [("NStgid", false), ("NSpid", true)] {
            write!(printer, "{name}:")?;
            for ns in core::iter::once(level).chain(levels.iter().rev().copied()) {
                let id = if is_thread {
                    posix_thread.tid_in(&process, ns)
                } else {
                    process.pid_in(ns)
                };
                write!(printer, "\t{}", id.ok_or(Errno::ESRCH)?)?;
            }
            writeln!(printer)?;
        }
        writeln!(
            printer,
            "TracerPid:\t{}",
            posix_thread
                .tracer()
                .and_then(|tracer| {
                    let tracer = tracer.as_posix_thread().unwrap();
                    tracer.tid_in(&tracer.process(), &self.0.pid_ns)
                })
                .unwrap_or(0)
        )?;

        let reader_ns = &self.1;
        writeln!(
            printer,
            "Uid:\t{}\t{}\t{}\t{}",
            u32::from(reader_ns.map_kuid(credentials.ruid())),
            u32::from(reader_ns.map_kuid(credentials.euid())),
            u32::from(reader_ns.map_kuid(credentials.suid())),
            u32::from(reader_ns.map_kuid(credentials.fsuid())),
        )?;
        writeln!(
            printer,
            "Gid:\t{}\t{}\t{}\t{}",
            u32::from(reader_ns.map_kgid(credentials.rgid())),
            u32::from(reader_ns.map_kgid(credentials.egid())),
            u32::from(reader_ns.map_kgid(credentials.sgid())),
            u32::from(reader_ns.map_kgid(credentials.fsgid())),
        )?;

        writeln!(
            printer,
            "FDSize:\t{}",
            posix_thread
                .file_table()
                .lock()
                .as_ref()
                .map(|file_table| file_table.read().len())
                .unwrap_or(0)
        )?;

        if let Some(vmar_ref) = process.lock_vmar().as_ref() {
            let (vsize, peak) = vmar_ref.mapped_size_and_peak();
            let locked = vmar_ref.get_locked_size() / 1024;
            let anon = vmar_ref.get_rss_counter(RssType::Anon) * (PAGE_SIZE / 1024);
            let file = vmar_ref.get_rss_counter(RssType::File) * (PAGE_SIZE / 1024);
            let rss = anon + file;
            writeln!(
                printer,
                "VmPeak:\t{} kB\nVmSize:\t{} kB\nVmLck:\t{} kB\nVmHWM:\t{} kB\nVmRSS:\t{} kB\nRssAnon:\t{} kB\nRssFile:\t{} kB\nVmSwap:\t0 kB",
                peak / 1024,
                vsize / 1024,
                locked,
                vmar_ref.peak_rss_pages() * (PAGE_SIZE / 1024),
                rss,
                anon,
                file
            )?;
        }

        writeln!(
            printer,
            "Threads:\t{}",
            process.tasks().lock().as_slice().len()
        )?;

        let (thread_pending, shared_pending) = posix_thread.pending_signal_sets();
        writeln!(printer, "SigPnd:\t{:016x}", thread_pending)?;
        writeln!(printer, "ShdPnd:\t{:016x}", shared_pending)?;
        writeln!(printer, "SigBlk:\t{:016x}", posix_thread.sig_mask())?;

        writeln!(
            printer,
            "CapInh:\t{:016x}",
            credentials.inheritable_capset().bits()
        )?;
        writeln!(
            printer,
            "CapPrm:\t{:016x}",
            credentials.permitted_capset().bits()
        )?;
        writeln!(
            printer,
            "CapEff:\t{:016x}",
            credentials.effective_capset().bits()
        )?;
        writeln!(
            printer,
            "CapBnd:\t{:016x}",
            credentials.bounding_capset().bits()
        )?;
        writeln!(
            printer,
            "CapAmb:\t{:016x}",
            credentials.ambient_capset().bits()
        )?;

        writeln!(
            printer,
            "NoNewPrivs:\t{}",
            u8::from(credentials.no_new_privs())
        )?;
        writeln!(printer, "Seccomp:\t{}", posix_thread.seccomp_mode())?;

        let usage = posix_thread.usage.snapshot();
        writeln!(printer, "voluntary_ctxt_switches:\t{}", usage.voluntary)?;
        writeln!(
            printer,
            "nonvoluntary_ctxt_switches:\t{}",
            usage.involuntary
        )?;

        Ok(printer.bytes_written())
    }
}

/// The process-wide limits shared by all threads, in Linux resource order.
pub(super) struct LimitsFileOps(TidDirOps);

impl LimitsFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone()), parent, mkmod!(a+r))
    }
}

impl ProcFileOps for LimitsFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let process = self.0.process().ok_or(Errno::ESRCH)?;
        let mut out = VmPrinter::new_skip(writer, offset);
        writeln!(
            out,
            "{:<25} {:<20} {:<20} {:<10}",
            "Limit", "Soft Limit", "Hard Limit", "Units"
        )?;
        for (resource, name, unit) in [
            (ResourceType::RLIMIT_CPU, "Max cpu time", "seconds"),
            (ResourceType::RLIMIT_FSIZE, "Max file size", "bytes"),
            (ResourceType::RLIMIT_DATA, "Max data size", "bytes"),
            (ResourceType::RLIMIT_STACK, "Max stack size", "bytes"),
            (ResourceType::RLIMIT_CORE, "Max core file size", "bytes"),
            (ResourceType::RLIMIT_RSS, "Max resident set", "bytes"),
            (ResourceType::RLIMIT_NPROC, "Max processes", "processes"),
            (ResourceType::RLIMIT_NOFILE, "Max open files", "files"),
            (ResourceType::RLIMIT_MEMLOCK, "Max locked memory", "bytes"),
            (ResourceType::RLIMIT_AS, "Max address space", "bytes"),
            (ResourceType::RLIMIT_LOCKS, "Max file locks", "locks"),
            (
                ResourceType::RLIMIT_SIGPENDING,
                "Max pending signals",
                "signals",
            ),
            (ResourceType::RLIMIT_MSGQUEUE, "Max msgqueue size", "bytes"),
            (ResourceType::RLIMIT_NICE, "Max nice priority", ""),
            (ResourceType::RLIMIT_RTPRIO, "Max realtime priority", ""),
            (ResourceType::RLIMIT_RTTIME, "Max realtime timeout", "us"),
        ] {
            let limits = process
                .resource_limits()
                .get_rlimit(resource)
                .get_raw_rlimit();
            write!(out, "{name:<25} ")?;
            for value in [limits.cur, limits.max] {
                if value == u64::MAX {
                    write!(out, "{:<20} ", "unlimited")?;
                } else {
                    write!(out, "{value:<20} ")?;
                }
            }
            writeln!(out, "{unit:<10}")?;
        }
        Ok(out.bytes_written())
    }
}

/// Page counts shared by /proc/<pid>/statm and its per-thread counterpart.
pub(super) struct StatmFileOps(TidDirOps);

impl StatmFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir.clone()), parent, mkmod!(a+r))
    }
}

impl ProcFileOps for StatmFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let process = self.0.process().ok_or(Errno::ESRCH)?;
        let mut out = VmPrinter::new_skip(writer, offset);
        let (size, resident, shared, text, data) = {
            let guard = process.lock_vmar();
            let Some(vmar) = guard.as_ref() else {
                drop(guard);
                writeln!(out, "0 0 0 0 0 0 0")?;
                return Ok(out.bytes_written());
            };
            let file = vmar.get_rss_counter(RssType::File);
            let anon = vmar.get_rss_counter(RssType::Anon);
            let code = vmar.process_vm().code_range();
            let text = code
                .end
                .div_ceil(PAGE_SIZE)
                .saturating_sub(code.start / PAGE_SIZE);

            // Include the stack and private writable mappings in the data column.
            // Use the same mapping snapshot for both virtual page counts.
            let mappings = vmar.query(VMAR_LOWEST_ADDR..VMAR_CAP_ADDR);
            let mut total = 0;
            let mut data = 0;
            for mapping in mappings.iter() {
                let pages = mapping.map_size() / PAGE_SIZE;
                total += pages;
                if !mapping.is_shared()
                    && mapping.perms().contains(VmPerms::WRITE)
                    && !mapping.perms().contains(VmPerms::EXEC)
                {
                    data += pages;
                }
            }
            (total, anon + file, file, text, data)
        };
        // Linux retains the obsolete library and dirty columns as zeros.
        writeln!(out, "{size} {resident} {shared} {text} 0 {data} 0")?;
        Ok(out.bytes_written())
    }
}

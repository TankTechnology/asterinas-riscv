use ostd::mm::VmIo;

// SPDX-License-Identifier: MPL-2.0

use core::fmt::Display;


use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, CreationFlags, FileCommon, FileLike, StatusFlags, file_table::FdFlags},
        pseudofs::PidfdFs,
    },
    util::ioctl::RawIoctl,
    prelude::*,
    process::{
        Process,
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable},
    },
};

pub(crate) struct PidFile {
    process: Weak<Process>,
    common: FileCommon,
}

impl Debug for PidFile {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let pid = self.process.upgrade().map_or(u32::MAX, |p| p.pid());
        f.debug_struct("PidFile")
            .field("process", &pid)
            .field("is_nonblocking", &self.common.is_nonblocking())
            .finish_non_exhaustive()
    }
}

impl PidFile {
    pub(crate) fn new(process: Arc<Process>, is_nonblocking: bool) -> Self {
        let pseudo_path = PidfdFs::new_path(|_| "anon_inode:[pidfd]".to_string());
        let status_flags = if is_nonblocking {
            StatusFlags::O_NONBLOCK
        } else {
            StatusFlags::empty()
        };

        Self {
            process: Arc::downgrade(&process),
            // Reference: <https://elixir.bootlin.com/linux/v7.0/source/kernel/fork.c#L1898>.
            common: FileCommon::new(pseudo_path, AccessMode::O_RDWR, status_flags),
        }
    }

    fn check_io_events(&self) -> IoEvents {
        // "A PID file descriptor can be monitored using poll(2), select(2),
        // and epoll(7).  When the process that it refers to terminates, these
        // interfaces indicate the file descriptor as readable."
        // Reference: <https://man7.org/linux/man-pages/man2/pidfd_open.2.html>.
        let Some(process) = self.process.upgrade() else {
            // The process has been reaped.
            return IoEvents::IN | IoEvents::HUP;
        };
        if process.status().is_zombie() {
            IoEvents::IN
        } else {
            IoEvents::empty()
        }
    }

    pub(super) fn is_nonblocking(&self) -> bool {
        self.common.is_nonblocking()
    }

    pub(crate) fn process_opt(&self) -> Option<Arc<Process>> {
        self.process.upgrade()
    }
}


#[repr(C)]
#[derive(Clone, Copy, Pod)]
struct PidfdInfo {
    mask: u64,
    cgroupid: u64,
    pid: u32,
    tgid: u32,
    ppid: u32,
    ruid: u32,
    rgid: u32,
    euid: u32,
    egid: u32,
    suid: u32,
    sgid: u32,
    fsuid: u32,
    fsgid: u32,
    exit_code: i32,
    coredump_mask: u32,
    spare1: u32,
}

const _: () = assert!(size_of::<PidfdInfo>() == 72);
const PIDFD_GET_INFO: u32 =
    (3u32 << 30) | ((size_of::<PidfdInfo>() as u32) << 16) | (0xFFu32 << 8) | 11u32;
const PIDFD_INFO_EXIT: u64 = 1u64 << 3;

impl FileLike for PidFile {
    fn read_at(&self, _offset: usize, _writer: &mut VmWriter) -> Result<usize> {
        Err(errno!(
            EINVAL,
            "PID file cannot be read at a specific offset"
        ))
    }

    fn write_at(&self, _offset: usize, _reader: &mut VmReader) -> Result<usize> {
        Err(errno!(
            EINVAL,
            "PID file cannot be written at a specific offset"
        ))
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        if raw_ioctl.cmd() != PIDFD_GET_INFO {
            return Err(errno!(ENOTTY, "unknown pidfd ioctl command"));
        }
        let arg = raw_ioctl.arg() as Vaddr;
        if arg == 0 {
            return Err(errno!(EINVAL, "pidfd_info argument is NULL"));
        }
        let task = ostd::task::Task::current().unwrap();
        let user = crate::context::CurrentUserSpace::new(
            crate::process::posix_thread::AsThreadLocal::as_thread_local(&task).unwrap(),
        );
        let input: PidfdInfo = user.read_val(arg)?;
        if input.mask & PIDFD_INFO_EXIT != 0 {
            return Err(errno!(EINVAL, "PIDFD_INFO_EXIT is not supported"));
        }
        let Some(process) = self.process.upgrade() else {
            return Err(errno!(ESRCH, "target process no longer exists"));
        };
        let main_thread = process.main_thread();
        let posix_thread = main_thread
            .as_posix_thread()
            .ok_or_else(|| errno!(ESRCH, "target process has no main thread"))?;
        let creds = posix_thread.credentials();
        let out = PidfdInfo {
            mask: 0,
            cgroupid: 0,
            pid: process.pid(),
            tgid: process.pid(),
            ppid: process.ppid_in(&current!().pid_ns()),
            ruid: u32::from(creds.ruid()),
            rgid: u32::from(creds.rgid()),
            euid: u32::from(creds.euid()),
            egid: u32::from(creds.egid()),
            suid: u32::from(creds.suid()),
            sgid: u32::from(creds.sgid()),
            fsuid: u32::from(creds.fsuid()),
            fsgid: u32::from(creds.fsgid()),
            exit_code: 0,
            coredump_mask: 0,
            spare1: 0,
        };
        user.write_val(arg, &out)?;
        Ok(0)
    }

    fn dump_proc_fdinfo(self: Arc<Self>, fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo {
            flags: u32,
            pid: u32,
        }

        impl Display for FdInfo {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                writeln!(f, "pos:\t{}", 0)?;
                writeln!(f, "flags:\t0{:o}", self.flags)?;
                writeln!(f, "mnt_id:\t{}", PidfdFs::mount_node().id())?;
                writeln!(f, "ino:\t{}", PidfdFs::shared_inode().ino())?;
                writeln!(f, "Pid:\t{}", self.pid)?;
                // TODO: Currently we do not support PID namespaces. Just print the PID once.
                writeln!(f, "NSpid:\t{}", self.pid)
            }
        }

        let mut flags = self.common.status_flags().bits() | self.common.access_mode() as u32;
        if fd_flags.contains(FdFlags::CLOEXEC) {
            flags |= CreationFlags::O_CLOEXEC.bits();
        }
        let pid = self
            .process
            .upgrade()
            .map_or(u32::MAX, |p| p.pid_in(current!().pid_ns()).unwrap_or(0));

        Box::new(FdInfo { flags, pid })
    }
}

impl Pollable for PidFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        let Some(process) = self.process.upgrade() else {
            // The process has been reaped.
            return mask & (IoEvents::IN | IoEvents::HUP);
        };
        process
            .pidfile_pollee
            .poll_with(mask, poller, || self.check_io_events())
    }
}

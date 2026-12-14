// SPDX-License-Identifier: MPL-2.0

//! `perf_event_open(2)`: counting and sampling software events.
//!
use ostd::{cpu::CpuId, mm::VmIo};

use super::SyscallReturn;
use crate::{
    fs::file::file_table::{FdFlags, FileTableInsert, get_file_fast},
    perf::{CountingConfig, PerfEventFile, SampleConfig, SoftwareEvent},
    prelude::*,
    process::{
        UserNamespace,
        credentials::capabilities::CapSet,
        posix_thread::{AsPosixThread, alien_access::AlienAccessMode},
    },
    security::lsm::hooks::{CapableContext, on_capable},
};

const PERF_TYPE_SOFTWARE: u32 = 1;
/// The smallest `struct perf_event_attr` this kernel understands.
const PERF_ATTR_SIZE_VER0: u32 = 64;
/// `struct perf_event_attr` cannot be larger than one page.
const PERF_ATTR_MAX_SIZE: u32 = 4096;

const PERF_ATTR_DISABLED: u64 = 1 << 0;
const PERF_ATTR_INHERIT: u64 = 1 << 1;
const PERF_ATTR_EXCLUDE_USER: u64 = 1 << 4;
const PERF_ATTR_EXCLUDE_KERNEL: u64 = 1 << 5;
const PERF_ATTR_EXCLUDE_IDLE: u64 = 1 << 7;
const PERF_ATTR_FREQ: u64 = 1 << 10;
const PERF_ATTR_ENABLE_ON_EXEC: u64 = 1 << 12;
const PERF_ATTR_SAMPLE_ID_ALL: u64 = 1 << 18;
const PERF_ATTR_INHERIT_THREAD: u64 = 1 << 35;
const PERF_ATTR_REMOVE_ON_EXEC: u64 = 1 << 36;
const PERF_ATTR_WRITE_BACKWARD: u64 = 1 << 27;

const PERF_FLAG_FD_NO_GROUP: u64 = 1 << 0;
const PERF_FLAG_FD_OUTPUT: u64 = 1 << 1;
const PERF_FLAG_PID_CGROUP: u64 = 1 << 2;
const PERF_FLAG_FD_CLOEXEC: u64 = 1 << 3;

/// The fields of `struct perf_event_attr` this kernel reads.
#[derive(Clone, Copy)]
struct Attr {
    kind: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
}

impl Attr {
    fn read(user_space: &CurrentUserSpace<'_>, addr: Vaddr) -> Result<Self> {
        let kind: u32 = user_space.read_val(addr)?;
        let size: u32 = user_space.read_val(addr + 4)?;
        let size = if size == 0 { PERF_ATTR_SIZE_VER0 } else { size };
        if size < PERF_ATTR_SIZE_VER0 || size > PERF_ATTR_MAX_SIZE {
            return Err(errno!(EINVAL, "unsupported perf_event_attr size"));
        }

        let config: u64 = user_space.read_val(addr + 8)?;
        let sample_period: u64 = user_space.read_val(addr + 16)?;
        let sample_type: u64 = user_space.read_val(addr + 24)?;
        let read_format: u64 = user_space.read_val(addr + 32)?;
        let flags: u64 = user_space.read_val(addr + 40)?;

        Ok(Self {
            kind,
            size,
            config,
            sample_period,
            sample_type,
            read_format,
            flags,
        })
    }

    fn disabled(&self) -> bool {
        self.flags & PERF_ATTR_DISABLED != 0
    }

    fn inherit(&self) -> bool {
        self.flags & PERF_ATTR_INHERIT != 0
    }
}

pub(super) fn sys_perf_event_open(
    attr_addr: Vaddr,
    pid: i32,
    cpu: i32,
    group_fd: i32,
    flags: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if cpu < -1 || pid < -1 || cpu == -1 && pid == -1 {
        return Err(errno!(EINVAL));
    }
    let cpu_target = if cpu >= 0 {
        Some(CpuId::try_from(cpu as usize).map_err(|_| Error::new(Errno::EINVAL))?)
    } else {
        None
    };
    if cpu_target.is_some() && pid != -1 {
        return Err(errno!(
            EOPNOTSUPP,
            "CPU-filtered task events are not supported"
        ));
    }
    let group_file = if group_fd >= 0 && flags & PERF_FLAG_FD_NO_GROUP == 0 {
        if cpu_target.is_some() {
            return Err(errno!(EOPNOTSUPP, "CPU-wide groups are not supported"));
        }
        let mut table = ctx.thread_local.borrow_file_table_mut();
        Some(get_file_fast!(&mut table, group_fd.try_into()?).into_owned())
    } else {
        None
    };
    if flags & (PERF_FLAG_PID_CGROUP | PERF_FLAG_FD_OUTPUT) != 0 {
        return Err(errno!(EINVAL, "unsupported perf event flags"));
    }

    let attr = Attr::read(&ctx.user_space(), attr_addr)?;
    if attr.flags & PERF_ATTR_INHERIT_THREAD != 0 && !attr.inherit() {
        return Err(errno!(EINVAL));
    }
    if attr.flags & PERF_ATTR_REMOVE_ON_EXEC != 0 {
        return Err(errno!(
            EOPNOTSUPP,
            "remove-on-exec perf events are not supported"
        ));
    }
    if attr.kind != PERF_TYPE_SOFTWARE {
        return Err(errno!(
            EOPNOTSUPP,
            "only software perf events are supported"
        ));
    }
    if cpu_target.is_some() && attr.flags & (PERF_ATTR_ENABLE_ON_EXEC | PERF_ATTR_EXCLUDE_IDLE) != 0
    {
        return Err(errno!(EOPNOTSUPP, "unsupported per-CPU perf event flags"));
    }
    // perf stat may request sample IDs in a counting event. A sample layout
    // alone does not enable sampling; only a nonzero period/frequency does.
    let event = SoftwareEvent::try_from_config(attr.config)?;
    if event == SoftwareEvent::Dummy && cpu_target.is_none() {
        return Err(errno!(
            EOPNOTSUPP,
            "only CPU-wide metadata events are supported"
        ));
    }
    if attr.flags & PERF_ATTR_EXCLUDE_KERNEL == 0 || cpu_target.is_some() {
        // CPU-wide observation includes unrelated tasks even when user-only.
        // Keep the administrative fallback for existing callers.
        let capable = |cap| {
            on_capable(CapableContext::new(
                UserNamespace::get_init_singleton().as_ref(),
                ctx.posix_thread,
                cap,
            ))
        };
        capable(CapSet::PERFMON).or_else(|_| capable(CapSet::SYS_ADMIN))?;
    }
    let sample = if attr.sample_period != 0 || event == SoftwareEvent::Dummy {
        if attr.flags & PERF_ATTR_WRITE_BACKWARD != 0 {
            return Err(errno!(EOPNOTSUPP, "backward perf rings are not supported"));
        }
        if cpu_target.is_none() && attr.inherit() || attr.flags & PERF_ATTR_ENABLE_ON_EXEC != 0 {
            return Err(errno!(
                EOPNOTSUPP,
                "sample events do not support inheritance or enable-on-exec"
            ));
        }
        let exclude_kernel = attr.flags & PERF_ATTR_EXCLUDE_KERNEL != 0;
        if event == SoftwareEvent::Dummy {
            Some(SampleConfig::metadata(
                attr.sample_type,
                attr.flags & crate::perf::metadata::FLAGS,
                attr.flags & PERF_ATTR_SAMPLE_ID_ALL != 0,
            )?)
        } else {
            Some(SampleConfig::new(
                attr.sample_type,
                attr.sample_period,
                attr.flags & PERF_ATTR_FREQ != 0,
                attr.flags & PERF_ATTR_EXCLUDE_USER != 0,
                exclude_kernel,
                attr.flags & PERF_ATTR_SAMPLE_ID_ALL != 0,
            )?)
        }
    } else {
        None
    };

    if cpu_target.is_some() && attr.sample_period == 0 && event != SoftwareEvent::Dummy {
        let capable = |cap| {
            on_capable(CapableContext::new(
                UserNamespace::get_init_singleton().as_ref(),
                ctx.posix_thread,
                cap,
            ))
        };
        capable(CapSet::PERFMON).or_else(|_| capable(CapSet::SYS_ADMIN))?;
    }

    let file = if let Some(cpu) = cpu_target {
        let sample = match sample {
            Some(sample) => sample,
            None if event == SoftwareEvent::CpuClock => SampleConfig::counting(
                attr.flags & PERF_ATTR_EXCLUDE_USER != 0,
                attr.flags & PERF_ATTR_EXCLUDE_KERNEL != 0,
            ),
            None => return Err(errno!(EOPNOTSUPP, "unsupported per-CPU counting event")),
        };
        PerfEventFile::new_cpu(event, attr.read_format, attr.disabled(), cpu, sample)?
    } else {
        let target_thread = if pid == 0 {
            current_thread!()
        } else {
            let thread = ctx
                .process
                .pid_ns()
                .thread_of_vtid(pid as u32)
                .ok_or_else(|| errno!(ESRCH, "no such thread"))?;
            let posix_thread = thread
                .as_posix_thread()
                .ok_or_else(|| errno!(EINVAL, "the target is not a user thread"))?;
            posix_thread
                .check_alien_access_from(ctx.posix_thread, AlienAccessMode::READ_WITH_REAL_CREDS)?;
            thread
        };

        // `attr.size` was validated above; keeping it here documents that a newer
        // userspace struct is accepted as long as the prefix we read is there.
        let _ = attr.size;

        PerfEventFile::new(
            event,
            CountingConfig {
                inherit: attr.inherit(),
                inherit_thread: attr.flags & PERF_ATTR_INHERIT_THREAD != 0,
                enable_on_exec: attr.flags & PERF_ATTR_ENABLE_ON_EXEC != 0,
                count_user: event != SoftwareEvent::Dummy
                    && attr.flags & PERF_ATTR_EXCLUDE_USER == 0,
                count_kernel: event != SoftwareEvent::Dummy
                    && attr.flags & PERF_ATTR_EXCLUDE_KERNEL == 0,
            },
            attr.read_format,
            attr.disabled(),
            target_thread,
            sample,
            group_file
                .as_ref()
                .map(|file| file.downcast_ref::<PerfEventFile>().ok_or(Errno::EBADF))
                .transpose()?,
        )?
    };

    let fd = {
        let file_table = ctx.thread_local.borrow_file_table();
        let fd_flags = if flags & PERF_FLAG_FD_CLOEXEC != 0 {
            FdFlags::CLOEXEC
        } else {
            FdFlags::empty()
        };
        file_table.lock_and_insert(Arc::new(file), fd_flags)?
    };

    Ok(SyscallReturn::Return(fd.into()))
}

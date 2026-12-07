// SPDX-License-Identifier: MPL-2.0

use core::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    events::{EpollCtl, EpollEvent, EpollFile, EpollFlags, IoEvents},
    fs::file::{
        CreationFlags,
        file_table::{FdFlags, RawFileDesc, get_file_fast},
    },
    prelude::*,
    process::{posix_thread::ContextPthreadAdminApi, signal::sig_mask::SigMask},
    time::timespec_t,
};

// See: https://elixir.bootlin.com/linux/v6.11.5/source/fs/eventpoll.c#L2437
const EP_MAX_EVENTS: usize = i32::MAX as usize / size_of::<c_epoll_event>();

// Epoll is the dominant wall-time consumer in the bounded Firefox startup
// probe. Keep this instrumentation opt-in and aggregate-only so the normal
// syscall path remains unchanged.
static EPOLL_PROFILE: AtomicBool = AtomicBool::new(false);
static EPOLL_CALLS: AtomicU64 = AtomicU64::new(0);
static EPOLL_NONE_TIMEOUT: AtomicU64 = AtomicU64::new(0);
static EPOLL_ZERO_TIMEOUT: AtomicU64 = AtomicU64::new(0);
static EPOLL_POSITIVE_TIMEOUT: AtomicU64 = AtomicU64::new(0);
static EPOLL_RET_ZERO: AtomicU64 = AtomicU64::new(0);
static EPOLL_RET_NONZERO: AtomicU64 = AtomicU64::new(0);
static EPOLL_RET_ETIME: AtomicU64 = AtomicU64::new(0);
static EPOLL_RET_ERROR: AtomicU64 = AtomicU64::new(0);
const EPOLL_PROFILE_LOG_INTERVAL: u64 = 8_192;

aster_cmdline::define_flag_param_early!("asterinas.epoll_profile", EPOLL_PROFILE);

fn epoll_profile_snapshot(
    call: u64,
    phase: &str,
    epfd: RawFileDesc,
    events_len: usize,
    ctx: &Context,
) {
    ostd::early_println!(
        "ASTERINAS_EPOLL_PROFILE calls={} phase={} pid={} tid={} epfd={} events_len={} none_timeout={} zero_timeout={} positive_timeout={} ret_zero={} ret_nonzero={} ret_etime={} ret_error={}",
        call,
        phase,
        ctx.process.pid(),
        ctx.posix_thread.tid(),
        epfd,
        events_len,
        EPOLL_NONE_TIMEOUT.load(Ordering::Relaxed),
        EPOLL_ZERO_TIMEOUT.load(Ordering::Relaxed),
        EPOLL_POSITIVE_TIMEOUT.load(Ordering::Relaxed),
        EPOLL_RET_ZERO.load(Ordering::Relaxed),
        EPOLL_RET_NONZERO.load(Ordering::Relaxed),
        EPOLL_RET_ETIME.load(Ordering::Relaxed),
        EPOLL_RET_ERROR.load(Ordering::Relaxed),
    );
}

pub fn sys_epoll_create(size: i32, ctx: &Context) -> Result<SyscallReturn> {
    if size <= 0 {
        return_errno_with_message!(Errno::EINVAL, "size is not positive");
    }
    sys_epoll_create1(0, ctx)
}

pub fn sys_epoll_create1(flags: u32, ctx: &Context) -> Result<SyscallReturn> {
    debug!("flags = 0x{:x}", flags);

    let fd_flags = {
        let flags = CreationFlags::from_bits(flags)
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "invalid flags"))?;
        if flags == CreationFlags::empty() {
            FdFlags::empty()
        } else if flags == CreationFlags::O_CLOEXEC {
            FdFlags::CLOEXEC
        } else {
            // Only O_CLOEXEC is valid
            return_errno_with_message!(Errno::EINVAL, "invalid flags");
        }
    };

    let epoll_file: Arc<EpollFile> = EpollFile::new();
    let file_table = ctx.thread_local.borrow_file_table();
    let fd = file_table.unwrap().write().insert(epoll_file, fd_flags)?;
    Ok(SyscallReturn::Return(fd.into()))
}

pub fn sys_epoll_ctl(
    epfd: RawFileDesc,
    op: i32,
    fd: RawFileDesc,
    event_addr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!(
        "epfd = {}, op = {}, fd = {}, event_addr = 0x{:x}",
        epfd, op, fd, event_addr
    );

    const EPOLL_CTL_ADD: i32 = 1;
    const EPOLL_CTL_DEL: i32 = 2;
    const EPOLL_CTL_MOD: i32 = 3;

    let fd = fd.try_into()?;
    let cmd = match op {
        EPOLL_CTL_ADD => {
            let c_epoll_event = ctx.user_space().read_val::<c_epoll_event>(event_addr)?;
            let event = EpollEvent::from(&c_epoll_event);
            let flags = EpollFlags::from_bits_truncate(c_epoll_event.events);
            EpollCtl::Add(fd, event, flags)
        }
        EPOLL_CTL_DEL => EpollCtl::Del(fd),
        EPOLL_CTL_MOD => {
            let c_epoll_event = ctx.user_space().read_val::<c_epoll_event>(event_addr)?;
            let event = EpollEvent::from(&c_epoll_event);
            let flags = EpollFlags::from_bits_truncate(c_epoll_event.events);
            EpollCtl::Mod(fd, event, flags)
        }
        _ => return_errno_with_message!(Errno::EINVAL, "invalid op"),
    };

    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, epfd.try_into()?).into_owned();
    // Drop `file_table` as `EpollFile::control` also performs `borrow_file_table_mut()`.
    drop(file_table);

    let epoll_file = file
        .downcast_ref::<EpollFile>()
        .ok_or_else(|| Error::with_message(Errno::EINVAL, "not epoll file"))?;
    epoll_file.control(ctx.thread_local, &cmd)?;

    Ok(SyscallReturn::Return(0 as _))
}

fn do_epoll_pwait2(
    epfd: RawFileDesc,
    events_addr: Vaddr,
    max_events: i32,
    timeout: Option<Duration>,
    sigmask_addr: Vaddr,
    sigmask_size: usize,
    ctx: &Context,
) -> Result<usize> {
    let max_events = {
        if max_events <= 0 || max_events as usize > EP_MAX_EVENTS {
            return_errno_with_message!(Errno::EINVAL, "max_events is not valid");
        }
        max_events as usize
    };

    let profile_call = if EPOLL_PROFILE.load(Ordering::Relaxed) {
        let call = EPOLL_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
        if timeout.is_none() {
            EPOLL_NONE_TIMEOUT.fetch_add(1, Ordering::Relaxed);
        } else if timeout.is_some_and(|duration| duration.is_zero()) {
            EPOLL_ZERO_TIMEOUT.fetch_add(1, Ordering::Relaxed);
        } else {
            EPOLL_POSITIVE_TIMEOUT.fetch_add(1, Ordering::Relaxed);
        }
        if call <= 16 {
            ostd::early_println!(
                "ASTERINAS_EPOLL_PROFILE call={} pid={} tid={} epfd={} max_events={} timeout={:?}",
                call,
                ctx.process.pid(),
                ctx.posix_thread.tid(),
                epfd,
                max_events,
                timeout,
            );
        }
        Some(call)
    } else {
        None
    };

    if sigmask_addr != 0 {
        if sigmask_size != size_of::<SigMask>() {
            return_errno_with_message!(Errno::EINVAL, "invalid sigmask size");
        }

        let sigmask = ctx.user_space().read_val::<SigMask>(sigmask_addr)?;
        ctx.save_and_set_sig_mask(sigmask);
    }

    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, epfd.try_into()?);
    let epoll_file = file
        .downcast_ref::<EpollFile>()
        .ok_or_else(|| Error::with_message(Errno::EINVAL, "not epoll file"))?;

    const STACK_EPOLL_EVENTS: usize = 32;
    let mut stack_events = [c_epoll_event::default(); STACK_EPOLL_EVENTS];
    let mut heap_events = Vec::new();
    let use_stack = max_events <= STACK_EPOLL_EVENTS;
    let mut stack_len = 0usize;

    let result = epoll_file.wait_with(max_events, timeout.as_ref(), |ep_event| {
        let raw = c_epoll_event::from(&ep_event);
        if use_stack {
            stack_events[stack_len] = raw;
            stack_len += 1;
        } else {
            heap_events.push(raw);
        }
    });

    // As mentioned in the manual, the return value should be zero if no file descriptor becomes ready
    // during the requested `timeout` milliseconds. So we ignore `Err(ETIME)` and return an empty vector.
    //
    // Manual: <https://www.man7.org/linux/man-pages/man2/epoll_wait.2.html>
    let events_len = match result {
        Ok(len) => {
            if profile_call.is_some() {
                if len == 0 {
                    EPOLL_RET_ZERO.fetch_add(1, Ordering::Relaxed);
                } else {
                    EPOLL_RET_NONZERO.fetch_add(1, Ordering::Relaxed);
                }
            }
            if let Some(call) = profile_call
                && (call <= 16 || call.is_multiple_of(EPOLL_PROFILE_LOG_INTERVAL))
            {
                epoll_profile_snapshot(call, "return", epfd, len, ctx);
            }
            len
        }
        Err(e) if e.error() == Errno::ETIME => {
            if let Some(call) = profile_call
                && (call <= 16 || call.is_multiple_of(EPOLL_PROFILE_LOG_INTERVAL))
            {
                EPOLL_RET_ETIME.fetch_add(1, Ordering::Relaxed);
                epoll_profile_snapshot(call, "etime", epfd, 0, ctx);
            } else if profile_call.is_some() {
                EPOLL_RET_ETIME.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(0);
        }
        Err(e) => {
            if let Some(call) = profile_call
                && (call <= 16 || call.is_multiple_of(EPOLL_PROFILE_LOG_INTERVAL))
            {
                EPOLL_RET_ERROR.fetch_add(1, Ordering::Relaxed);
                epoll_profile_snapshot(call, "error", epfd, 0, ctx);
            } else if profile_call.is_some() {
                EPOLL_RET_ERROR.fetch_add(1, Ordering::Relaxed);
            }
            return Err(e);
        }
    };

    if events_len > 0 {
        let out_slice = if use_stack {
            &stack_events[..events_len]
        } else {
            &heap_events[..events_len]
        };
        ctx.user_space()
            .write_bytes(events_addr, out_slice.as_bytes())?;
    }

    Ok(events_len)
}

pub fn sys_epoll_wait(
    epfd: RawFileDesc,
    events_addr: Vaddr,
    max_events: i32,
    timeout: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!(
        "epfd = {}, events_addr = 0x{:x}, max_events = {}, timeout = {:?}",
        epfd, events_addr, max_events, timeout
    );

    let timeout = if timeout >= 0 {
        Some(Duration::from_millis(timeout as _))
    } else {
        None
    };

    let events_len = do_epoll_pwait2(epfd, events_addr, max_events, timeout, 0, 0, ctx)?;

    Ok(SyscallReturn::Return(events_len as _))
}

pub fn sys_epoll_pwait(
    epfd: RawFileDesc,
    events_addr: Vaddr,
    max_events: i32,
    timeout: i32,
    sigmask_addr: Vaddr,
    sigmask_size: usize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!(
        "epfd = {}, events_addr = 0x{:x}, max_events = {}, timeout = {:?}, sigmask_addr = 0x{:x}, sigmask_size = {}",
        epfd, events_addr, max_events, timeout, sigmask_addr, sigmask_size
    );

    let timeout = if timeout >= 0 {
        Some(Duration::from_millis(timeout as _))
    } else {
        None
    };

    let events_len = do_epoll_pwait2(
        epfd,
        events_addr,
        max_events,
        timeout,
        sigmask_addr,
        sigmask_size,
        ctx,
    )?;

    Ok(SyscallReturn::Return(events_len as _))
}

pub fn sys_epoll_pwait2(
    epfd: RawFileDesc,
    events_addr: Vaddr,
    max_events: i32,
    timeout_addr: Vaddr,
    sigmask: Vaddr,
    sigmask_size: usize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!(
        "epfd = {}, events_addr = 0x{:x}, max_events = {}, timeout_ts = 0x{:x}, sigmask = 0x{:x}, sigmask_size = {}",
        epfd, events_addr, max_events, timeout_addr, sigmask, sigmask_size,
    );

    let timeout: Option<Duration> = if timeout_addr == 0 {
        None
    } else {
        let ts: timespec_t = ctx.user_space().read_val(timeout_addr)?;
        let duration = Duration::try_from(ts)?;
        Some(duration)
    };

    let events_len = do_epoll_pwait2(
        epfd,
        events_addr,
        max_events,
        timeout,
        sigmask,
        sigmask_size,
        ctx,
    )?;

    Ok(SyscallReturn::Return(events_len as _))
}

#[repr(C)]
// Here we use `repr(packed)` on x86_64 to ensure the same layout as Linux.
// Reference: <https://elixir.bootlin.com/linux/v6.16.9/source/include/uapi/linux/eventpoll.h#L71-L81>.
#[cfg_attr(target_arch = "x86_64", repr(packed))]
#[cfg_attr(not(target_arch = "x86_64"), padding_struct)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct c_epoll_event {
    events: u32,
    data: u64,
}

impl From<&EpollEvent> for c_epoll_event {
    #[cfg_attr(target_arch = "x86_64", expect(clippy::needless_update))]
    fn from(ep_event: &EpollEvent) -> Self {
        Self {
            events: ep_event.events.bits(),
            data: ep_event.user_data,
            ..Default::default()
        }
    }
}

impl From<&c_epoll_event> for EpollEvent {
    fn from(c_event: &c_epoll_event) -> Self {
        Self::new(IoEvents::from_bits_truncate(c_event.events), c_event.data)
    }
}

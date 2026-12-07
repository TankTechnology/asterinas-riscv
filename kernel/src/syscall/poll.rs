// SPDX-License-Identifier: MPL-2.0

use core::{cell::Cell, mem::offset_of, time::Duration};

use ostd::mm::VmIo;

use super::{SyscallReturn, restart_syscall::RestartBlock};
use crate::{
    events::IoEvents,
    fs::file::{
        FileLike,
        file_table::{FileDesc, FileTable},
    },
    prelude::*,
    process::{ResourceType, signal::Poller},
    time::{clocks::MonotonicClock, timer::Timeout, wait::ManagedTimeout},
};

pub fn sys_poll(fds: Vaddr, nfds: u32, timeout: i32, ctx: &Context) -> Result<SyscallReturn> {
    ctx.thread_local.restart_block().take();
    let deadline = if timeout > 0 {
        let clock = MonotonicClock::timer_manager().clock();
        Some(PollDeadline::When(
            clock
                .read_time()
                .checked_add(Duration::from_millis(timeout as _))
                .ok_or_else(|| Error::with_message(Errno::EINVAL, "poll deadline overflows"))?,
        ))
    } else if timeout == 0 {
        Some(PollDeadline::Zero)
    } else {
        None
    };

    PollRestart {
        fds,
        nfds,
        deadline,
    }
    .restart(ctx)
}

#[derive(Clone, Copy)]
enum PollDeadline {
    Zero,
    When(Duration),
}

/// A poll restart retains the host-clock deadline and rereads the user array.
#[derive(Clone, Copy)]
pub(crate) struct PollRestart {
    fds: Vaddr,
    nfds: u32,
    deadline: Option<PollDeadline>,
}

impl PollRestart {
    pub(super) fn restart(self, ctx: &Context) -> Result<SyscallReturn> {
        let timeout = self.deadline.map(|deadline| match deadline {
            PollDeadline::Zero => Timeout::After(Duration::ZERO),
            PollDeadline::When(when) => Timeout::When(when),
        });
        let result = do_sys_poll(self.fds, self.nfds, timeout, ctx);
        match result {
            Err(err) if err.error() == Errno::EINTR => {
                // Linux v6.12 fs/select.c: do_restart_poll. A caught handler
                // returns EINTR even with SA_RESTART; STOP/CONT without one
                // uses restart_syscall and includes time spent stopped.
                ctx.thread_local
                    .restart_block()
                    .set(RestartBlock::Poll(self));
                Err(Error::new(Errno::ERESTART_RESTARTBLOCK))
            }
            result => result,
        }
    }
}

pub(super) fn do_sys_poll(
    fds: Vaddr,
    nfds: u32,
    timeout: Option<Timeout>,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if nfds as u64
        > ctx
            .process
            .resource_limits()
            .get_rlimit(ResourceType::RLIMIT_NOFILE)
            .get_cur()
    {
        return_errno_with_message!(
            Errno::EINVAL,
            "the `nfds` value exceeds the `RLIMIT_NOFILE` value"
        )
    }

    let user_space = ctx.user_space();
    let nfds_usize = nfds as usize;
    const STACK_POLLFDS: usize = 64;

    let mut stack_raw = [c_pollfd {
        fd: -1,
        events: 0,
        revents: 0,
    }; STACK_POLLFDS];
    let mut stack_poll_fds: [PollFd; STACK_POLLFDS] =
        core::array::from_fn(|_| PollFd::new(None, IoEvents::empty()));
    let mut heap_poll_fds = Vec::new();

    let poll_fds: &[PollFd] = if nfds_usize <= STACK_POLLFDS {
        if nfds_usize > 0 {
            user_space.read_bytes(fds, stack_raw[..nfds_usize].as_mut_bytes())?;
            for i in 0..nfds_usize {
                let poll_fd = PollFd::from(stack_raw[i]);
                poll_fd.revents().set(IoEvents::empty());
                stack_poll_fds[i] = poll_fd;
            }
        }
        &stack_poll_fds[..nfds_usize]
    } else {
        let mut read_addr = fds;
        heap_poll_fds.reserve_exact(nfds_usize);
        for _ in 0..nfds_usize {
            let c_poll_fd = user_space.read_val::<c_pollfd>(read_addr)?;
            read_addr += size_of::<c_pollfd>();
            let poll_fd = PollFd::from(c_poll_fd);
            poll_fd.revents().set(IoEvents::empty());
            heap_poll_fds.push(poll_fd);
        }
        &heap_poll_fds
    };

    debug!(
        "poll_fds = {:?}, nfds = {}, timeout = {:?}",
        poll_fds, nfds, timeout
    );

    let result = do_poll(poll_fds, timeout, ctx);

    // Write back -- even when `do_poll` returns an error
    // because the `revents` field may contain garbage and must be cleared.
    let mut write_addr = fds;
    for pollfd in poll_fds {
        let revents = pollfd.revents().get().bits() as i16;

        // Update the `revents` field only. Keep all other fields unchanged.
        user_space.write_val(write_addr + offset_of!(c_pollfd, revents), &revents)?;
        write_addr += size_of::<c_pollfd>();
    }

    let num_revents = result?;
    Ok(SyscallReturn::Return(num_revents as _))
}

pub(super) fn do_poll(
    poll_fds: &[PollFd],
    timeout: Option<Timeout>,
    ctx: &Context,
) -> Result<usize> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file_table = file_table.unwrap();

    let poll_files = if let Some(file_table_inner) = file_table.get() {
        PollFiles::new_borrowed(poll_fds, file_table_inner)
    } else {
        let file_table_locked = file_table.read();
        PollFiles::new_owned(poll_fds, &file_table_locked)
    };

    let poller = match poll_files.register_poller(timeout) {
        PollerResult::Registered(poller) => poller,
        PollerResult::FoundEvents(num_events) => return Ok(num_events),
    };

    loop {
        match poller.wait() {
            Ok(()) => (),
            // We should return zero if the timeout expires
            // before any file descriptors are ready.
            Err(err) if err.error() == Errno::ETIME => return Ok(0),
            Err(err) => return Err(err),
        };

        let num_events = poll_files.count_events();
        if num_events > 0 {
            return Ok(num_events);
        }
    }
}

struct PollFiles<'a> {
    poll_fds: &'a [PollFd],
    files: CowFiles<'a>,
}

enum CowFiles<'a> {
    Borrowed(&'a FileTable),
    Owned(Vec<Option<Arc<dyn FileLike>>>),
}

impl<'a> PollFiles<'a> {
    /// Creates `PollFiles` by holding the file table reference.
    fn new_borrowed(poll_fds: &'a [PollFd], file_table: &'a FileTable) -> Self {
        Self {
            poll_fds,
            files: CowFiles::Borrowed(file_table),
        }
    }

    /// Creates `PollFiles` by cloning all files that we're going to poll.
    fn new_owned(poll_fds: &'a [PollFd], file_table: &FileTable) -> Self {
        let files = poll_fds
            .iter()
            .map(|poll_fd| {
                poll_fd
                    .fd()
                    .and_then(|fd| file_table.get_file(fd).ok().cloned())
            })
            .collect();
        Self {
            poll_fds,
            files: CowFiles::Owned(files),
        }
    }
}

enum PollerResult {
    Registered(Poller),
    FoundEvents(usize),
}

impl PollFiles<'_> {
    /// Registers the files with a poller, or exits early if some events are detected.
    fn register_poller(&self, timeout: Option<Timeout>) -> PollerResult {
        // Fast path: check readiness without allocating a `Poller`, arming a
        // hardware timer, or taking observer registration write locks. This
        // also handles non-blocking `timeout == 0` polls in a single pass.
        let is_zero_timeout = matches!(timeout, Some(Timeout::After(d)) if d.is_zero());
        let ready = self.count_events();
        if ready > 0 || is_zero_timeout {
            return PollerResult::FoundEvents(ready);
        }

        // Relative syscall timeouts use the high-resolution host clock. A
        // jiffies-based deadline can expire before the requested duration and
        // disagree with ppoll's remaining-time copyback.
        let timeout = timeout.map(|timeout| {
            ManagedTimeout::new_with_manager(timeout, MonotonicClock::timer_manager())
        });
        let mut poller = Poller::new_with_timeout(timeout.into());

        for (index, poll_fd) in self.poll_fds.iter().enumerate() {
            let events = if let Some(file) = self.file_at(index) {
                file.poll(poll_fd.events(), Some(poller.as_handle_mut()))
            } else {
                poll_fd.revents_for_missing_file()
            };

            if events.is_empty() {
                continue;
            }

            poll_fd.revents().set(events);
            return PollerResult::FoundEvents(1 + self.count_events_from(1 + index));
        }

        PollerResult::Registered(poller)
    }

    /// Counts the number of the ready files.
    fn count_events(&self) -> usize {
        self.count_events_from(0)
    }

    /// Counts the number of the ready files from the given index.
    fn count_events_from(&self, start: usize) -> usize {
        let mut counter = 0;

        for index in start..self.poll_fds.len() {
            let poll_fd = &self.poll_fds[index];

            let events = if let Some(file) = self.file_at(index) {
                file.poll(poll_fd.events(), None)
            } else {
                poll_fd.revents_for_missing_file()
            };

            if events.is_empty() {
                continue;
            }

            poll_fd.revents().set(events);
            counter += 1;
        }

        counter
    }

    fn file_at(&self, index: usize) -> Option<&dyn FileLike> {
        match &self.files {
            CowFiles::Borrowed(table) => self.poll_fds[index]
                .fd()
                .and_then(|fd| table.get_file(fd).ok())
                .map(Arc::as_ref),
            CowFiles::Owned(files) => files[index].as_deref(),
        }
    }
}

// https://github.com/torvalds/linux/blob/master/include/uapi/asm-generic/poll.h
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct c_pollfd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[derive(Clone, Debug)]
pub(super) struct PollFd {
    fd: Option<FileDesc>,
    events: IoEvents,
    revents: Cell<IoEvents>,
}

impl PollFd {
    pub fn new(fd: Option<FileDesc>, events: IoEvents) -> Self {
        let revents = Cell::new(IoEvents::empty());
        Self {
            fd,
            events,
            revents,
        }
    }

    pub fn fd(&self) -> Option<FileDesc> {
        self.fd
    }

    pub fn events(&self) -> IoEvents {
        self.events
    }

    pub fn revents(&self) -> &Cell<IoEvents> {
        &self.revents
    }

    /// Returns the desired `revents` value if the file does not exist.
    pub(self) fn revents_for_missing_file(&self) -> IoEvents {
        if self.fd.is_some() {
            IoEvents::NVAL
        } else {
            IoEvents::empty()
        }
    }
}

impl From<c_pollfd> for PollFd {
    fn from(raw: c_pollfd) -> Self {
        let fd = FileDesc::try_from(raw.fd).ok();
        let events = IoEvents::from_bits_truncate(raw.events as _);
        let revents = Cell::new(IoEvents::from_bits_truncate(raw.revents as _));
        Self {
            fd,
            events,
            revents,
        }
    }
}

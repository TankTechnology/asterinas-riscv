// SPDX-License-Identifier: MPL-2.0

use core::{
    num::Wrapping,
    sync::atomic::{AtomicUsize, Ordering},
};

use ostd::{
    mm::io::util::HasVmReaderWriter,
    sync::{WaitQueue, Waiter, Waker},
};

use crate::{
    dispatch_ioctl,
    events::IoEvents,
    fs::{
        file::{AccessMode, PerOpenFileOps, SettableStatusFlags, StatusFlags},
        utils::{Endpoint, EndpointState},
        vfs::{inode::FileOps, path::Path},
    },
    prelude::*,
    process::{
        UserNamespace,
        credentials::capabilities::CapSet,
        posix_thread::{AsPosixThread, AsThreadLocal, PosixThread},
        signal::{
            Pause, PollHandle, Pollable,
            constants::SIGPIPE,
            signals::user::{UserSignal, UserSignalKind},
        },
    },
    security::lsm::hooks as lsm_hooks,
    thread::Thread,
    time::wait::TimeoutExt,
    util::{
        MultiRead, MultiWrite,
        ioctl::RawIoctl,
        ring_buffer::{RingBuffer, RingBufferU8Ext},
    },
};

/// A handle for a pipe that implements `PerOpenFileOps`.
///
/// Once a handle for a `Pipe` exists, the corresponding pipe object will
/// not be dropped.
pub(crate) struct PipeHandle {
    inner: Arc<PipeObj>,
    access_mode: AccessMode,
}

impl PipeHandle {
    /// Returns the pipe buffer capacity in bytes.
    pub(crate) fn buffer_capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Resizes the pipe buffer and returns the new capacity.
    pub(crate) fn resize_buffer(&self, requested: usize, ctx: &Context) -> Result<usize> {
        self.inner.resize(requested, ctx)
    }

    fn new(inner: Arc<PipeObj>, access_mode: AccessMode) -> Box<Self> {
        Box::new(Self { inner, access_mode })
    }

    pub(crate) fn read(&self, writer: &mut dyn MultiWrite, flags: StatusFlags) -> Result<usize> {
        if !self.access_mode.is_readable() {
            return Err(errno!(EBADF, "the pipe is not opened readable"));
        }
        if writer.is_empty() {
            return Ok(0);
        }

        if flags.contains(StatusFlags::O_NONBLOCK) {
            self.inner.try_read(writer)
        } else {
            self.wait_events(IoEvents::IN, None, || self.inner.try_read(writer))
        }
    }

    pub(crate) fn write(&self, reader: &mut dyn MultiRead, flags: StatusFlags) -> Result<usize> {
        if !self.access_mode.is_writable() {
            return Err(errno!(EBADF, "the pipe is not opened writable"));
        }
        if reader.is_empty() {
            return Ok(0);
        }

        let packet = flags.contains(StatusFlags::O_DIRECT);
        let mut total = 0;
        loop {
            let mut try_write = || self.inner.try_write(reader, packet);
            let result = if flags.contains(StatusFlags::O_NONBLOCK) {
                try_write()
            } else {
                self.wait_events(IoEvents::OUT, None, try_write)
            };
            match result {
                Ok(n) => total += n,
                Err(_) if total != 0 => return Ok(total),
                Err(err) => return Err(err),
            }
            if !packet || reader.is_empty() {
                return Ok(total);
            }
        }
    }

    /// Appends a whole record from a nonblocking source. While the pipe buffer
    /// is locked, `take` may consume one record fitting (capacity, free space).
    /// An empty source returns None, a full pipe returns EAGAIN.
    pub(crate) fn try_splice_record(
        &self,
        take: impl FnOnce(usize, usize) -> Result<Option<Vec<u8>>>,
    ) -> Result<Option<usize>> {
        if !self.access_mode.is_writable() {
            return Err(errno!(EBADF));
        }
        let mut buf = self.inner.buf.lock();
        if self.inner.writer_state.is_shutdown() {
            drop(buf);
            return self.inner.finish_write(Err(errno!(EPIPE))).map(Some);
        }
        let Some(record) = take(buf.bytes.capacity(), buf.bytes.free_len_mut())? else {
            return Ok(None);
        };
        buf.bytes.push_slice(&record).ok_or_else(|| errno!(EIO))?;
        let direct_waker = buf.direct_reader.take();
        drop(buf);
        if let Some(waker) = direct_waker {
            waker.wake_up();
        }
        self.inner.finish_write(Ok(record.len())).map(Some)
    }

    /// Copies a prefix without consuming it until the destination accepts it.
    /// A reservation excludes competing readers, but holds no pipe lock across
    /// destination I/O. Writers and resizes can still append or move the ring.
    pub(crate) fn splice_to(
        &self,
        buffer: &mut [u8],
        nonblocking: bool,
        write: impl FnOnce(&[u8]) -> Result<usize>,
    ) -> Result<usize> {
        self.transfer_prefix_to(buffer, nonblocking, true, write)
    }

    /// Duplicates a prefix into the destination without consuming it from the
    /// source pipe (Linux `tee(2)`).
    pub(crate) fn tee_to(
        &self,
        buffer: &mut [u8],
        nonblocking: bool,
        write: impl FnOnce(&[u8]) -> Result<usize>,
    ) -> Result<usize> {
        self.transfer_prefix_to(buffer, nonblocking, false, write)
    }

    pub(crate) fn same_pipe(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    fn transfer_prefix_to(
        &self,
        buffer: &mut [u8],
        nonblocking: bool,
        consume: bool,
        write: impl FnOnce(&[u8]) -> Result<usize>,
    ) -> Result<usize> {
        let mut reserve = || {
            self.inner.reader_state.read_with(|| {
                let mut buf = self.inner.buf.lock();
                if buf.reserved {
                    return Err(errno!(EAGAIN));
                }
                let head = buf.bytes.head_mut();
                let available = if let Some(packet) = buf.packets.front() {
                    (packet.start - head).0 + packet.len
                } else {
                    buf.bytes.len_mut()
                };
                let len = available.min(buffer.len());
                if len == 0 {
                    return Ok(0);
                }
                let mut writer = VmWriter::from(&mut buffer[..len]).to_fallible();
                let copied = buf
                    .bytes
                    .pick_fallible(head..head + Wrapping(len), &mut writer)?;
                buf.reserved = copied != 0;
                Ok(copied)
            })
        };
        let len = if nonblocking {
            reserve()?
        } else {
            self.wait_events(IoEvents::IN, None, reserve)?
        };
        if len == 0 {
            return Ok(0);
        }

        let result = write(&buffer[..len]);
        let mut buf = self.inner.buf.lock();
        if consume && let Ok(written) = result {
            buf.commit_splice(written);
        }
        buf.reserved = false;
        if buf.packets.is_empty() {
            buf.bytes.reset_if_empty();
        }
        let direct_waker = buf.direct_reader.take();
        drop(buf);
        if let Some(waker) = direct_waker {
            waker.wake_up();
        }
        if consume && result.is_ok_and(|n| n > 0) {
            self.inner.reader_state.notify_read();
        }
        // Wake readers that could not inspect the reserved prefix.
        self.inner.writer_state.notify_write();
        result
    }

    fn bytes_to_read(&self) -> usize {
        self.inner.buffer_len()
    }
}

impl Pollable for PipeHandle {
    fn poll(&self, mask: IoEvents, mut poller: Option<&mut PollHandle>) -> IoEvents {
        let mut events = IoEvents::empty();

        if self.access_mode.is_readable() {
            events |= self.inner.poll_reader(mask, poller.as_deref_mut());
        }

        if self.access_mode.is_writable() {
            events |= self.inner.poll_writer(mask, poller);
        }

        events
    }
}

impl Drop for PipeHandle {
    fn drop(&mut self) {
        if self.access_mode.is_readable() {
            let old_value = self.inner.num_reader.fetch_sub(1, Ordering::Relaxed);
            if old_value == 1 {
                self.inner.reader_state.peer_shutdown();
            }
        }

        if self.access_mode.is_writable() {
            let old_value = self.inner.num_writer.fetch_sub(1, Ordering::Relaxed);
            if old_value == 1 {
                self.inner.shutdown_writer();
            }
        }
    }
}

impl FileOps for PipeHandle {
    fn read_at(
        &self,
        _offset: usize,
        writer: &mut VmWriter,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        if !self.access_mode.is_readable() {
            return Err(errno!(EBADF, "the pipe is not opened readable"));
        }
        if !writer.has_avail() {
            return Ok(0);
        }
        if status_flags.contains(StatusFlags::O_NONBLOCK) {
            self.inner.try_read_vm(writer)
        } else {
            self.inner.read_vm_blocking(writer, self)
        }
    }

    fn write_at(
        &self,
        _offset: usize,
        reader: &mut VmReader,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        if !self.access_mode.is_writable() {
            return Err(errno!(EBADF, "the pipe is not opened writable"));
        }
        if !reader.has_remain() {
            return Ok(0);
        }
        if !status_flags.contains(StatusFlags::O_DIRECT) {
            if status_flags.contains(StatusFlags::O_NONBLOCK) {
                return self.inner.try_write_vm(reader);
            } else {
                return self.wait_events(IoEvents::OUT, None, || self.inner.try_write_vm(reader));
            }
        }
        self.write(reader, status_flags)
    }
}

impl PerOpenFileOps for PipeHandle {
    fn check_seekable(&self) -> Result<()> {
        return Err(errno!(ESPIPE, "the inode is a FIFO file"));
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        use crate::util::ioctl::common_defs::GetNumBytesToRead;

        dispatch_ioctl!(match raw_ioctl {
            cmd @ GetNumBytesToRead => {
                let bytes_to_read = self.bytes_to_read() as i32;

                cmd.write(&bytes_to_read)?;
                Ok(0)
            }
            _ => return Err(errno!(ENOTTY, "the ioctl command is unknown")),
        })
    }

    fn settable_status_flags(&self) -> SettableStatusFlags {
        SettableStatusFlags::minimal()
            .with_o_async()
            .with_o_direct()
    }
}

/// A pipe (FIFO) that provides inter-process communication.
///
/// Pipes are special files that appear in the filesystem and provide a
/// communication channel between processes. It can be opened multiple times
/// for reading, writing, or both.
///
/// A `Pipe` will maintain exactly one **pipe object** that provides actual pipe
/// functionalities when there is at least one handle opened on it.
pub(in crate::fs) struct Pipe {
    pipe: Mutex<PipeInner>,
    wait_queue: WaitQueue,
}

impl Pipe {
    /// Creates a new pipe.
    pub(crate) fn new() -> Self {
        Self {
            pipe: Mutex::new(PipeInner::default()),
            wait_queue: WaitQueue::new(),
        }
    }

    /// Opens the named pipe with the specified access mode and status flags.
    ///
    /// Returns a handle that implements `PerOpenFileOps` for performing I/O operations.
    ///
    /// The open behavior follows POSIX semantics:
    /// - Opening for read-only blocks until a writer opens the pipe.
    /// - Opening for write-only blocks until a reader opens the pipe.
    /// - Opening for read-write never blocks.
    ///
    /// If no handle of this named pipe has existed, the method will create a new pipe object.
    /// Otherwise, it will return a handle that works on the existing pipe object.
    pub(crate) fn open_named(
        &self,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        if status_flags.contains(StatusFlags::O_DIRECT) {
            return Err(errno!(EINVAL, "cannot open a named FIFO with O_DIRECT"));
        }
        self.open_handle(access_mode, status_flags, true)
    }

    /// Opens the anonymous pipe with the specified access mode and status flags.
    pub(super) fn open_anon(
        &self,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        self.open_handle(access_mode, status_flags, false)
    }

    /// Opens the pipe and returns a `PipeHandle`.
    fn open_handle(
        &self,
        access_mode: AccessMode,
        status_flags: StatusFlags,
        is_named_pipe: bool,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        let mut pipe = self.pipe.lock();
        let pipe_obj = pipe.get_or_create_pipe_obj();

        let handle = match access_mode {
            AccessMode::O_RDONLY => {
                pipe.read_count += 1;

                let old_value = pipe_obj.num_reader.fetch_add(1, Ordering::Relaxed);
                if old_value == 0 {
                    pipe_obj.reader_state.peer_activate();
                    self.wait_queue.wake_all();
                }

                let has_writer = pipe_obj.num_writer.load(Ordering::Relaxed) > 0;
                let handle = PipeHandle::new(pipe_obj, access_mode);

                // Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/fs/pipe.c#L1166-L1175>
                if is_named_pipe && !status_flags.contains(StatusFlags::O_NONBLOCK) && !has_writer {
                    let old_write_count = pipe.write_count;
                    drop(pipe);
                    self.wait_queue.pause_until(|| {
                        (old_write_count != self.pipe.lock().write_count).then_some(())
                    })?;
                }

                handle
            }
            AccessMode::O_WRONLY => {
                pipe.write_count += 1;

                let old_num_writer = pipe_obj.num_writer.fetch_add(1, Ordering::Relaxed);
                if old_num_writer == 0 {
                    pipe_obj.writer_state.activate();
                    self.wait_queue.wake_all();
                }

                let has_reader = pipe_obj.num_reader.load(Ordering::Relaxed) > 0;
                let handle = PipeHandle::new(pipe_obj, access_mode);

                // Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/fs/pipe.c#L1184-L1195>
                if is_named_pipe && !has_reader {
                    if status_flags.contains(StatusFlags::O_NONBLOCK) {
                        return Err(errno!(ENXIO, "no reader is present"));
                    }

                    let old_read_count = pipe.read_count;
                    drop(pipe);
                    self.wait_queue.pause_until(|| {
                        (old_read_count != self.pipe.lock().read_count).then_some(())
                    })?;
                }

                handle
            }
            AccessMode::O_RDWR => {
                pipe.read_count += 1;
                pipe.write_count += 1;

                let old_num_reader = pipe_obj.num_reader.fetch_add(1, Ordering::Relaxed);
                let old_num_writer = pipe_obj.num_writer.fetch_add(1, Ordering::Relaxed);
                if old_num_reader == 0 || old_num_writer == 0 {
                    self.wait_queue.wake_all();
                    pipe_obj.writer_state.activate();
                }

                PipeHandle::new(pipe_obj, access_mode)
            }
        };

        Ok(handle)
    }
}

struct PipeObj {
    buf: Mutex<PipeBuffer>,
    reader_state: Endpoint<EndpointState>,
    writer_state: Endpoint<EndpointState>,
    num_reader: AtomicUsize,
    num_writer: AtomicUsize,
}

impl PipeObj {
    fn new() -> Arc<Self> {
        let capacity = default_pipe_capacity();
        let (writer_state, reader_state) =
            Endpoint::new_pair(EndpointState::default(), EndpointState::default());
        Arc::new(Self {
            buf: Mutex::new(PipeBuffer::new(RingBuffer::new(capacity))),
            reader_state,
            writer_state,
            num_reader: AtomicUsize::new(0),
            num_writer: AtomicUsize::new(0),
        })
    }

    fn shutdown_writer(&self) {
        self.writer_state.shutdown();
        let direct_waker = self.buf.lock().direct_reader.take();
        if let Some(waker) = direct_waker {
            waker.wake_up();
        }
    }

    fn read_vm_blocking(&self, writer: &mut VmWriter, handle: &PipeHandle) -> Result<usize> {
        let mut cached_waiter: Option<(Waiter, Arc<Waker>)> = None;
        let result = loop {
            let mut need_notify_writer = false;
            let mut now_empty = false;
            let wait_res = {
                let mut buf = self.buf.lock();
                if !buf.reserved && buf.bytes.len_mut() > 0 {
                    let prev_free = buf.bytes.free_len_mut();
                    need_notify_writer = prev_free < PIPE_BUF;
                    let res = buf.read_vm(writer);
                    now_empty = buf.bytes.len_mut() == 0;
                    if now_empty && buf.packets.is_empty() {
                        buf.bytes.reset_if_empty();
                    }
                    Ok(Some(res))
                } else if self.reader_state.is_peer_shutdown() {
                    Ok(Some(Ok(0)))
                } else if buf.direct_reader.is_some() {
                    // Rare multi-reader contention: fall back to the general poller path.
                    Err(())
                } else {
                    let (_, waker) = cached_waiter.get_or_insert_with(|| {
                        ostd::task::Task::current()
                            .and_then(|t| t.as_thread_local()?.take_cached_waker())
                            .map(|wk| (Waiter::from_cached_waker(wk.clone()), wk))
                            .unwrap_or_else(Waiter::new_pair)
                    });
                    buf.direct_reader = Some(waker.clone());
                    Ok(None)
                }
            };

            match wait_res {
                Ok(Some(res)) => {
                    if let Ok(read_len) = res
                        && read_len > 0
                    {
                        if need_notify_writer {
                            self.reader_state.notify_read();
                        } else if now_empty {
                            self.reader_state.invalidate_self_if_cached();
                        }
                    }
                    break res;
                }
                Ok(None) => {
                    let (waiter, waker) = cached_waiter.as_ref().unwrap();
                    let no_timeout: Option<&core::time::Duration> = None;
                    if let Err(err) = waiter.pause_timeout(&TimeoutExt::from(no_timeout)) {
                        let mut buf = self.buf.lock();
                        if buf
                            .direct_reader
                            .as_ref()
                            .is_some_and(|registered| Arc::ptr_eq(registered, waker))
                        {
                            buf.direct_reader = None;
                        }
                        break Err(err);
                    }
                }
                Err(()) => {
                    break handle.wait_events(IoEvents::IN, None, || self.try_read_vm(writer));
                }
            }
        };

        if let Some((waiter, _)) = cached_waiter
            && let Some(task) = ostd::task::Task::current()
            && let Some(tl) = task.as_thread_local()
        {
            tl.put_cached_waker(waiter.into_waker());
        }

        result
    }

    fn try_read_vm(&self, writer: &mut VmWriter) -> Result<usize> {
        let mut need_notify_writer = false;
        let mut now_empty = false;
        let read = || {
            let mut buf = self.buf.lock();
            let prev_free = buf.bytes.free_len_mut();
            need_notify_writer = prev_free < PIPE_BUF || buf.reserved;
            let res = buf.read_vm(writer);
            now_empty = buf.bytes.len_mut() == 0;
            if now_empty && !buf.reserved && buf.packets.is_empty() {
                buf.bytes.reset_if_empty();
            }
            res
        };

        let read_len = self.reader_state.read_with(read)?;
        if read_len > 0 {
            if need_notify_writer {
                self.reader_state.notify_read();
            } else if now_empty {
                self.reader_state.invalidate_self_if_cached();
            }
        }

        Ok(read_len)
    }

    fn try_read(&self, writer: &mut dyn MultiWrite) -> Result<usize> {
        let mut need_notify_writer = false;
        let mut now_empty = false;
        let read = || {
            let mut buf = self.buf.lock();
            let prev_free = buf.bytes.free_len_mut();
            need_notify_writer = prev_free < PIPE_BUF || buf.reserved;
            let res = buf.read(writer);
            now_empty = buf.bytes.len_mut() == 0;
            if now_empty && !buf.reserved && buf.packets.is_empty() {
                buf.bytes.reset_if_empty();
            }
            res
        };

        let read_len = self.reader_state.read_with(read)?;
        if read_len > 0 {
            if need_notify_writer {
                self.reader_state.notify_read();
            } else if now_empty {
                self.reader_state.invalidate_self_if_cached();
            }
        }

        Ok(read_len)
    }

    fn try_write_vm(&self, reader: &mut VmReader) -> Result<usize> {
        let mut need_notify_reader = false;
        let mut need_invalidate_writer = false;
        let mut direct_waker = None;
        let write = || {
            let mut buf = self.buf.lock();
            let total_len = reader.remain();
            let free_len = buf.bytes.free_len_mut();
            if total_len <= PIPE_BUF && free_len < total_len {
                return Ok(0);
            }
            need_notify_reader = buf.bytes.len_mut() == 0;
            let write_len = buf.write_vm(reader, free_len)?;
            if write_len > 0 {
                direct_waker = buf.direct_reader.take();
            }
            need_invalidate_writer = free_len - write_len < PIPE_BUF;
            Ok(write_len)
        };

        let res = self.writer_state.write_with(write);
        if let Some(waker) = direct_waker {
            waker.wake_up();
        }
        if res.is_ok() {
            if need_notify_reader {
                self.writer_state
                    .notify_peer_write_serialized(need_invalidate_writer);
            } else if need_invalidate_writer {
                self.writer_state.invalidate_self_if_cached();
            }
        }
        if res.is_err_and(|e| e.error() == Errno::EPIPE)
            && let Some(posix_thread) = current_thread!().as_posix_thread()
        {
            posix_thread.enqueue_signal(Box::new(UserSignal::new(
                SIGPIPE,
                UserSignalKind::Kill,
                posix_thread.process().pid(),
                posix_thread.credentials().ruid(),
            )));
        }
        res
    }

    fn try_write(&self, reader: &mut dyn MultiRead, packet: bool) -> Result<usize> {
        let mut need_notify_reader = true;
        let mut need_invalidate_writer = true;
        let mut direct_waker = None;
        let write = || {
            let mut buf = self.buf.lock();
            if packet {
                let n = buf.write_packet(reader)?;
                if n > 0 {
                    direct_waker = buf.direct_reader.take();
                }
                return Ok(n);
            }

            let total_len = reader.sum_lens();
            let free_len = buf.bytes.free_len_mut();
            if total_len <= PIPE_BUF && free_len < total_len {
                // No sufficient space for an atomic write
                return Ok(0);
            }
            need_notify_reader = buf.bytes.len_mut() == 0;
            let write_len = buf.write_multi(reader, free_len)?;
            if write_len > 0 {
                direct_waker = buf.direct_reader.take();
            }
            need_invalidate_writer = free_len - write_len < PIPE_BUF;
            Ok(write_len)
        };

        let res = self.writer_state.write_with(write);
        if let Some(waker) = direct_waker {
            waker.wake_up();
        }
        if res.is_ok() {
            if need_notify_reader {
                self.writer_state
                    .notify_peer_write_serialized(need_invalidate_writer);
            } else if need_invalidate_writer {
                self.writer_state.invalidate_self_if_cached();
            }
        }
        if res.is_err_and(|e| e.error() == Errno::EPIPE)
            && let Some(posix_thread) = current_thread!().as_posix_thread()
        {
            posix_thread.enqueue_signal(Box::new(UserSignal::new(
                SIGPIPE,
                UserSignalKind::Kill,
                posix_thread.process().pid(),
                posix_thread.credentials().ruid(),
            )));
        }
        res
    }

    fn finish_write(&self, res: Result<usize>) -> Result<usize> {
        if res.is_ok() {
            self.writer_state.notify_write();
        }
        if res.is_err_and(|e| e.error() == Errno::EPIPE)
            && let Some(posix_thread) = current_thread!().as_posix_thread()
        {
            posix_thread.enqueue_signal(Box::new(UserSignal::new(
                SIGPIPE,
                UserSignalKind::Kill,
                posix_thread.process().pid(),
                posix_thread.credentials().ruid(),
            )));
        }

        res
    }

    fn buffer_len(&self) -> usize {
        let mut buf = self.buf.lock();
        buf.bytes.len_mut() - buf.padding
    }

    fn poll_reader(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.reader_state.poll_with(mask, poller, || {
            let mut events = IoEvents::empty();
            if self.reader_state.is_peer_shutdown() {
                events |= IoEvents::HUP;
            }
            let mut buf = self.buf.lock();
            if !buf.reserved && buf.bytes.len_mut() > 0 {
                events |= IoEvents::IN;
            }
            events
        })
    }

    fn poll_writer(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.writer_state.poll_with(mask, poller, || {
            if self.writer_state.is_shutdown() {
                IoEvents::ERR | IoEvents::OUT
            } else if self.buf.lock().bytes.free_len_mut() >= PIPE_BUF {
                IoEvents::OUT
            } else {
                IoEvents::empty()
            }
        })
    }

    /// Returns the capacity of the ring buffer in bytes (`F_GETPIPE_SZ`).
    fn capacity(&self) -> usize {
        self.buf.lock().bytes.capacity()
    }

    /// Replaces the ring buffer with one of `requested` bytes, preserving the
    /// buffered data (`F_SETPIPE_SZ`).
    ///
    /// The size is rounded up to a power of two, which the ring buffer
    /// requires and which matches Linux's page-based rounding.
    fn resize(&self, requested: usize, ctx: &Context) -> Result<usize> {
        let new_capacity = super::round_pipe_size(requested)?;

        let mut buf = self.buf.lock();

        if new_capacity == buf.bytes.capacity() {
            return Ok(new_capacity);
        }

        // Shrinking remains permitted when a limit was lowered after creation.
        // Check against the current capacity while locked.
        if new_capacity > buf.bytes.capacity() && new_capacity > super::pipe_max_size() {
            check_pipe_size_privilege(ctx.posix_thread)?;
        }

        let buffered = buf.bytes.len_mut();
        if new_capacity < buffered {
            return Err(errno!(
                EBUSY,
                "the new capacity is smaller than the buffered data"
            ));
        }

        let Some(mut new_bytes) = RingBuffer::try_new(new_capacity) else {
            return Err(errno!(ENOMEM, "cannot allocate the new pipe buffer"));
        };
        // Preserve the old ring until allocation and copying have both succeeded.
        // In particular, ENOMEM must not consume the pipe's existing contents.
        if buffered > 0 {
            let mut writer = new_bytes.segment().writer().to_fallible();
            let head = buf.bytes.head_mut();
            let copied = buf
                .bytes
                .pick_fallible(head..head + Wrapping(buffered), &mut writer)?;
            debug_assert_eq!(copied, buffered);
        }
        new_bytes.commit_write_mut(buffered);
        let old_head = buf.bytes.head_mut();
        for packet in &mut buf.packets {
            packet.start -= old_head;
        }
        buf.bytes = new_bytes;
        drop(buf);

        // Resizing can make a full pipe writable without a read. Invalidate
        // cached readiness and wake blocked write/poll/epoll callers.
        self.reader_state.notify_read();

        Ok(new_capacity)
    }
}

#[derive(Default)]
struct PipeInner {
    // Holding a weak reference here ensures that the pipe object (including
    // the buffer data) will be dropped when no handle is open on the pipe.
    // This is consistent with Linux behavior.
    pipe_obj: Weak<PipeObj>,
    read_count: Wrapping<usize>,
    write_count: Wrapping<usize>,
}

impl PipeInner {
    fn get_or_create_pipe_obj(&mut self) -> Arc<PipeObj> {
        if let Some(pipe_obj) = self.pipe_obj.upgrade() {
            return pipe_obj;
        }

        let pipe_obj = PipeObj::new();
        self.pipe_obj = Arc::downgrade(&pipe_obj);

        pipe_obj
    }
}

#[cfg(not(ktest))]
const DEFAULT_PIPE_BUF_SIZE: usize = 65536;
#[cfg(ktest)]
const DEFAULT_PIPE_BUF_SIZE: usize = 2;

/// Maximum number of bytes guaranteed to be written to a pipe atomically.
///
/// If the number of bytes to be written is less than the threshold, the write must be atomic.
/// A non-blocking atomic write may fail with `EAGAIN`, even if there is room for a partial write.
/// In other words, a partial write is not allowed for an atomic write.
///
/// For more details, see the description of `PIPE_BUF` in
/// <https://man7.org/linux/man-pages/man7/pipe.7.html>.
#[cfg(not(ktest))]
const PIPE_BUF: usize = 4096;
#[cfg(ktest)]
const PIPE_BUF: usize = 2;

fn check_pipe_size_privilege(thread: &PosixThread) -> Result<()> {
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        UserNamespace::get_init_singleton(),
        thread,
        CapSet::SYS_RESOURCE,
    ))
}

fn default_pipe_capacity() -> usize {
    let limit = super::pipe_max_size();
    if DEFAULT_PIPE_BUF_SIZE > limit
        && let Some(thread) = Thread::current()
        && let Some(posix_thread) = thread.as_posix_thread()
        && check_pipe_size_privilege(posix_thread).is_err()
    {
        limit
    } else {
        DEFAULT_PIPE_BUF_SIZE
    }
}

/// A packet occupies one PIPE_BUF-sized slot, including its unused tail. This
/// bounds both the number of outstanding packets and their metadata by pipe
/// capacity. Ordinary stream writes use the byte ring directly.
struct Packet {
    start: Wrapping<usize>,
    padding: usize,
    len: usize,
}

struct PipeBuffer {
    bytes: RingBuffer<u8>,
    packets: VecDeque<Packet>,
    direct_reader: Option<Arc<Waker>>,
    reserved: bool,
    padding: usize,
}

impl PipeBuffer {
    fn new(bytes: RingBuffer<u8>) -> Self {
        Self {
            bytes,
            packets: VecDeque::new(),
            direct_reader: None,
            reserved: false,
            padding: 0,
        }
    }

    #[inline(always)]
    fn write_vm(&mut self, reader: &mut VmReader, free_len: usize) -> Result<usize> {
        let cap = self.bytes.capacity();
        let max_len = free_len.min(reader.remain());
        if max_len == 0 {
            return Ok(0);
        }
        let offset = self.bytes.tail_mut().0 & (cap - 1);
        let write_len = if offset + max_len > cap {
            let first = cap - offset;
            let mut w1 = self.bytes.segment().writer();
            w1.skip(offset).limit(first);
            let n1 = match w1.write_fallible(reader) {
                Ok(n) => n,
                Err((_, n)) if n > 0 => {
                    self.bytes.commit_write_mut(n);
                    return Ok(n);
                }
                Err((e, _)) => return Err(Error::from(e)),
            };
            let mut w2 = self.bytes.segment().writer();
            w2.limit(max_len - first);
            let n2 = match w2.write_fallible(reader) {
                Ok(n) => n,
                Err((_, n)) if n1 + n > 0 => n,
                Err((e, _)) => return Err(Error::from(e)),
            };
            n1 + n2
        } else {
            let mut w = self.bytes.segment().writer();
            w.skip(offset).limit(max_len);
            match w.write_fallible(reader) {
                Ok(n) => n,
                Err((_, n)) if n > 0 => n,
                Err((e, _)) => return Err(Error::from(e)),
            }
        };
        self.bytes.commit_write_mut(write_len);
        Ok(write_len)
    }

    fn write_multi(&mut self, reader: &mut dyn MultiRead, max_len: usize) -> Result<usize> {
        let cap = self.bytes.capacity();
        let offset = self.bytes.tail_mut().0 & (cap - 1);
        let write_len = if offset + max_len > cap {
            let mut total = 0;
            let mut w1 = self.bytes.segment().writer();
            w1.skip(offset).limit(cap - offset);
            total += reader.read(&mut w1)?;
            let mut w2 = self.bytes.segment().writer();
            w2.limit(max_len - (cap - offset));
            total += reader.read(&mut w2)?;
            total
        } else {
            let mut w = self.bytes.segment().writer();
            w.skip(offset).limit(max_len);
            reader.read(&mut w)?
        };
        self.bytes.commit_write_mut(write_len);
        Ok(write_len)
    }

    fn write_packet(&mut self, input: &mut dyn MultiRead) -> Result<usize> {
        if self.bytes.free_len_mut() < PIPE_BUF {
            return Ok(0);
        }
        if self.packets.try_reserve(1).is_err() {
            return Err(errno!(ENOMEM, "cannot reserve pipe packet metadata"));
        }
        let start = self.bytes.tail_mut();
        let len = self.write_multi(input, PIPE_BUF)?;
        self.bytes.commit_write_mut(PIPE_BUF - len);
        self.padding += PIPE_BUF - len;
        self.packets.push_back(Packet {
            start,
            len,
            padding: PIPE_BUF - len,
        });
        Ok(len)
    }

    // A short splice must preserve the unsent suffix, including packet framing.
    fn commit_splice(&mut self, written: usize) {
        let head = self.bytes.head_mut();
        self.bytes.commit_read_mut(written);
        let Some(packet) = self.packets.front_mut() else {
            return;
        };
        let prefix = (packet.start - head).0;
        if written <= prefix {
            return;
        }
        let taken = written - prefix;
        packet.start += Wrapping(taken);
        packet.len -= taken;
        if packet.len == 0 {
            self.bytes.commit_read_mut(packet.padding);
            self.padding -= packet.padding;
            self.packets.pop_front();
        }
    }

    #[inline(always)]
    fn read_vm(&mut self, output: &mut VmWriter) -> Result<usize> {
        if self.reserved {
            return Err(errno!(EAGAIN));
        }
        if self.packets.is_empty() {
            let avail = self.bytes.len_mut().min(output.avail());
            if avail == 0 {
                return Ok(0);
            }
            let cap = self.bytes.capacity();
            let offset = self.bytes.head_mut().0 & (cap - 1);
            let read_len = if offset + avail > cap {
                let first = cap - offset;
                let mut r1 = self.bytes.segment().reader();
                r1.skip(offset).limit(first);
                let n1 = match r1.read_fallible(output) {
                    Ok(n) => n,
                    Err((_, n)) if n > 0 => {
                        self.bytes.commit_read_mut(n);
                        return Ok(n);
                    }
                    Err((e, _)) => return Err(Error::from(e)),
                };
                let mut r2 = self.bytes.segment().reader();
                r2.limit(avail - first);
                let n2 = match r2.read_fallible(output) {
                    Ok(n) => n,
                    Err((_, n)) if n1 + n > 0 => n,
                    Err((e, _)) => return Err(Error::from(e)),
                };
                n1 + n2
            } else {
                let mut r = self.bytes.segment().reader();
                r.skip(offset).limit(avail);
                match r.read_fallible(output) {
                    Ok(n) => n,
                    Err((_, n)) if n > 0 => n,
                    Err((e, _)) => return Err(Error::from(e)),
                }
            };
            self.bytes.commit_read_mut(read_len);
            return Ok(read_len);
        }
        self.read(output)
    }

    fn read(&mut self, output: &mut dyn MultiWrite) -> Result<usize> {
        if self.reserved {
            return Err(errno!(EAGAIN));
        }
        let head = self.bytes.head_mut();
        let Some(packet) = self.packets.front() else {
            let len = self.bytes.len_mut();
            let n = self
                .bytes
                .pick_fallible(head..head + Wrapping(len), output)?;
            self.bytes.commit_read_mut(n);
            return Ok(n);
        };

        // A stream prefix can share a read with the following packet. Stop
        // at that packet's end, even if the caller supplied a larger buffer.
        let prefix = (packet.start - head).0;
        let max_len = self.bytes.len_mut().min(prefix + packet.len);
        let n = self
            .bytes
            .pick_fallible(head..head + Wrapping(max_len), output)?;
        self.bytes.commit_read_mut(n);
        if n > prefix {
            self.bytes
                .commit_read_mut(packet.len + packet.padding - (n - prefix));
            self.padding -= packet.padding;
            self.packets.pop_front();
        }
        Ok(n)
    }
}

#[cfg(ktest)]
mod test {
    use core::sync::atomic::{self, AtomicBool};

    use ostd::prelude::*;

    use super::*;
    use crate::{
        prelude::Result,
        thread::{Thread, kernel_thread::ThreadOptions},
    };

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Ordering {
        WriteThenRead,
        ReadThenWrite,
    }

    fn test_blocking<W, R>(write: W, read: R, ordering: Ordering)
    where
        W: FnOnce(Box<dyn PerOpenFileOps>) + Send + 'static,
        R: FnOnce(Box<dyn PerOpenFileOps>) + Send + 'static,
    {
        let pipe = Pipe::new();
        let reader = pipe
            .open_anon(AccessMode::O_RDONLY, StatusFlags::empty())
            .unwrap();
        let writer = pipe
            .open_anon(AccessMode::O_WRONLY, StatusFlags::empty())
            .unwrap();

        let signal_writer = Arc::new(AtomicBool::new(false));
        let signal_reader = signal_writer.clone();

        let writer = ThreadOptions::new(move || {
            if ordering == Ordering::ReadThenWrite {
                while !signal_writer.load(atomic::Ordering::Relaxed) {
                    Thread::yield_now();
                }
            } else {
                signal_writer.store(true, atomic::Ordering::Relaxed);
            }

            write(writer);
        })
        .spawn();

        let reader = ThreadOptions::new(move || {
            if ordering == Ordering::WriteThenRead {
                while !signal_reader.load(atomic::Ordering::Relaxed) {
                    Thread::yield_now();
                }
            } else {
                signal_reader.store(true, atomic::Ordering::Relaxed);
            }

            read(reader);
        })
        .spawn();

        writer.join();
        reader.join();
    }

    #[ktest]
    fn read_empty() {
        test_blocking(
            |writer| {
                assert_eq!(write(writer.as_ref(), &[1]).unwrap(), 1);
            },
            |reader| {
                let mut buf = [0; 1];
                assert_eq!(read(reader.as_ref(), &mut buf).unwrap(), 1);
                assert_eq!(&buf, &[1]);
            },
            Ordering::ReadThenWrite,
        );
    }

    #[ktest]
    fn write_full() {
        test_blocking(
            |writer| {
                assert_eq!(write(writer.as_ref(), &[1, 2, 3]).unwrap(), 2);
                assert_eq!(write(writer.as_ref(), &[2]).unwrap(), 1);
            },
            |reader| {
                let mut buf = [0; 3];
                assert_eq!(read(reader.as_ref(), &mut buf).unwrap(), 2);
                assert_eq!(&buf[..2], &[1, 2]);
                assert_eq!(read(reader.as_ref(), &mut buf).unwrap(), 1);
                assert_eq!(&buf[..1], &[2]);
            },
            Ordering::WriteThenRead,
        );
    }

    #[ktest]
    fn read_closed() {
        test_blocking(
            drop,
            |reader| {
                let mut buf = [0; 1];
                assert_eq!(read(reader.as_ref(), &mut buf).unwrap(), 0);
            },
            Ordering::ReadThenWrite,
        );
    }

    #[ktest]
    fn write_closed() {
        test_blocking(
            |writer| {
                assert_eq!(write(writer.as_ref(), &[1, 2, 3]).unwrap(), 2);
                assert_eq!(
                    write(writer.as_ref(), &[2]).unwrap_err().error(),
                    Errno::EPIPE
                );
            },
            drop,
            Ordering::WriteThenRead,
        );
    }

    #[ktest]
    fn write_atomicity() {
        test_blocking(
            |writer| {
                assert_eq!(write(writer.as_ref(), &[1]).unwrap(), 1);
                assert_eq!(write(writer.as_ref(), &[1, 2]).unwrap(), 2);
            },
            |reader| {
                let mut buf = [0; 3];
                assert_eq!(read(reader.as_ref(), &mut buf).unwrap(), 1);
                assert_eq!(&buf[..1], &[1]);
                assert_eq!(read(reader.as_ref(), &mut buf).unwrap(), 2);
                assert_eq!(&buf[..2], &[1, 2]);
            },
            Ordering::WriteThenRead,
        );
    }

    fn read(reader: &dyn PerOpenFileOps, buf: &mut [u8]) -> Result<usize> {
        reader.read_at(
            0,
            &mut VmWriter::from(buf).to_fallible(),
            StatusFlags::empty(),
        )
    }

    fn write(writer: &dyn PerOpenFileOps, buf: &[u8]) -> Result<usize> {
        writer.write_at(
            0,
            &mut VmReader::from(buf).to_fallible(),
            StatusFlags::empty(),
        )
    }
}

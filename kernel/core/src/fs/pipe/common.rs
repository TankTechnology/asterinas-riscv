// SPDX-License-Identifier: MPL-2.0

use core::{
    num::Wrapping,
    sync::atomic::{AtomicUsize, Ordering},
};

use ostd::{mm::io::util::HasVmReaderWriter, sync::WaitQueue};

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
        posix_thread::{AsPosixThread, PosixThread},
        signal::{
            PollHandle, Pollable,
            constants::SIGPIPE,
            signals::user::{UserSignal, UserSignalKind},
        },
    },
    security::lsm::hooks as lsm_hooks,
    thread::Thread,
    util::{
        MultiRead, MultiWrite,
        ioctl::RawIoctl,
        ring_buffer::{
            ConsumerU8Ext, ProducerU8Ext, RbConsumer, RbProducer, RingBuffer, RingBufferU8Ext,
        },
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
            self.inner.reader.try_read(writer)
        } else {
            self.wait_events(IoEvents::IN, None, || self.inner.reader.try_read(writer))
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

    /// Appends a whole record from a nonblocking source. While the producer
    /// is locked, `take` may consume one record fitting (capacity, free space).
    /// An empty source returns None, a full pipe returns EAGAIN.
    pub(crate) fn try_splice_record(
        &self,
        take: impl FnOnce(usize, usize) -> Result<Option<Vec<u8>>>,
    ) -> Result<Option<usize>> {
        if !self.access_mode.is_writable() {
            return Err(errno!(EBADF));
        }
        let writer = &self.inner.writer;
        let mut producer = writer.producer.lock();
        if writer.state.is_shutdown() {
            drop(producer);
            return self.inner.finish_write(Err(errno!(EPIPE))).map(Some);
        }
        let Some(record) = take(producer.capacity(), producer.free_len())? else {
            return Ok(None);
        };
        producer.push_slice(&record).ok_or_else(|| errno!(EIO))?;
        drop(producer);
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
        let reader = &self.inner.reader;
        let mut reserve = || {
            reader.state.read_with(|| {
                let mut consumer = reader.consumer.lock();
                if consumer.reserved {
                    return Err(errno!(EAGAIN));
                }
                let head = consumer.bytes.head();
                let available = consumer.packets.front().map_or_else(
                    || consumer.bytes.len(),
                    |packet| (packet.start - head).0 + packet.len,
                );
                let len = available.min(buffer.len());
                if len == 0 {
                    return Ok(0);
                }
                let mut writer = VmWriter::from(&mut buffer[..len]).to_fallible();
                let copied = consumer
                    .bytes
                    .ring_buffer()
                    .pick_fallible(head..head + Wrapping(len), &mut writer)?;
                consumer.reserved = copied != 0;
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
        let mut consumer = reader.consumer.lock();
        if consume && let Ok(written) = result {
            consumer.commit_splice(written);
        }
        consumer.reserved = false;
        drop(consumer);
        if consume && result.is_ok_and(|n| n > 0) {
            reader.state.notify_read();
        }
        // Wake readers that could not inspect the reserved prefix.
        self.inner.writer.state.notify_write();
        result
    }

    fn bytes_to_read(&self) -> usize {
        self.inner.reader.buffer_len()
    }
}

impl Pollable for PipeHandle {
    fn poll(&self, mask: IoEvents, mut poller: Option<&mut PollHandle>) -> IoEvents {
        let mut events = IoEvents::empty();

        if self.access_mode.is_readable() {
            events |= self.inner.reader.poll(mask, poller.as_deref_mut());
        }

        if self.access_mode.is_writable() {
            events |= self.inner.writer.poll(mask, poller);
        }

        events
    }
}

impl Drop for PipeHandle {
    fn drop(&mut self) {
        if self.access_mode.is_readable() {
            let old_value = self.inner.num_reader.fetch_sub(1, Ordering::Relaxed);
            if old_value == 1 {
                self.inner.reader.peer_shutdown();
            }
        }

        if self.access_mode.is_writable() {
            let old_value = self.inner.num_writer.fetch_sub(1, Ordering::Relaxed);
            if old_value == 1 {
                self.inner.writer.shutdown();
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
        self.read(writer, status_flags)
    }

    fn write_at(
        &self,
        _offset: usize,
        reader: &mut VmReader,
        status_flags: StatusFlags,
    ) -> Result<usize> {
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
                    pipe_obj.reader.peer_activate();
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
                    pipe_obj.writer.activate();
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
                    pipe_obj.writer.activate();
                }

                PipeHandle::new(pipe_obj, access_mode)
            }
        };

        Ok(handle)
    }
}

struct PipeObj {
    reader: PipeReader,
    writer: PipeWriter,
    num_reader: AtomicUsize,
    num_writer: AtomicUsize,
}

impl PipeObj {
    fn new() -> Arc<Self> {
        let (reader, writer) = new_pair();
        Arc::new(Self {
            reader,
            writer,
            num_reader: AtomicUsize::new(0),
            num_writer: AtomicUsize::new(0),
        })
    }

    fn try_write(&self, reader: &mut dyn MultiRead, packet: bool) -> Result<usize> {
        let mut need_notify_reader = true;
        let write = || {
            if packet {
                let mut buffer = self.reader.consumer.lock();
                return buffer.write_packet(&mut self.writer.producer.lock(), reader);
            }

            let mut producer = self.writer.producer.lock();
            let total_len = reader.sum_lens();
            if total_len <= PIPE_BUF && producer.free_len() < total_len {
                // No sufficient space for an atomic write
                return Ok(0);
            }
            need_notify_reader = producer.is_empty();
            producer.write_fallible(reader)
        };

        let res = self.writer.state.write_with(write);
        if res.is_ok() && need_notify_reader {
            self.writer.state.notify_write();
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
            self.writer.state.notify_write();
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

    /// Returns the capacity of the ring buffer in bytes (`F_GETPIPE_SZ`).
    fn capacity(&self) -> usize {
        self.reader.consumer.lock().bytes.capacity()
    }

    /// Replaces the ring buffer with one of `requested` bytes, preserving the
    /// buffered data (`F_SETPIPE_SZ`).
    ///
    /// The size is rounded up to a power of two, which the ring buffer
    /// requires and which matches Linux's page-based rounding.
    fn resize(&self, requested: usize, ctx: &Context) -> Result<usize> {
        let new_capacity = super::round_pipe_size(requested)?;

        // Packet writes and resizing both lock the consumer before the producer.
        let mut consumer = self.reader.consumer.lock();
        let mut producer = self.writer.producer.lock();

        if new_capacity == consumer.bytes.capacity() {
            return Ok(new_capacity);
        }

        // Shrinking remains permitted when a limit was lowered after creation.
        // Check against the current capacity while both endpoints are locked.
        if new_capacity > consumer.bytes.capacity() && new_capacity > super::pipe_max_size() {
            check_pipe_size_privilege(ctx.posix_thread)?;
        }

        let buffered = consumer.bytes.len();
        if new_capacity < buffered {
            return Err(errno!(
                EBUSY,
                "the new capacity is smaller than the buffered data"
            ));
        }

        let Some((new_producer, new_consumer)) =
            RingBuffer::try_new(new_capacity).map(|buffer| buffer.split())
        else {
            return Err(errno!(ENOMEM, "cannot allocate the new pipe buffer"));
        };
        // Preserve the old ring until allocation and copying have both succeeded.
        // In particular, ENOMEM must not consume the pipe's existing contents.
        if buffered > 0 {
            let mut writer = new_producer.segment().writer().to_fallible();
            let head = consumer.bytes.head();
            let copied = consumer
                .bytes
                .ring_buffer()
                .pick_fallible(head..head + Wrapping(buffered), &mut writer)?;
            debug_assert_eq!(copied, buffered);
        }
        new_producer.commit_write(buffered);
        let old_head = consumer.bytes.head();
        for packet in &mut consumer.packets {
            packet.start -= old_head;
        }
        consumer.bytes = new_consumer;
        *producer = new_producer;
        drop(producer);
        drop(consumer);

        // Resizing can make a full pipe writable without a read. Invalidate
        // cached readiness and wake blocked write/poll/epoll callers.
        self.reader.state.notify_read();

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

fn new_pair() -> (PipeReader, PipeWriter) {
    let limit = super::pipe_max_size();
    let capacity = if DEFAULT_PIPE_BUF_SIZE > limit
        && let Some(thread) = Thread::current()
        && let Some(posix_thread) = thread.as_posix_thread()
        && check_pipe_size_privilege(posix_thread).is_err()
    {
        limit
    } else {
        DEFAULT_PIPE_BUF_SIZE
    };
    new_pair_with_capacity(capacity)
}

fn new_pair_with_capacity(capacity: usize) -> (PipeReader, PipeWriter) {
    let (producer, consumer) = RingBuffer::new(capacity).split();
    let (producer_state, consumer_state) =
        Endpoint::new_pair(EndpointState::default(), EndpointState::default());

    (
        PipeReader::new(consumer, consumer_state),
        PipeWriter::new(producer, producer_state),
    )
}

/// A packet occupies one PIPE_BUF-sized slot, including its unused tail. This
/// bounds both the number of outstanding packets and their metadata by pipe
/// capacity. Ordinary stream writes use the byte ring directly.
struct Packet {
    start: Wrapping<usize>,
    padding: usize,
    len: usize,
}

struct ReadBuffer {
    bytes: RbConsumer<u8>,
    packets: VecDeque<Packet>,
    reserved: bool,
    padding: usize,
}

impl ReadBuffer {
    fn write_packet(
        &mut self,
        producer: &mut RbProducer<u8>,
        input: &mut dyn MultiRead,
    ) -> Result<usize> {
        if producer.free_len() < PIPE_BUF {
            return Ok(0);
        }
        if self.packets.try_reserve(1).is_err() {
            return Err(errno!(ENOMEM, "cannot reserve pipe packet metadata"));
        }
        let start = producer.tail();
        let len = producer.write_fallible_with_max_len(input, PIPE_BUF)?;
        producer.commit_write(PIPE_BUF - len);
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
        let head = self.bytes.head();
        self.bytes.commit_read(written);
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
            self.bytes.skip(packet.padding);
            self.padding -= packet.padding;
            self.packets.pop_front();
        }
    }

    fn read(&mut self, output: &mut dyn MultiWrite) -> Result<usize> {
        if self.reserved {
            return Err(errno!(EAGAIN));
        }
        let Some(packet) = self.packets.front() else {
            return self.bytes.read_fallible(output);
        };

        // A stream prefix can share a read with the following packet. Stop
        // at that packet's end, even if the caller supplied a larger buffer.
        let prefix = (packet.start - self.bytes.head()).0;
        let n = self
            .bytes
            .read_fallible_with_max_len(output, prefix + packet.len)?;
        if n > prefix {
            self.bytes.skip(packet.len + packet.padding - (n - prefix));
            self.padding -= packet.padding;
            self.packets.pop_front();
        }
        Ok(n)
    }
}

struct PipeReader {
    consumer: Mutex<ReadBuffer>,
    state: Endpoint<EndpointState>,
}

impl PipeReader {
    fn new(consumer: RbConsumer<u8>, state: Endpoint<EndpointState>) -> Self {
        Self {
            consumer: Mutex::new(ReadBuffer {
                bytes: consumer,
                packets: VecDeque::new(),
                reserved: false,
                padding: 0,
            }),
            state,
        }
    }

    fn try_read(&self, writer: &mut dyn MultiWrite) -> Result<usize> {
        let mut need_notify_writer = false;
        let read = || {
            let mut consumer = self.consumer.lock();
            // `PipeWriter::check_io_events` reports `IoEvents::OUT` iff `free_len >= PIPE_BUF`.
            // If the pipe already had >= PIPE_BUF free bytes and no reserved splice prefix,
            // no writer can be blocked on `IoEvents::OUT`, so we can skip `notify_read()`.
            let prev_free = consumer.bytes.capacity() - consumer.bytes.len();
            need_notify_writer = prev_free < PIPE_BUF || consumer.reserved;
            consumer.read(writer)
        };

        let read_len = self.state.read_with(read)?;
        if read_len > 0 && need_notify_writer {
            self.state.notify_read();
        }

        Ok(read_len)
    }

    fn buffer_len(&self) -> usize {
        let consumer = self.consumer.lock();
        consumer.bytes.len() - consumer.padding
    }

    fn peer_shutdown(&self) {
        self.state.peer_shutdown();
    }

    fn peer_activate(&self) {
        self.state.peer_activate();
    }

    fn check_io_events(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        if self.state.is_peer_shutdown() {
            events |= IoEvents::HUP;
        }
        let consumer = self.consumer.lock();
        if !consumer.reserved && !consumer.bytes.is_empty() {
            events |= IoEvents::IN;
        }
        events
    }
}

impl Pollable for PipeReader {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.state
            .poll_with(mask, poller, || self.check_io_events())
    }
}

struct PipeWriter {
    producer: Mutex<RbProducer<u8>>,
    state: Endpoint<EndpointState>,
}

impl PipeWriter {
    fn new(producer: RbProducer<u8>, state: Endpoint<EndpointState>) -> Self {
        Self {
            producer: Mutex::new(producer),
            state,
        }
    }

    fn shutdown(&self) {
        self.state.shutdown();
    }

    fn activate(&self) {
        self.state.activate();
    }

    fn check_io_events(&self) -> IoEvents {
        if self.state.is_shutdown() {
            IoEvents::ERR | IoEvents::OUT
        } else if self.producer.lock().free_len() >= PIPE_BUF {
            IoEvents::OUT
        } else {
            IoEvents::empty()
        }
    }
}

impl Pollable for PipeWriter {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.state
            .poll_with(mask, poller, || self.check_io_events())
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

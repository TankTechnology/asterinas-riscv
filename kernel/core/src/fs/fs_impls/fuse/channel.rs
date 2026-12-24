// SPDX-License-Identifier: MPL-2.0

//! One bidirectional request channel per open file description of /dev/fuse.
//! Nothing waits for the server while holding a queue lock or a user buffer.

use core::time::Duration;

use aster_fuse::{
    FUSE_KERNEL_MINOR_VERSION, FUSE_KERNEL_VERSION, FUSE_ROOT_ID, FuseInitFlags, FuseInitFlags2,
    FuseNodeId, FuseOperation, FuseUnique, InitOperation, InitReq, ReplyExpectation, ReplyHeader,
    ReqHeader,
};
use device_id::{DeviceId, MajorId, MinorId};
use ostd::sync::WaitQueue;

use crate::{
    device::{Device, DeviceType, registry::char},
    events::IoEvents,
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{PerOpenFileOps, StatusFlags, mkmod},
        pipe::PipeHandle,
        vfs::inode::FileOps,
    },
    prelude::*,
    process::{
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable, Pollee},
    },
    util::MultiRead,
};

pub(super) const CHUNK: usize = PAGE_SIZE;
const MAX_PENDING: usize = 128;
const MAX_MESSAGE: usize = 2 * PAGE_SIZE;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct FuseDevice(DeviceId);

pub(crate) fn register_device(major: MajorId) {
    char::register(Arc::new(FuseDevice(DeviceId::new(
        major,
        MinorId::new(229),
    ))))
    .unwrap();
}

impl Device for FuseDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }
    fn id(&self) -> DeviceId {
        self.0
    }
    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::with_mode("fuse", mkmod!(a+rw)).ok()
    }
    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(Channel(Arc::new(Connection {
            queue: SpinLock::new(Queue::default()),
            readable: Pollee::new(),
            initialized: WaitQueue::new(),
        }))))
    }
}

pub(crate) struct Channel(pub(super) Arc<Connection>);

impl Drop for Channel {
    fn drop(&mut self) {
        self.0.disconnect();
    }
}

#[derive(Default, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Negotiating,
    Connected,
    Closed,
}

struct Response {
    result: SpinLock<Option<Result<Vec<u8>>>>,
    ready: WaitQueue,
}

impl Response {
    fn complete(&self, result: Result<Vec<u8>>) {
        *self.result.lock() = Some(result);
        self.ready.wake_all();
    }
}

enum Destination {
    Init,
    Client(Arc<Response>),
    Release,
    Forget,
}

struct Message {
    unique: u64,
    bytes: Vec<u8>,
    destination: Destination,
}

#[derive(Default)]
struct Queue {
    phase: Phase,
    sequence: u64,
    atomic_truncate: bool,
    outgoing: VecDeque<Message>,
    in_flight: BTreeMap<u64, Destination>,
}

pub(super) struct Connection {
    queue: SpinLock<Queue>,
    readable: Pollee,
    initialized: WaitQueue,
}

impl Connection {
    // The mounting process may be the server itself. Queue INIT before
    // returning from mount, and wait only on a subsequent VFS operation.
    pub(super) fn attach(&self) -> Result<()> {
        let op = InitOperation::new(InitReq::new(
            FUSE_KERNEL_VERSION,
            FUSE_KERNEL_MINOR_VERSION,
            0,
            FuseInitFlags::BIG_WRITES | FuseInitFlags::ATOMIC_O_TRUNC,
            FuseInitFlags2::empty(),
        ));
        self.enqueue(FUSE_ROOT_ID, op, &[], Destination::Init)
    }

    pub(super) fn atomic_truncate(&self) -> bool {
        self.queue.lock().atomic_truncate
    }

    pub(super) fn disconnect(&self) {
        let (outgoing, in_flight) = {
            let mut queue = self.queue.lock();
            queue.phase = Phase::Closed;
            (
                core::mem::take(&mut queue.outgoing),
                core::mem::take(&mut queue.in_flight),
            )
        };
        self.readable.notify(IoEvents::ERR | IoEvents::IN);
        self.initialized.wake_all();
        for dest in outgoing
            .into_iter()
            .map(|msg| msg.destination)
            .chain(in_flight.into_values())
        {
            if let Destination::Client(response) = dest {
                response.complete(Err(errno!(ENOTCONN)));
            }
        }
    }

    fn enqueue(
        &self,
        node: FuseNodeId,
        mut op: impl FuseOperation,
        data: &[u8],
        destination: Destination,
    ) -> Result<()> {
        let len = size_of::<ReqHeader>() + op.body_len() + data.len();
        if len > MAX_MESSAGE {
            return Err(errno!(E2BIG));
        }
        let mut bytes = vec![0; len];
        let mut writer = VmWriter::from(&mut bytes[size_of::<ReqHeader>()..]);
        op.write_body(&mut writer)?;
        if writer.avail() != data.len() {
            return Err(errno!(EIO));
        }
        writer.write(&mut VmReader::from(data));
        let thread = current_thread!();
        let caller = thread.as_posix_thread().ok_or_else(|| errno!(EIO))?;
        let creds = caller.credentials();
        let (uid, gid, tid) = (creds.fsuid().into(), creds.fsgid().into(), caller.tid());
        let mut queue = self.queue.lock();
        if matches!(destination, Destination::Init) {
            if queue.phase != Phase::Idle {
                return Err(errno!(EBUSY));
            }
            queue.phase = Phase::Negotiating;
        } else if queue.phase != Phase::Connected {
            return Err(errno!(ENOTCONN));
        }
        if queue.outgoing.len() + queue.in_flight.len() >= MAX_PENDING {
            return Err(errno!(EAGAIN));
        }
        queue.sequence = queue
            .sequence
            .checked_add(2)
            .ok_or_else(|| errno!(EOVERFLOW))?;
        let unique = queue.sequence;
        let header = ReqHeader::new(
            len as u32,
            op.opcode() as u32,
            FuseUnique::new(unique),
            node,
        )
        .with_caller(uid, gid, tid);
        bytes[..size_of::<ReqHeader>()].copy_from_slice(header.as_bytes());
        queue.outgoing.push_back(Message {
            unique,
            bytes,
            destination,
        });
        drop(queue);
        self.readable.notify(IoEvents::IN);
        Ok(())
    }

    pub(super) fn send(&self, node: FuseNodeId, op: impl FuseOperation) {
        let dest = match op.reply_expectation() {
            ReplyExpectation::None => Destination::Forget,
            _ => Destination::Release,
        };
        if self.enqueue(node, op, &[], dest).is_err() {
            // Never silently lose a lookup reference on an overloaded channel.
            self.disconnect();
        }
    }

    pub(super) fn request(
        &self,
        node: FuseNodeId,
        op: impl FuseOperation,
        data: &[u8],
    ) -> Result<Vec<u8>> {
        self.initialized.pause_until_or_timeout(
            || (self.queue.lock().phase != Phase::Negotiating).then_some(()),
            &RESPONSE_TIMEOUT,
        )?;
        let response = Arc::new(Response {
            result: SpinLock::new(None),
            ready: WaitQueue::new(),
        });
        self.enqueue(node, op, data, Destination::Client(response.clone()))?;
        match response
            .ready
            .pause_until_or_timeout(|| response.result.lock().take(), &RESPONSE_TIMEOUT)
        {
            Ok(result) => result,
            Err(error) => {
                // A late reply must not complete a subsequent operation.
                self.disconnect();
                Err(error)
            }
        }
    }

    pub(super) fn call<O: FuseOperation>(&self, node: FuseNodeId, op: O) -> Result<O::Output> {
        let payload = self.request(node, op, &[])?;
        Ok(O::parse_reply(
            payload.len(),
            &mut VmReader::from(payload.as_slice()),
        )?)
    }

    fn dequeue(&self, limit: usize, available: usize) -> Result<Option<Vec<u8>>> {
        let mut queue = self.queue.lock();
        match queue.phase {
            Phase::Idle => return Err(errno!(EPERM)),
            Phase::Closed => return Err(errno!(ENODEV)),
            _ => {}
        }
        let Some(msg) = queue.outgoing.front() else {
            return Ok(None);
        };
        if limit < msg.bytes.len() {
            return Err(errno!(EINVAL));
        }
        if available < msg.bytes.len() {
            return Err(errno!(EAGAIN));
        }
        let msg = queue.outgoing.pop_front().unwrap();
        if !matches!(msg.destination, Destination::Forget) {
            queue.in_flight.insert(msg.unique, msg.destination);
        }
        drop(queue);
        self.readable.invalidate();
        Ok(Some(msg.bytes))
    }

    fn receive(&self, writer: &mut VmWriter) -> Result<usize> {
        let bytes = self
            .dequeue(writer.avail(), usize::MAX)?
            .ok_or_else(|| errno!(EAGAIN))?;
        writer
            .write_fallible(&mut VmReader::from(bytes.as_slice()))
            .map_err(|(err, _)| {
                self.disconnect();
                Error::from(err)
            })
    }
}

impl Channel {
    /// libfuse reads exactly one request per splice, including the header.
    /// Never release a partial frame or dequeue it while the pipe is full.
    pub(crate) fn splice_to(
        &self,
        pipe: &PipeHandle,
        limit: usize,
        input_nonblocking: bool,
        output_nonblocking: bool,
    ) -> Result<usize> {
        let transfer =
            || pipe.try_splice_record(|capacity, free| self.0.dequeue(limit.min(capacity), free));
        let receive = || {
            let result = if output_nonblocking {
                transfer()
            } else {
                pipe.wait_events(IoEvents::OUT, None, transfer)
            };
            // Only an empty source should sleep on IN. Keep a full pipe's
            // EAGAIN inside the result so it reaches the caller immediately.
            result.transpose().ok_or_else(|| errno!(EAGAIN))
        };
        if input_nonblocking {
            receive()?
        } else {
            self.wait_events(IoEvents::IN, None, receive)?
        }
    }

    pub(crate) fn reply(&self, reader: &mut impl MultiRead) -> Result<usize> {
        let len = reader.sum_lens();
        if !(size_of::<ReplyHeader>()..=MAX_MESSAGE).contains(&len) {
            return Err(errno!(EINVAL));
        }
        let mut bytes = vec![0; len];
        reader
            .read(&mut VmWriter::from(bytes.as_mut_slice()))
            .map_err(|(err, _)| err)?;
        let header = VmReader::from(bytes.as_slice()).read_val::<ReplyHeader>()?;
        if header.len() as usize != len
            || !(-4095..=0).contains(&header.error())
            || (header.error() != 0 && len != size_of::<ReplyHeader>())
        {
            return Err(errno!(EINVAL));
        }
        let id = header.unique().as_u64();
        if id == 0 {
            return Err(errno!(ENOSYS));
        }
        let destination = self
            .0
            .queue
            .lock()
            .in_flight
            .remove(&id)
            .ok_or_else(|| errno!(ENOENT))?;
        let payload = &bytes[size_of::<ReplyHeader>()..];
        match destination {
            Destination::Init => {
                let init = InitOperation::parse_reply(payload.len(), &mut VmReader::from(payload));
                // The peer advertises its highest minor version. The wire
                // format is bounded by the lower of the two advertised minors.
                let Ok(init) = init else {
                    self.0.disconnect();
                    return Err(errno!(EPROTO));
                };
                if header.error() != 0
                    || init.major() != FUSE_KERNEL_VERSION
                    || init.minor() < 23
                    || init.max_write() < CHUNK as u32
                {
                    self.0.disconnect();
                    return Err(errno!(EPROTO));
                }
                let mut queue = self.0.queue.lock();
                if queue.phase != Phase::Negotiating {
                    return Err(errno!(ENODEV));
                }
                queue.atomic_truncate = init.flags().contains(FuseInitFlags::ATOMIC_O_TRUNC);
                queue.phase = Phase::Connected;
                drop(queue);
                self.0.initialized.wake_all();
            }
            Destination::Client(response) => {
                let result = if header.error() != 0 {
                    Err(Error::new(
                        Errno::try_from(-header.error()).unwrap_or(Errno::EIO),
                    ))
                } else {
                    Ok(payload.to_vec())
                };
                response.complete(result);
            }
            Destination::Release => {}
            Destination::Forget => return Err(errno!(EINVAL)),
        }
        Ok(len)
    }
}

impl Pollable for Channel {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.0.readable.poll_with(mask, poller, || {
            let q = self.0.queue.lock();
            if q.phase == Phase::Closed {
                return IoEvents::ERR | IoEvents::IN;
            }
            if !q.outgoing.is_empty() {
                IoEvents::IN | IoEvents::OUT
            } else {
                IoEvents::OUT
            }
        })
    }
}

impl FileOps for Channel {
    fn read_at(&self, _: usize, writer: &mut VmWriter, flags: StatusFlags) -> Result<usize> {
        if flags.contains(StatusFlags::O_NONBLOCK) {
            self.0.receive(writer)
        } else {
            self.wait_events(IoEvents::IN, None, || self.0.receive(writer))
        }
    }
    fn write_at(&self, _: usize, reader: &mut VmReader, _: StatusFlags) -> Result<usize> {
        self.reply(reader)
    }
}

impl PerOpenFileOps for Channel {
    fn check_seekable(&self) -> Result<()> {
        Err(errno!(ESPIPE))
    }
    fn is_offset_aware(&self) -> bool {
        false
    }
}

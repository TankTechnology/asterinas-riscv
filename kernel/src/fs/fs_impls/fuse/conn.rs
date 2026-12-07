// SPDX-License-Identifier: MPL-2.0

//! User-space `/dev/fuse` request/reply transport and session state.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use aster_fuse::{
    EntryReply, FUSE_KERNEL_MINOR_VERSION, FUSE_KERNEL_VERSION, FUSE_ROOT_ID, FuseDirEntry,
    FuseError, FuseFileHandle, FuseInitFlags, FuseInitFlags2, FuseNodeId, FuseOpcode,
    FuseOperation, FuseUnique, InitOperation, InitReq, MIN_MAX_WRITE, ReadOperation, ReadReq,
    ReaddirOperation, ReadlinkOperation, ReleaseOperation, ReplyExpectation, ReplyHeader,
    ReqHeader, WriteOperation, WriteReq,
    ops::{
        forget::{ForgetOperation, ForgetReq},
        readlink::MAX_READLINK_LEN,
        release::ReleaseOptions,
    },
};
use io_util::{IoError, batch::IoCompletion};
use ostd::{
    mm::Infallible,
    sync::{LocalIrqDisabled, WaitQueue},
    task::Task,
};

use crate::{
    events::IoEvents,
    prelude::*,
    process::{
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollee},
    },
};

/// Minimum read buffer size required on `/dev/fuse` (`FUSE_MIN_READ_BUFFER` in Linux).
pub(super) const FUSE_MIN_READ_BUFFER: usize = 8192;

/// Default `max_write` (`128 KiB`) used until `FUSE_INIT` completes.
const DEFAULT_MAX_WRITE: u32 = 128 * 1024;

/// Maximum reply size accepted on `/dev/fuse` writes (`1 MiB + 4 KiB` header slack).
const MAX_DEV_WRITE_BYTES: usize = 1024 * 1024 + 4096;

const INIT_UNIQUE_ID: u64 = 1;

/// Monotonic version counter used to detect stale attribute replies.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct AttrVersion(u64);

impl AttrVersion {
    pub(super) const fn new(v: u64) -> Self {
        Self(v)
    }
}

/// Raw request queued for a user-space FUSE daemon reading `/dev/fuse`.
struct QueuedRequest {
    unique: u64,
    bytes: Vec<u8>,
    waiter: Option<Arc<FuseDevWaiter>>,
}

/// Completion outcome delivered to a waiting VFS operation.
enum WaitOutcome {
    Pending,
    Reply(Result<Vec<u8>, FuseError>),
}

type AsyncReplyFn = Box<dyn FnOnce(core::result::Result<&[u8], FuseError>) + Send>;

/// Waitable completion handle for one `/dev/fuse` request.
pub(super) struct FuseDevWaiter {
    outcome: SpinLock<WaitOutcome, LocalIrqDisabled>,
    wq: WaitQueue,
    complete_fn: SpinLock<Option<AsyncReplyFn>, LocalIrqDisabled>,
}

impl FuseDevWaiter {
    fn new(complete_fn: Option<AsyncReplyFn>) -> Arc<Self> {
        Arc::new(Self {
            outcome: SpinLock::new(WaitOutcome::Pending),
            wq: WaitQueue::new(),
            complete_fn: SpinLock::new(complete_fn),
        })
    }

    fn complete(&self, result: core::result::Result<Vec<u8>, FuseError>) {
        let maybe_cb = {
            let mut guard = self.outcome.lock();
            if !matches!(*guard, WaitOutcome::Pending) {
                return;
            }
            let cb = self.complete_fn.lock().take();
            let cb_arg = cb.map(|f| {
                let arg = match &result {
                    Ok(payload) => Ok(payload.clone()),
                    Err(FuseError::RemoteError(c)) => Err(FuseError::RemoteError(*c)),
                    Err(_) => Err(FuseError::MalformedResponse),
                };
                (f, arg)
            });
            *guard = WaitOutcome::Reply(result);
            cb_arg
        };

        if let Some((cb, arg)) = maybe_cb {
            match arg {
                Ok(buf) => cb(Ok(buf.as_slice())),
                Err(err) => cb(Err(err)),
            }
        }
        self.wq.wake_all();
    }

    pub(super) fn wait_blocking(&self) -> Result<Vec<u8>, FuseError> {
        self.wq.wait_until(|| {
            let mut guard = self.outcome.lock();
            match core::mem::replace(&mut *guard, WaitOutcome::Pending) {
                WaitOutcome::Pending => None,
                WaitOutcome::Reply(res) => {
                    // Leave a terminal copy for any extra observer (`IoBatch`).
                    let copy = match &res {
                        Ok(_) => Ok(Vec::new()),
                        Err(FuseError::RemoteError(c)) => Err(FuseError::RemoteError(*c)),
                        Err(_) => Err(FuseError::MalformedResponse),
                    };
                    *guard = WaitOutcome::Reply(copy);
                    Some(res)
                }
            }
        })
    }

    fn is_succeeded(&self) -> Option<bool> {
        let guard = self.outcome.lock();
        match &*guard {
            WaitOutcome::Pending => None,
            WaitOutcome::Reply(Ok(_)) => Some(true),
            WaitOutcome::Reply(Err(_)) => Some(false),
        }
    }
}

impl IoCompletion for FuseDevWaiter {
    fn wait(&self) -> core::result::Result<(), IoError> {
        let ok = self.wq.wait_until(|| self.is_succeeded());
        if ok {
            Ok(())
        } else {
            Err(IoError::Failed)
        }
    }
}

struct FuseConnState {
    mounted: bool,
    initialized: bool,
    aborted: bool,
    negotiated_flags: FuseInitFlags,
    pending_queue: VecDeque<QueuedRequest>,
    in_flight: BTreeMap<u64, Arc<FuseDevWaiter>>,
}

/// Shared connection between one or more `/dev/fuse` file handles and a mounted `FuseFs`.
pub(crate) struct FuseConn {
    unique_gen: AtomicU64,
    attr_version: AtomicU64,
    open_dev_count: AtomicUsize,
    max_write: AtomicU32,
    mount_uid: AtomicU32,
    allow_other: AtomicBool,
    no_open: AtomicBool,
    no_opendir: AtomicBool,
    no_create: AtomicBool,
    no_flush: AtomicBool,
    no_fsync: AtomicBool,
    no_xattr: AtomicBool,
    state: Mutex<FuseConnState>,
    daemon_pollee: Pollee,
    daemon_wq: WaitQueue,
    init_wq: WaitQueue,
}

impl FuseConn {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            unique_gen: AtomicU64::new(INIT_UNIQUE_ID + 1),
            attr_version: AtomicU64::new(1),
            open_dev_count: AtomicUsize::new(1),
            max_write: AtomicU32::new(DEFAULT_MAX_WRITE),
            mount_uid: AtomicU32::new(0),
            allow_other: AtomicBool::new(false),
            no_open: AtomicBool::new(false),
            no_opendir: AtomicBool::new(false),
            no_create: AtomicBool::new(false),
            no_flush: AtomicBool::new(false),
            no_fsync: AtomicBool::new(false),
            no_xattr: AtomicBool::new(false),
            state: Mutex::new(FuseConnState {
                mounted: false,
                initialized: false,
                aborted: false,
                negotiated_flags: FuseInitFlags::empty(),
                pending_queue: VecDeque::new(),
                in_flight: BTreeMap::new(),
            }),
            daemon_pollee: Pollee::new(),
            daemon_wq: WaitQueue::new(),
            init_wq: WaitQueue::new(),
        })
    }

    pub(super) fn inc_open_devs(&self) {
        self.open_dev_count.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn dec_open_devs(&self) {
        if self.open_dev_count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.abort();
        }
    }

    pub(super) fn is_mounted(&self) -> bool {
        self.state.lock().mounted
    }

    pub(super) fn is_initialized(&self) -> bool {
        self.state.lock().initialized
    }

    pub(super) fn max_write(&self) -> u32 {
        self.max_write.load(Ordering::Acquire)
    }

    pub(super) fn negotiated_flags(&self) -> FuseInitFlags {
        self.state.lock().negotiated_flags
    }

    pub(super) fn snapshot_attr_version(&self) -> AttrVersion {
        AttrVersion::new(self.attr_version.load(Ordering::Relaxed))
    }

    pub(super) fn bump_attr_version(&self) -> AttrVersion {
        AttrVersion::new(self.attr_version.fetch_add(1, Ordering::Relaxed) + 1)
    }

    pub(super) fn no_open(&self) -> bool {
        self.no_open.load(Ordering::Relaxed)
    }

    pub(super) fn set_no_open(&self) {
        self.no_open.store(true, Ordering::Relaxed);
    }

    pub(super) fn no_opendir(&self) -> bool {
        self.no_opendir.load(Ordering::Relaxed)
    }

    pub(super) fn set_no_opendir(&self) {
        self.no_opendir.store(true, Ordering::Relaxed);
    }

    pub(super) fn no_create(&self) -> bool {
        self.no_create.load(Ordering::Relaxed)
    }

    pub(super) fn set_no_create(&self) {
        self.no_create.store(true, Ordering::Relaxed);
    }

    pub(super) fn no_xattr(&self) -> bool {
        self.no_xattr.load(Ordering::Relaxed)
    }

    pub(super) fn set_no_xattr(&self) {
        self.no_xattr.store(true, Ordering::Relaxed);
    }

    /// Claims this connection for a new mount and asynchronously queues `FUSE_INIT`
    /// so single-process daemons (`fuse_mount` -> `fuse_loop`) and `fusermount3`
    /// never deadlock inside `mount(2)`.
    pub(super) fn activate_for_mount(&self, user_id: u32, allow_other: bool) -> Result<()> {
        self.mount_uid.store(user_id, Ordering::Relaxed);
        self.allow_other.store(allow_other, Ordering::Relaxed);

        let requested_flags = FuseInitFlags::ASYNC_READ
            | FuseInitFlags::ATOMIC_O_TRUNC
            | FuseInitFlags::AUTO_INVAL_DATA
            | FuseInitFlags::BIG_WRITES
            | FuseInitFlags::MAX_PAGES
            | FuseInitFlags::PARALLEL_DIROPS
            | FuseInitFlags::INIT_EXT;
        let mut init_op = InitOperation::new(InitReq::new(
            FUSE_KERNEL_VERSION,
            FUSE_KERNEL_MINOR_VERSION,
            128 * 1024,
            requested_flags,
            FuseInitFlags2::empty(),
        ));
        let bytes = encode_operation(INIT_UNIQUE_ID, FUSE_ROOT_ID, &mut init_op, None, false)
            .map_err(Error::from)?;
        let waiter = FuseDevWaiter::new(None);

        {
            let mut state = self.state.lock();
            if state.aborted {
                return_errno_with_message!(Errno::ENOTCONN, "FUSE device connection was closed");
            }
            if state.mounted {
                return_errno_with_message!(
                    Errno::EINVAL,
                    "FUSE device descriptor is already mounted"
                );
            }
            state.mounted = true;
            state.pending_queue.push_back(QueuedRequest {
                unique: INIT_UNIQUE_ID,
                bytes,
                waiter: Some(waiter),
            });
        }

        self.daemon_pollee.notify(IoEvents::IN);
        self.daemon_wq.wake_one();
        Ok(())
    }

    /// Aborts all pending and in-flight requests (`ENOTCONN`) and wakes the daemon (`ENODEV`).
    pub(super) fn abort(&self) {
        let waiters = {
            let mut state = self.state.lock();
            if state.aborted {
                return;
            }
            state.aborted = true;
            let mut waiters = Vec::new();
            while let Some(req) = state.pending_queue.pop_front() {
                if let Some(w) = req.waiter {
                    waiters.push(w);
                }
            }
            for (_, w) in core::mem::take(&mut state.in_flight) {
                waiters.push(w);
            }
            waiters
        };

        for w in waiters {
            w.complete(Err(FuseError::RemoteError(-(Errno::ENOTCONN as i32))));
        }

        self.init_wq.wake_all();
        self.daemon_pollee
            .notify(IoEvents::IN | IoEvents::ERR | IoEvents::HUP);
        self.daemon_wq.wake_all();
    }

    /// Queues a fire-and-forget `FUSE_DESTROY` and aborts the connection on unmount.
    pub(super) fn destroy_on_umount(&self) {
        let should_queue_destroy = {
            let state = self.state.lock();
            state.initialized && !state.aborted && self.open_dev_count.load(Ordering::Acquire) > 0
        };
        if should_queue_destroy {
            let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
            let hdr = ReqHeader::new(
                size_of::<ReqHeader>() as u32,
                FuseOpcode::Destroy as u32,
                FuseUnique::new(unique),
                FUSE_ROOT_ID,
            );
            let mut bytes = vec![0u8; size_of::<ReqHeader>()];
            let _ = VmWriter::from(bytes.as_mut_slice()).write_val(&hdr);
            let mut state = self.state.lock();
            if !state.aborted {
                state.pending_queue.push_back(QueuedRequest {
                    unique,
                    bytes,
                    waiter: None,
                });
            }
        }
        self.abort();
    }

    fn check_access_and_wait_init(&self) -> core::result::Result<(), FuseError> {
        if !self.allow_other.load(Ordering::Relaxed)
            && let Some(cred) = current_caller_creds()
            && cred.0 != 0
            && cred.0 != self.mount_uid.load(Ordering::Relaxed)
        {
            return Err(FuseError::RemoteError(-(Errno::EACCES as i32)));
        }

        self.init_wq.wait_until(|| {
            let state = self.state.lock();
            if state.aborted {
                Some(Err(FuseError::RemoteError(-(Errno::ENOTCONN as i32))))
            } else if state.initialized {
                Some(Ok(()))
            } else {
                None
            }
        })
    }

    fn enqueue_request(
        &self,
        unique: u64,
        bytes: Vec<u8>,
        expect_reply: bool,
        complete_fn: Option<AsyncReplyFn>,
    ) -> core::result::Result<Option<Arc<FuseDevWaiter>>, FuseError> {
        let waiter = expect_reply.then(|| FuseDevWaiter::new(complete_fn));
        {
            let mut state = self.state.lock();
            if state.aborted {
                return Err(FuseError::RemoteError(-(Errno::ENOTCONN as i32)));
            }
            state.pending_queue.push_back(QueuedRequest {
                unique,
                bytes,
                waiter: waiter.clone(),
            });
        }
        self.daemon_pollee.notify(IoEvents::IN);
        self.daemon_wq.wake_one();
        Ok(waiter)
    }

    /// Executes one typed `FuseOperation` synchronously and parses its reply.
    pub(super) fn do_fuse_op<Op: FuseOperation>(
        &self,
        nodeid: FuseNodeId,
        mut op: Op,
    ) -> core::result::Result<Op::Output, FuseError> {
        self.check_access_and_wait_init()?;

        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let expect_reply = op.reply_expectation() != ReplyExpectation::None;
        let bytes = encode_operation(unique, nodeid, &mut op, None, true)?;
        let waiter = self.enqueue_request(unique, bytes, expect_reply, None)?;

        let Some(waiter) = waiter else {
            let empty = [0u8; 0];
            let mut reader = VmReader::from(empty.as_slice());
            return Op::parse_reply(0, &mut reader);
        };

        let payload = waiter.wait_blocking()?;
        let mut reader = VmReader::from(payload.as_slice());
        Op::parse_reply(payload.len(), &mut reader)
    }

    /// Sends a synchronous `FUSE_READ` and returns the raw reply bytes.
    pub(super) fn read(
        &self,
        nodeid: FuseNodeId,
        read_req: ReadReq,
    ) -> core::result::Result<Vec<u8>, FuseError> {
        self.check_access_and_wait_init()?;
        let max_len = read_req.size() as usize;
        let mut op = ReadOperation::new(read_req);
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let bytes = encode_operation(unique, nodeid, &mut op, None, true)?;
        let waiter = self
            .enqueue_request(unique, bytes, true, None)?
            .expect("FUSE_READ expects a reply");
        let payload = waiter.wait_blocking()?;
        if payload.len() > max_len {
            return Err(FuseError::MalformedResponse);
        }
        Ok(payload)
    }

    /// Submits an asynchronous `FUSE_READ` whose completion callback receives the payload slice.
    pub(super) fn read_page_async<F>(
        &self,
        nodeid: FuseNodeId,
        read_req: ReadReq,
        on_complete: F,
    ) -> core::result::Result<Arc<FuseDevWaiter>, FuseError>
    where
        F: FnOnce(core::result::Result<&[u8], FuseError>) + Send + 'static,
    {
        self.check_access_and_wait_init()?;
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let mut op = ReadOperation::new(read_req);
        let bytes = encode_operation(unique, nodeid, &mut op, None, true)?;
        let waiter = self
            .enqueue_request(unique, bytes, true, Some(Box::new(on_complete)))?
            .expect("FUSE_READ expects a reply");
        Ok(waiter)
    }

    /// Submits an asynchronous `FUSE_WRITE` whose completion callback runs when the reply arrives.
    pub(super) fn write_page_async<F>(
        &self,
        nodeid: FuseNodeId,
        write_req: WriteReq,
        data: &[u8],
        on_complete: F,
    ) -> core::result::Result<Arc<FuseDevWaiter>, FuseError>
    where
        F: FnOnce(core::result::Result<&[u8], FuseError>) + Send + 'static,
    {
        self.check_access_and_wait_init()?;
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let mut op = WriteOperation::new(write_req);
        let bytes = encode_operation(unique, nodeid, &mut op, Some(data), true)?;
        let waiter = self
            .enqueue_request(unique, bytes, true, Some(Box::new(on_complete)))?
            .expect("FUSE_WRITE expects a reply");
        Ok(waiter)
    }

    /// Sends a synchronous `FUSE_READDIR` and parses the directory entries.
    pub(super) fn readdir(
        &self,
        nodeid: FuseNodeId,
        read_req: ReadReq,
    ) -> core::result::Result<Vec<FuseDirEntry>, FuseError> {
        self.check_access_and_wait_init()?;
        let max_len = read_req.size() as usize;
        let mut op = ReaddirOperation::new(read_req);
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let bytes = encode_operation(unique, nodeid, &mut op, None, true)?;
        let waiter = self
            .enqueue_request(unique, bytes, true, None)?
            .expect("FUSE_READDIR expects a reply");
        let payload = waiter.wait_blocking()?;
        if payload.len() > max_len {
            return Err(FuseError::MalformedResponse);
        }
        let mut reader = VmReader::from(payload.as_slice());
        ReaddirOperation::parse_entries(payload.len(), &mut reader)
    }

    /// Sends a synchronous `FUSE_READLINK`.
    pub(super) fn readlink(
        &self,
        nodeid: FuseNodeId,
    ) -> core::result::Result<String, FuseError> {
        self.check_access_and_wait_init()?;
        let mut op = ReadlinkOperation;
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let bytes = encode_operation(unique, nodeid, &mut op, None, true)?;
        let waiter = self
            .enqueue_request(unique, bytes, true, None)?
            .expect("FUSE_READLINK expects a reply");
        let payload = waiter.wait_blocking()?;
        if payload.len() > MAX_READLINK_LEN {
            return Err(FuseError::MalformedResponse);
        }
        let mut reader = VmReader::from(payload.as_slice());
        ReadlinkOperation::parse_reply(payload.len(), &mut reader)
    }

    /// Sends a synchronous `FUSE_SYMLINK` (`name\0target\0`) and parses `EntryReply`.
    pub(super) fn symlink(
        &self,
        parent_nodeid: FuseNodeId,
        name: &str,
        target: &str,
    ) -> core::result::Result<EntryReply, FuseError> {
        self.check_access_and_wait_init()?;
        if name.is_empty()
            || target.is_empty()
            || name.as_bytes().contains(&0)
            || target.as_bytes().contains(&0)
        {
            return Err(FuseError::MalformedResponse);
        }
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let body_len = name.len() + 1 + target.len() + 1;
        let total_len = size_of::<ReqHeader>() + body_len;
        let hdr = make_req_header(
            total_len as u32,
            FuseOpcode::Symlink as u32,
            unique,
            parent_nodeid,
            true,
        );
        let mut bytes = vec![0u8; total_len];
        let mut writer = VmWriter::from(bytes.as_mut_slice());
        let _ = writer.write_val(&hdr);
        let _ = writer.write(&mut VmReader::from(name.as_bytes()));
        let _ = writer.write_val(&0u8);
        let _ = writer.write(&mut VmReader::from(target.as_bytes()));
        let _ = writer.write_val(&0u8);

        let waiter = self
            .enqueue_request(unique, bytes, true, None)?
            .expect("FUSE_SYMLINK expects a reply");
        let payload = waiter.wait_blocking()?;
        if payload.len() < size_of::<EntryReply>() {
            return Err(FuseError::MalformedResponse);
        }
        let mut reader = VmReader::from(payload.as_slice());
        let entry: EntryReply = reader
            .read_val()
            .map_err(|_| FuseError::MalformedResponse)?;
        if entry.nodeid().as_u64() == 0 || entry.nodeid() == FUSE_ROOT_ID {
            return Err(FuseError::MalformedResponse);
        }
        Ok(entry)
    }

    /// Sends a synchronous `FUSE_WRITE` with `data`.
    pub(super) fn write(
        &self,
        nodeid: FuseNodeId,
        write_req: WriteReq,
        data: &[u8],
    ) -> core::result::Result<usize, FuseError> {
        self.check_access_and_wait_init()?;
        let expected = write_req.size() as usize;
        let mut op = WriteOperation::new(write_req);
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let bytes = encode_operation(unique, nodeid, &mut op, Some(data), true)?;
        let waiter = self
            .enqueue_request(unique, bytes, true, None)?
            .expect("FUSE_WRITE expects a reply");
        let payload = waiter.wait_blocking()?;
        let mut reader = VmReader::from(payload.as_slice());
        let reply = WriteOperation::parse_reply(payload.len(), &mut reader)?;
        if reply.size() > expected {
            return Err(FuseError::MalformedResponse);
        }
        Ok(reply.size())
    }

    /// Sends `FUSE_FLUSH` on file descriptor close (ignoring `-ENOSYS` permanently).
    pub(super) fn flush(&self, nodeid: FuseNodeId, fh: FuseFileHandle) -> Result<()> {
        if self.no_flush.load(Ordering::Relaxed) {
            return Ok(());
        }
        #[repr(C)]
        #[derive(Clone, Copy, Pod)]
        struct FlushIn {
            fh: u64,
            unused: u32,
            padding: u32,
            lock_owner: u64,
        }
        if self.check_access_and_wait_init().is_err() {
            return Ok(());
        }
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let total_len = size_of::<ReqHeader>() + size_of::<FlushIn>();
        let hdr = make_req_header(total_len as u32, FuseOpcode::Flush as u32, unique, nodeid, true);
        let body = FlushIn {
            fh: fh.as_u64(),
            unused: 0,
            padding: 0,
            lock_owner: 0,
        };
        let mut bytes = vec![0u8; total_len];
        let mut writer = VmWriter::from(bytes.as_mut_slice());
        let _ = writer.write_val(&hdr);
        let _ = writer.write_val(&body);
        let Ok(Some(waiter)) = self.enqueue_request(unique, bytes, true, None) else {
            return Ok(());
        };
        match waiter.wait_blocking() {
            Ok(_) => Ok(()),
            Err(FuseError::RemoteError(code)) if code == -(Errno::ENOSYS as i32) => {
                self.no_flush.store(true, Ordering::Relaxed);
                Ok(())
            }
            Err(err) => Err(Error::from(err)),
        }
    }

    /// Sends `FUSE_FSYNC` (ignoring `-ENOSYS` permanently).
    pub(super) fn fsync(
        &self,
        nodeid: FuseNodeId,
        fh: FuseFileHandle,
        datasync: bool,
    ) -> Result<()> {
        if self.no_fsync.load(Ordering::Relaxed) {
            return Ok(());
        }
        #[repr(C)]
        #[derive(Clone, Copy, Pod)]
        struct FsyncIn {
            fh: u64,
            fsync_flags: u32,
            padding: u32,
        }
        self.check_access_and_wait_init().map_err(Error::from)?;
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let total_len = size_of::<ReqHeader>() + size_of::<FsyncIn>();
        let hdr = make_req_header(total_len as u32, FuseOpcode::Fsync as u32, unique, nodeid, true);
        let body = FsyncIn {
            fh: fh.as_u64(),
            fsync_flags: u32::from(datasync),
            padding: 0,
        };
        let mut bytes = vec![0u8; total_len];
        let mut writer = VmWriter::from(bytes.as_mut_slice());
        let _ = writer.write_val(&hdr);
        let _ = writer.write_val(&body);
        let waiter = self
            .enqueue_request(unique, bytes, true, None)
            .map_err(Error::from)?
            .expect("FUSE_FSYNC expects a reply");
        match waiter.wait_blocking() {
            Ok(_) => Ok(()),
            Err(FuseError::RemoteError(code)) if code == -(Errno::ENOSYS as i32) => {
                self.no_fsync.store(true, Ordering::Relaxed);
                Ok(())
            }
            Err(err) => Err(Error::from(err)),
        }
    }

    /// Sends `FUSE_GETXATTR` or `FUSE_LISTXATTR`, returning raw bytes or sizing query length.
    pub(super) fn get_or_list_xattr(
        &self,
        nodeid: FuseNodeId,
        name: Option<&str>,
        max_size: u32,
    ) -> Result<XattrReply> {
        if self.no_xattr() {
            return if name.is_some() {
                return_errno_with_message!(Errno::ENODATA, "xattr is not supported by FUSE server")
            } else {
                Ok(XattrReply::Size(0))
            };
        }
        #[repr(C)]
        #[derive(Clone, Copy, Pod)]
        struct GetxattrIn {
            size: u32,
            padding: u32,
        }
        #[repr(C)]
        #[derive(Clone, Copy, Pod)]
        struct GetxattrOut {
            size: u32,
            padding: u32,
        }
        self.check_access_and_wait_init().map_err(Error::from)?;
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let (opcode, extra_len) = match name {
            Some(n) => (FuseOpcode::Getxattr as u32, n.len() + 1),
            None => (FuseOpcode::Listxattr as u32, 0),
        };
        let total_len = size_of::<ReqHeader>() + size_of::<GetxattrIn>() + extra_len;
        let hdr = make_req_header(total_len as u32, opcode, unique, nodeid, true);
        let arg = GetxattrIn {
            size: max_size,
            padding: 0,
        };
        let mut bytes = vec![0u8; total_len];
        let mut writer = VmWriter::from(bytes.as_mut_slice());
        let _ = writer.write_val(&hdr);
        let _ = writer.write_val(&arg);
        if let Some(n) = name {
            let _ = writer.write(&mut VmReader::from(n.as_bytes()));
            let _ = writer.write_val(&0u8);
        }
        let waiter = self
            .enqueue_request(unique, bytes, true, None)
            .map_err(Error::from)?
            .expect("xattr op expects a reply");
        match waiter.wait_blocking() {
            Ok(payload) => {
                if max_size == 0 {
                    if payload.len() < size_of::<GetxattrOut>() {
                        return_errno_with_message!(Errno::EIO, "short FUSE xattr size reply");
                    }
                    let out: GetxattrOut = VmReader::from(payload.as_slice()).read_val().unwrap();
                    Ok(XattrReply::Size(out.size as usize))
                } else {
                    if payload.len() > max_size as usize {
                        return_errno_with_message!(Errno::ERANGE, "FUSE xattr reply exceeds buffer");
                    }
                    Ok(XattrReply::Data(payload))
                }
            }
            Err(FuseError::RemoteError(code)) if code == -(Errno::ENOSYS as i32) => {
                self.set_no_xattr();
                if name.is_some() {
                    return_errno_with_message!(Errno::ENODATA, "xattr not implemented")
                } else {
                    Ok(XattrReply::Size(0))
                }
            }
            Err(err) => Err(Error::from(err)),
        }
    }

    /// Sends `FUSE_RELEASE` or `FUSE_RELEASEDIR`.
    pub(super) fn release(
        &self,
        nodeid: FuseNodeId,
        fh: FuseFileHandle,
        flags: u32,
        release_options: ReleaseOptions,
    ) -> core::result::Result<(), FuseError> {
        let state = self.state.lock();
        if state.aborted || !state.initialized {
            return Ok(());
        }
        drop(state);
        self.do_fuse_op(nodeid, ReleaseOperation::new(fh, flags, release_options))
    }

    /// Sends one-way `FUSE_FORGET`.
    pub(super) fn forget(
        &self,
        nodeid: FuseNodeId,
        nlookup: u64,
    ) -> core::result::Result<(), FuseError> {
        if nodeid == FUSE_ROOT_ID || nlookup == 0 {
            return Ok(());
        }
        let state = self.state.lock();
        if state.aborted || !state.initialized {
            return Ok(());
        }
        drop(state);
        let unique = self.unique_gen.fetch_add(1, Ordering::Relaxed);
        let mut op = ForgetOperation::new(ForgetReq::new(nlookup));
        let bytes = encode_operation(unique, nodeid, &mut op, None, false)?;
        let _ = self.enqueue_request(unique, bytes, false, None)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // `/dev/fuse` daemon endpoints (`poll`, `read`, `write`)
    // -----------------------------------------------------------------------

    pub(super) fn poll_daemon(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.daemon_pollee.poll_with(mask, poller, || {
            let state = self.state.lock();
            let mut events = IoEvents::OUT;
            if state.aborted {
                events |= IoEvents::IN | IoEvents::ERR | IoEvents::HUP;
            } else if !state.pending_queue.is_empty() {
                events |= IoEvents::IN;
            }
            events
        })
    }

    /// Dequeues one FUSE request for the user-space daemon (`read` / `readv` on `/dev/fuse`).
    pub(super) fn dequeue_for_daemon(&self, max_avail: usize, nonblocking: bool) -> Result<Vec<u8>> {
        if max_avail < FUSE_MIN_READ_BUFFER {
            return_errno_with_message!(
                Errno::EINVAL,
                "FUSE device read buffer is smaller than FUSE_MIN_READ_BUFFER"
            );
        }

        let pop_once = || -> Option<Result<Vec<u8>>> {
            let mut state = self.state.lock();
            let Some(front) = state.pending_queue.front() else {
                if state.aborted {
                    return Some(Err(Error::with_message(
                        Errno::ENODEV,
                        "FUSE connection aborted or unmounted",
                    )));
                }
                return None;
            };
            if front.bytes.len() > max_avail {
                return Some(Err(Error::with_message(
                    Errno::EINVAL,
                    "FUSE device read buffer is too small for queued request",
                )));
            }
            let req = state.pending_queue.pop_front().unwrap();
            if let Some(waiter) = req.waiter {
                state.in_flight.insert(req.unique, waiter);
            }
            if state.pending_queue.is_empty() && !state.aborted {
                self.daemon_pollee.invalidate();
            }
            Some(Ok(req.bytes))
        };

        if nonblocking {
            return pop_once().unwrap_or_else(|| {
                Err(Error::with_message(
                    Errno::EAGAIN,
                    "no pending FUSE requests",
                ))
            });
        }

        self.daemon_wq.pause_until(pop_once)?
    }

    /// Delivers a reply written by the user-space daemon (`write` / `writev` on `/dev/fuse`).
    pub(super) fn deliver_daemon_reply(&self, reply_bytes: &[u8]) -> Result<usize> {
        if reply_bytes.len() < size_of::<ReplyHeader>() || reply_bytes.len() > MAX_DEV_WRITE_BYTES {
            return_errno_with_message!(Errno::EINVAL, "invalid FUSE reply length");
        }

        let mut reader = VmReader::from(reply_bytes);
        let hdr: ReplyHeader = reader.read_val().unwrap();
        if hdr.len() as usize != reply_bytes.len() {
            return_errno_with_message!(
                Errno::EINVAL,
                "FUSE reply header length does not match write size"
            );
        }

        let unique = hdr.unique().as_u64();
        if unique == 0 {
            // Asynchronous FUSE notify message (`FUSE_NOTIFY_*`). Accept cleanly.
            return Ok(reply_bytes.len());
        }

        let err_code = hdr.error();
        if err_code > 0 || err_code <= -1000 {
            return_errno_with_message!(Errno::EINVAL, "invalid FUSE reply error code");
        }

        let payload = &reply_bytes[size_of::<ReplyHeader>()..];
        if err_code != 0 && !payload.is_empty() {
            return_errno_with_message!(Errno::EINVAL, "error FUSE reply must not carry payload");
        }

        let waiter = {
            let mut state = self.state.lock();
            if state.aborted {
                return_errno_with_message!(Errno::ENODEV, "FUSE connection is aborted");
            }
            state.in_flight.remove(&unique)
        };

        let Some(waiter) = waiter else {
            return_errno_with_message!(Errno::ENOENT, "unknown or cancelled FUSE request unique ID");
        };

        if unique == INIT_UNIQUE_ID {
            self.finish_init_reply(err_code, payload, &waiter);
            return Ok(reply_bytes.len());
        }

        if err_code == 0 {
            waiter.complete(Ok(payload.to_vec()));
        } else {
            waiter.complete(Err(FuseError::RemoteError(err_code)));
        }

        Ok(reply_bytes.len())
    }

    fn finish_init_reply(&self, err_code: i32, payload: &[u8], waiter: &Arc<FuseDevWaiter>) {
        if err_code != 0 {
            waiter.complete(Err(FuseError::RemoteError(err_code)));
            self.abort();
            return;
        }
        let mut reader = VmReader::from(payload);
        let Ok(init_reply) = InitOperation::parse_reply(payload.len(), &mut reader) else {
            waiter.complete(Err(FuseError::MalformedResponse));
            self.abort();
            return;
        };
        if init_reply.major() != FUSE_KERNEL_VERSION {
            waiter.complete(Err(FuseError::MalformedResponse));
            self.abort();
            return;
        }

        let negotiated_max_write = init_reply.max_write().max(MIN_MAX_WRITE).min(1024 * 1024);
        self.max_write.store(negotiated_max_write, Ordering::Release);
        {
            let mut state = self.state.lock();
            state.negotiated_flags = init_reply.flags();
            state.initialized = true;
        }
        waiter.complete(Ok(payload.to_vec()));
        self.init_wq.wake_all();
    }
}

pub(super) enum XattrReply {
    Size(usize),
    Data(Vec<u8>),
}

fn current_caller_creds() -> Option<(u32, u32, u32)> {
    let task = Task::current()?;
    let posix_thread = task.as_posix_thread()?;
    let credentials = posix_thread.credentials();
    let uid: u32 = credentials.fsuid().into();
    let gid: u32 = credentials.fsgid().into();
    let pid: u32 = posix_thread.process().pid();
    Some((uid, gid, pid))
}

fn make_req_header(
    total_len: u32,
    opcode: u32,
    unique: u64,
    nodeid: FuseNodeId,
    include_creds: bool,
) -> ReqHeader {
    let hdr = ReqHeader::new(total_len, opcode, FuseUnique::new(unique), nodeid);
    if include_creds && let Some((uid, gid, pid)) = current_caller_creds() {
        hdr.with_creds(uid, gid, pid)
    } else {
        hdr
    }
}

fn encode_operation<Op: FuseOperation>(
    unique: u64,
    nodeid: FuseNodeId,
    op: &mut Op,
    extra_data: Option<&[u8]>,
    include_creds: bool,
) -> core::result::Result<Vec<u8>, FuseError> {
    let extra_len = extra_data.map_or(0, <[u8]>::len);
    let total_len = size_of::<ReqHeader>()
        .checked_add(op.body_len())
        .and_then(|n| n.checked_add(extra_len))
        .ok_or(FuseError::LengthOverflow)?;
    let total_len_u32 = u32::try_from(total_len).map_err(|_| FuseError::LengthOverflow)?;

    let hdr = make_req_header(
        total_len_u32,
        op.opcode() as u32,
        unique,
        nodeid,
        include_creds,
    );
    let mut buf = vec![0u8; total_len];
    let mut writer: VmWriter<'_, Infallible> = VmWriter::from(buf.as_mut_slice());
    writer
        .write_val(&hdr)
        .map_err(|_| FuseError::BufferTooSmall)?;
    op.write_body(&mut writer)?;
    if let Some(data) = extra_data {
        let mut data_reader = VmReader::from(data);
        writer.write(&mut data_reader);
    }
    Ok(buf)
}

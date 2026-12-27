// SPDX-License-Identifier: MPL-2.0

//! POSIX named queues live in the IPC namespace. Open descriptions retain the queue
//! independently of its name and each have their own access and status flags.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use ostd::sync::{Waiter, Waker};

use crate::{
    events::IoEvents,
    fs::{
        file::{
            AccessMode, CreationFlags, FileCommon, FileLike, StatusFlags,
            file_table::{FdFlags, FileDesc, FileTableInsert},
        },
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::{
        Gid, ResourceType, Uid, UserNamespace,
        credentials::capabilities::CapSet,
        signal::{PollHandle, Pollable, Pollee},
    },
    sched::SchedPolicy,
    security::lsm::hooks as lsm_hooks,
    thread::Thread,
    time::wait::ManagedTimeout,
};

const PRIORITIES: usize = 32768;
const HARD_MESSAGES: usize = 65536;
const HARD_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum QueueLimit {
    Queues,
    MaxMessages,
    MaxSize,
    DefaultMessages,
    DefaultSize,
}

#[derive(Clone, Copy)]
pub(crate) struct QueueLimits {
    queues: u32,
    max_messages: usize,
    max_size: usize,
    default_messages: usize,
    default_size: usize,
}

impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            queues: 256,
            max_messages: 10,
            max_size: 8192,
            default_messages: 10,
            default_size: 8192,
        }
    }
}

impl QueueLimits {
    pub(crate) fn get(&self, key: QueueLimit) -> i32 {
        match key {
            QueueLimit::Queues => self.queues as i32,
            QueueLimit::MaxMessages => self.max_messages as i32,
            QueueLimit::MaxSize => self.max_size as i32,
            QueueLimit::DefaultMessages => self.default_messages as i32,
            QueueLimit::DefaultSize => self.default_size as i32,
        }
    }

    pub(crate) fn set(&mut self, key: QueueLimit, value: i32) -> Result<()> {
        let v = value as usize;
        match key {
            QueueLimit::Queues if value >= 0 => self.queues = value as u32,
            QueueLimit::MaxMessages if (1..=HARD_MESSAGES).contains(&v) => self.max_messages = v,
            QueueLimit::MaxSize if (128..=HARD_BYTES).contains(&v) => self.max_size = v,
            QueueLimit::DefaultMessages if (1..=HARD_MESSAGES).contains(&v) => {
                self.default_messages = v
            }
            QueueLimit::DefaultSize if (128..=HARD_BYTES).contains(&v) => self.default_size = v,
            _ => return Err(Errno::EINVAL.into()),
        }
        Ok(())
    }
}

static USER_BYTES: SpinLock<BTreeMap<u32, u64>> = SpinLock::new(BTreeMap::new());

#[derive(Clone, Copy, Default, Pod)]
#[repr(C)]
pub(crate) struct QueueAttributes {
    pub flags: i64,
    pub max_messages: i64,
    pub message_size: i64,
    pub current: i64,
    reserved: [i64; 4],
}

pub(crate) struct QueueNames {
    pub(crate) limits: Arc<SpinLock<QueueLimits>>,
    names: Mutex<BTreeMap<Vec<u8>, Arc<Queue>>>,
    live: Arc<AtomicUsize>,
}

impl QueueNames {
    pub(super) fn new() -> Self {
        Self {
            limits: Arc::new(SpinLock::new(QueueLimits::default())),
            names: Mutex::new(BTreeMap::new()),
            live: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn open(
        &self,
        name: &[u8],
        flags: u32,
        mode: u16,
        attr: Option<QueueAttributes>,
        ctx: &Context,
    ) -> Result<FileDesc> {
        let create = CreationFlags::from_bits_truncate(flags);
        let access = AccessMode::from_u32(flags)?;
        let mut names = self.names.lock();
        let existing = names.get(name);
        let queue = if let Some(queue) = existing {
            if create.contains(CreationFlags::O_CREAT | CreationFlags::O_EXCL) {
                return Err(Errno::EEXIST.into());
            }
            queue.check_access(access, ctx)?;
            queue.clone()
        } else {
            if !create.contains(CreationFlags::O_CREAT) {
                return Err(Errno::ENOENT.into());
            }
            let limits = *self.limits.lock();
            Arc::new(Queue::new(mode, attr, limits, self.live.clone(), ctx)?)
        };
        let file = Arc::new(QueueFile {
            queue: queue.clone(),
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "anon_inode:[mqueue]".to_string()),
                access,
                StatusFlags::from_bits_truncate(flags) & StatusFlags::O_NONBLOCK,
            ),
        });
        // Publish the name only after reserving the fd. A concurrent open cannot
        // observe a queue whose creator failed with EMFILE.
        let fd = ctx
            .thread_local
            .borrow_file_table()
            .lock_and_insert(file, FdFlags::CLOEXEC)?;
        if existing.is_none() {
            names.insert(name.to_vec(), queue);
        }
        Ok(fd)
    }

    pub(crate) fn unlink(&self, name: &[u8], ctx: &Context) -> Result<()> {
        let mut names = self.names.lock();
        let queue = names.get(name).ok_or(Errno::ENOENT)?;
        if queue.perm().owner != ctx.posix_thread.credentials().fsuid()
            && !capable(ctx, CapSet::FOWNER)
        {
            return Err(Errno::EPERM.into());
        }
        names.remove(name);
        Ok(())
    }

    pub(crate) fn entries(&self) -> Vec<(String, Arc<Queue>)> {
        self.names
            .lock()
            .iter()
            .filter_map(|(name, queue)| {
                core::str::from_utf8(name)
                    .ok()
                    .map(|s| (s.to_string(), queue.clone()))
            })
            .collect()
    }

    pub(crate) fn lookup(&self, name: &[u8]) -> Option<Arc<Queue>> {
        self.names.lock().get(name).cloned()
    }

    /// The VFS checked the sticky bit against the resolved inode. A concurrent
    /// mq_unlink and mq_open can replace that name without taking VFS locks.
    pub(crate) fn remove_entry(&self, name: &[u8], ino: u64) -> Result<()> {
        let mut names = self.names.lock();
        if names.get(name).is_none_or(|q| q.ino() != ino) {
            return Err(Errno::ENOENT.into());
        }
        names.remove(name);
        Ok(())
    }
}

fn capable(ctx: &Context, cap: CapSet) -> bool {
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        UserNamespace::get_init_singleton(),
        ctx.posix_thread,
        cap,
    ))
    .is_ok()
}

/// The reservation outlives unlink and ends when the last reference goes away.
/// Charge by kernel UID across IPC namespaces so a namespace cannot reset the allowance.
struct Charge {
    uid: u32,
    bytes: u64,
    live: Arc<AtomicUsize>,
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut users = USER_BYTES.lock();
        let used = users.get_mut(&self.uid).unwrap();
        *used -= self.bytes;
        if *used == 0 {
            users.remove(&self.uid);
        }
        self.live.fetch_sub(1, Ordering::Relaxed);
    }
}

static NEXT_QUEUE_INO: AtomicU64 = AtomicU64::new(2);

#[derive(Clone, Copy)]
pub(crate) struct QueuePerm {
    pub owner: Uid,
    pub group: Gid,
    pub mode: u16,
}

pub(crate) struct Queue {
    ino: u64,
    max: usize,
    size: usize,
    perm: SpinLock<QueuePerm>,
    _charge: Charge,
    messages: SpinLock<Messages>,
    pollee: Pollee,
}

struct Messages {
    priorities: BTreeMap<u32, VecDeque<Vec<u8>>>,
    count: usize,
    receivers: WaitList,
    senders: WaitList,
}

struct Message {
    bytes: Vec<u8>,
    priority: u32,
}

impl Messages {
    fn push(&mut self, message: Message) {
        self.priorities
            .entry(message.priority)
            .or_default()
            .push_back(message.bytes);
        self.count += 1;
    }

    fn pop(&mut self) -> Option<Message> {
        let mut entry = self.priorities.last_entry()?;
        let priority = *entry.key();
        let bytes = entry.get_mut().pop_front().unwrap();
        if entry.get().is_empty() {
            entry.remove();
        }
        self.count -= 1;
        Some(Message { bytes, priority })
    }
}

/// A sender offers a message; a receiver starts with an empty slot. Only
/// the queue lock holder can commit or cancel a handoff.
struct Pending {
    slot: SpinLock<Option<Message>>,
    waker: Arc<Waker>,
    priority: i32,
}

#[derive(Default)]
struct WaitList(VecDeque<Arc<Pending>>);

impl WaitList {
    fn register(&mut self, thread: &Thread, message: Option<Message>) -> (Waiter, Arc<Pending>) {
        let (waiter, waker) = Waiter::new_pair();
        // FIFO and RR waiters at the same real-time priority are peers.
        let priority = match thread.sched_attr().policy() {
            SchedPolicy::Stop => i32::MIN,
            SchedPolicy::RealTime { rt_prio, .. } => i32::from(rt_prio.get()) - 100,
            SchedPolicy::Fair(nice) | SchedPolicy::Batch(nice) => {
                i32::from(nice.value().get()) + 20
            }
            SchedPolicy::Deadline(_) => 40,
            SchedPolicy::Idle => 40,
        };
        let pending = Arc::new(Pending {
            slot: SpinLock::new(message),
            waker,
            priority,
        });
        let index = self.0.partition_point(|entry| entry.priority <= priority);
        self.0.insert(index, pending.clone());
        (waiter, pending)
    }

    fn remove(&mut self, pending: &Arc<Pending>) {
        self.0.retain(|entry| !Arc::ptr_eq(entry, pending));
    }
}

fn wait_error(error: Error) -> Error {
    if error.error() == Errno::ETIME {
        Errno::ETIMEDOUT.into()
    } else {
        error
    }
}

impl Queue {
    fn new(
        mode: u16,
        attr: Option<QueueAttributes>,
        limits: QueueLimits,
        live: Arc<AtomicUsize>,
        ctx: &Context,
    ) -> Result<Self> {
        let privileged = capable(ctx, CapSet::SYS_RESOURCE);
        if !privileged && live.load(Ordering::Relaxed) >= limits.queues as usize {
            return Err(Errno::ENOSPC.into());
        }
        let (max, size) = match attr {
            Some(a) => (
                usize::try_from(a.max_messages).map_err(|_| Errno::EINVAL)?,
                usize::try_from(a.message_size).map_err(|_| Errno::EINVAL)?,
            ),
            None => (
                limits.max_messages.min(limits.default_messages),
                limits.max_size.min(limits.default_size),
            ),
        };
        if max == 0
            || size == 0
            || max > HARD_MESSAGES
            || size > HARD_BYTES
            || !privileged && (max > limits.max_messages || size > limits.max_size)
        {
            return Err(Errno::EINVAL.into());
        }

        // Linux's 64-bit ABI charges space for a 48-byte message header and
        // one 48-byte priority node per possible distinct priority.
        let bytes = (max * (size + 48) + max.min(PRIORITIES) * 48) as u64;
        let limit = ctx
            .process
            .resource_limits()
            .get_rlimit(ResourceType::RLIMIT_MSGQUEUE)
            .get_cur();
        let credentials = ctx.posix_thread.credentials();
        let uid = u32::from(credentials.ruid());
        let mut users = USER_BYTES.lock();
        let next = users
            .get(&uid)
            .copied()
            .unwrap_or(0)
            .checked_add(bytes)
            .filter(|v| *v <= limit)
            .ok_or(Errno::EMFILE)?;
        users.insert(uid, next);
        live.fetch_add(1, Ordering::Relaxed);
        drop(users);
        Ok(Self {
            ino: NEXT_QUEUE_INO.fetch_add(1, Ordering::Relaxed),
            max,
            size,
            perm: SpinLock::new(QueuePerm {
                owner: credentials.fsuid(),
                group: credentials.fsgid(),
                mode: mode & !ctx.thread_local.borrow_fs().umask().get(),
            }),
            _charge: Charge { uid, bytes, live },
            messages: SpinLock::new(Messages {
                priorities: BTreeMap::new(),
                count: 0,
                receivers: WaitList::default(),
                senders: WaitList::default(),
            }),
            pollee: Pollee::new(),
        })
    }

    pub(crate) fn ino(&self) -> u64 {
        self.ino
    }

    pub(crate) fn perm(&self) -> QueuePerm {
        *self.perm.lock()
    }

    pub(crate) fn set_owner(&self, uid: Uid) {
        self.perm.lock().owner = uid;
    }

    pub(crate) fn set_group(&self, gid: Gid) {
        self.perm.lock().group = gid;
    }

    pub(crate) fn set_mode(&self, mode: u16) {
        self.perm.lock().mode = mode & 0o7777;
    }

    pub(crate) fn queued_bytes(&self) -> usize {
        self.messages
            .lock()
            .priorities
            .values()
            .flat_map(|q| q.iter())
            .map(Vec::len)
            .sum()
    }

    pub(crate) fn status_line(&self) -> String {
        alloc::format!(
            "QSIZE:{:<10} NOTIFY:0     SIGNO:0     NOTIFY_PID:0\n",
            self.queued_bytes()
        )
    }

    fn check_access(&self, access: AccessMode, ctx: &Context) -> Result<()> {
        let perm = *self.perm.lock();
        let cred = ctx.posix_thread.credentials();
        let shift = if cred.fsuid() == perm.owner {
            6
        } else if cred.fsgid() == perm.group || cred.groups().contains(&perm.group) {
            3
        } else {
            0
        };
        let needed = u16::from(access.is_readable()) * 4 + u16::from(access.is_writable()) * 2;
        let allowed = (perm.mode >> shift) & needed == needed;
        drop(cred);
        if allowed
            || capable(ctx, CapSet::DAC_OVERRIDE)
            || !access.is_writable() && capable(ctx, CapSet::DAC_READ_SEARCH)
        {
            Ok(())
        } else {
            Err(Errno::EACCES.into())
        }
    }
}

pub(crate) struct QueueFile {
    queue: Arc<Queue>,
    common: FileCommon,
}

impl FileLike for QueueFile {
    fn dump_proc_fdinfo(self: Arc<Self>, fd_flags: FdFlags) -> Box<dyn core::fmt::Display> {
        let mut flags = self.common.access_mode() as u32 | self.common.status_flags().bits();
        if fd_flags.contains(FdFlags::CLOEXEC) {
            flags |= CreationFlags::O_CLOEXEC.bits();
        }
        Box::new(alloc::format!(
            "pos:\t0\nflags:\t0{:o}\nmnt_id:\t{}\nino:\t{}\n",
            flags,
            self.common.path().mount_node().id(),
            self.common.path().inode().ino()
        ))
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }
}

impl Pollable for QueueFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.queue.pollee.poll_with(mask, poller, || {
            let count = self.queue.messages.lock().count;
            let mut ready = IoEvents::empty();
            if count != 0 {
                ready |= IoEvents::IN | IoEvents::RDNORM;
            }
            if count < self.queue.max {
                ready |= IoEvents::OUT | IoEvents::WRNORM;
            }
            ready
        })
    }
}

impl QueueFile {
    pub(crate) fn attributes(&self, nonblocking: Option<bool>) -> QueueAttributes {
        let messages = self.queue.messages.lock();
        let old_nonblocking = match nonblocking {
            Some(enable) => self.common.replace_nonblocking(enable),
            None => self.common.is_nonblocking(),
        };
        QueueAttributes {
            flags: if old_nonblocking {
                i64::from(StatusFlags::O_NONBLOCK.bits())
            } else {
                0
            },
            max_messages: self.queue.max as i64,
            message_size: self.queue.size as i64,
            current: messages.count as i64,
            ..Default::default()
        }
    }

    pub(crate) fn message_size(&self) -> usize {
        self.queue.size
    }

    pub(crate) fn send(
        &self,
        bytes: Vec<u8>,
        priority: u32,
        timeout: Option<ManagedTimeout<'static>>,
        thread: &Thread,
    ) -> Result<()> {
        let message = Message { bytes, priority };
        let q = &self.queue;
        let mut m = q.messages.lock();
        if let Some(receiver) = m.receivers.0.pop_front() {
            *receiver.slot.lock() = Some(message);
            drop(m);
            receiver.waker.wake_up();
            return Ok(());
        }
        if m.count < q.max {
            m.push(message);
            drop(m);
            q.pollee.notify(IoEvents::IN | IoEvents::RDNORM);
            return Ok(());
        }
        if self.common.is_nonblocking() {
            return Err(Errno::EAGAIN.into());
        }

        let (waiter, sender) = m.senders.register(thread, Some(message));
        drop(m);
        let res =
            waiter.pause_until_or_timeout(|| sender.slot.lock().is_none().then_some(()), timeout);
        if let Err(err) = res {
            let mut m = q.messages.lock();
            if sender.slot.lock().is_some() {
                m.senders.remove(&sender);
                return Err(wait_error(err));
            }
        }
        Ok(())
    }

    pub(crate) fn receive(
        &self,
        timeout: Option<ManagedTimeout<'static>>,
        thread: &Thread,
    ) -> Result<(Vec<u8>, u32)> {
        let q = &self.queue;
        let mut m = q.messages.lock();
        if let Some(message) = m.pop() {
            if let Some(sender) = m.senders.0.pop_front() {
                m.push(sender.slot.lock().take().unwrap());
                drop(m);
                sender.waker.wake_up();
            } else {
                drop(m);
                q.pollee.notify(IoEvents::OUT | IoEvents::WRNORM);
            }
            return Ok((message.bytes, message.priority));
        }
        if self.common.is_nonblocking() {
            return Err(Errno::EAGAIN.into());
        }

        let (waiter, receiver) = m.receivers.register(thread, None);
        drop(m);
        let res = waiter.pause_until_or_timeout(|| receiver.slot.lock().take(), timeout);
        let message = match res {
            Ok(message) => message,
            Err(err) => {
                let mut m = q.messages.lock();
                // The sender can commit a handoff after the wait reports a
                // timeout or signal but before we regain the queue lock.
                let Some(message) = receiver.slot.lock().take() else {
                    m.receivers.remove(&receiver);
                    return Err(wait_error(err));
                };
                message
            }
        };
        Ok((message.bytes, message.priority))
    }
}

// SPDX-License-Identifier: MPL-2.0

//! System V message queues. The registry owns IPC keys and identifiers, while
//! each queue serializes permissions, capacity and message ordering.

use core::fmt::Write;

use ostd::sync::WaitQueue;

use super::{IPC_PRIVATE, IpcFlags, IpcKey, IpcPerm, SavedPid};
use crate::{
    prelude::*,
    process::{
        Pid, PidNamespace, UserNamespace, credentials::capabilities::CapSet,
        posix_thread::PosixThread, signal::Pause,
    },
    security::lsm::hooks as lsm_hooks,
    time::clocks::RealTimeCoarseClock,
};

const ID_SHIFT: u32 = 15;
const SLOT_COUNT: u32 = 1 << ID_SHIFT;
const ID_MASK: u32 = SLOT_COUNT - 1;
const DEFAULT_MSGMNI: usize = 32_000;
const DEFAULT_MSGMAX: usize = 8_192;
const DEFAULT_MSGMNB: usize = 16_384;
const READ: u16 = 0o4;
const WRITE: u16 = 0o2;

/// A per-namespace queue registry.
///
/// Lock order is registry, then queue. Send and receive release the registry
/// before waiting or copying message data. Removing a queue marks the same
/// object that in-flight operations hold, including those sleeping on it.
pub(crate) struct MessageQueues {
    registry: Mutex<Registry>,
    owner: Arc<UserNamespace>,
}

struct Registry {
    slots: BTreeMap<u32, Arc<MessageQueue>>,
    keys: BTreeMap<IpcKey, i32>,
    next_slot: u32,
    generation: u16,
    next_id: Option<i32>,
    max_queues: usize,
    max_message_size: usize,
    default_capacity: usize,
}

impl Registry {
    fn get(&self, id: i32) -> Result<&Arc<MessageQueue>> {
        self.slots
            .get(&(id.cast_unsigned() & ID_MASK))
            .filter(|queue| queue.id == id)
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "message queue ID does not exist"))
    }

    fn allocate_id(&mut self) -> Result<i32> {
        if let Some(id) = self.next_id.take() {
            let id = id.cast_unsigned();
            let start = id & ID_MASK;
            let sequence = id & !ID_MASK;
            // The requested ID supplies the generation and a lower bound for
            // the slot. An occupied slot does not prevent using the next one.
            let slot = (start..SLOT_COUNT)
                .find(|slot| !self.slots.contains_key(slot))
                .ok_or_else(|| Error::new(Errno::ENOSPC))?;
            return Ok((sequence | slot) as i32);
        }
        for _ in 0..SLOT_COUNT {
            let slot = self.next_slot;
            let id = (u32::from(self.generation) << ID_SHIFT) | slot;
            self.next_slot = (slot + 1) & ID_MASK;
            if self.next_slot == 0 {
                self.generation = self.generation.wrapping_add(1);
            }
            if !self.slots.contains_key(&slot) {
                return Ok(id as i32);
            }
        }
        return_errno_with_message!(Errno::ENOSPC, "all message queue slots are occupied");
    }
}

struct MessageQueue {
    id: i32,
    state: Mutex<QueueState>,
    readers: WaitQueue,
    writers: WaitQueue,
}

struct QueueState {
    sender: SavedPid,
    receiver: SavedPid,
    status: MsqidDs,
    messages: VecDeque<Arc<Message>>,
    removed: bool,
}

impl QueueState {
    fn descriptor(&self, ns: &Arc<PidNamespace>) -> MsqidDs {
        MsqidDs {
            msg_lspid: self.sender.in_namespace(ns),
            msg_lrpid: self.receiver.in_namespace(ns),
            ..self.status
        }
    }

    fn live(&self) -> Result<()> {
        if self.removed {
            return_errno_with_message!(Errno::EIDRM, "message queue was removed");
        }
        Ok(())
    }
}

pub(crate) struct Message {
    pub(crate) kind: i64,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
pub(crate) enum Selection {
    First,
    Equal(i64),
    Except(i64),
    LowestAtMost(i64),
    CopyAt(usize),
}

impl Selection {
    fn find(self, messages: &VecDeque<Arc<Message>>) -> Option<usize> {
        match self {
            Self::First => (!messages.is_empty()).then_some(0),
            Self::Equal(kind) => messages.iter().position(|message| message.kind == kind),
            Self::Except(kind) => messages.iter().position(|message| message.kind != kind),
            Self::LowestAtMost(maximum) => messages
                .iter()
                .enumerate()
                .filter(|(_, message)| message.kind <= maximum)
                .min_by_key(|(_, message)| message.kind)
                .map(|(index, _)| index),
            Self::CopyAt(index) => (index < messages.len()).then_some(index),
        }
    }

    fn is_peek(self) -> bool {
        matches!(self, Self::CopyAt(_))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum QueueLookup {
    ById(i32),
    ByIndex(i32),
    Inventory(i32),
}

#[derive(Clone, Copy)]
pub(crate) enum MessageLimit {
    MaxMessageSize,
    DefaultCapacity,
    QueueCount,
    NextId,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct MsqidDs {
    pub(crate) msg_perm: IpcPerm,
    pub(crate) msg_stime: i64,
    pub(crate) msg_rtime: i64,
    pub(crate) msg_ctime: i64,
    pub(crate) msg_cbytes: usize,
    pub(crate) msg_qnum: usize,
    pub(crate) msg_qbytes: usize,
    pub(crate) msg_lspid: Pid,
    pub(crate) msg_lrpid: Pid,
    unused: [usize; 2],
}

impl MsqidDs {
    pub(crate) fn for_user_namespace(mut self, namespace: &UserNamespace) -> Self {
        let perm = &mut self.msg_perm;
        perm.uid = namespace.map_kuid(perm.uid.into()).into();
        perm.cuid = namespace.map_kuid(perm.cuid.into()).into();
        perm.gid = namespace.map_kgid(perm.gid.into()).into();
        perm.cgid = namespace.map_kgid(perm.cgid.into()).into();
        self
    }
}

#[padding_struct]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct MsgInfo {
    msgpool: i32,
    msgmap: i32,
    msgmax: i32,
    msgmnb: i32,
    msgmni: i32,
    msgssz: i32,
    msgtql: i32,
    msgseg: u16,
}

impl MessageQueues {
    pub(super) fn new(owner: Arc<UserNamespace>) -> Arc<Self> {
        Arc::new(Self {
            registry: Mutex::new(Registry {
                slots: BTreeMap::new(),
                keys: BTreeMap::new(),
                next_slot: 0,
                generation: 0,
                next_id: None,
                max_queues: DEFAULT_MSGMNI,
                max_message_size: DEFAULT_MSGMAX,
                default_capacity: DEFAULT_MSGMNB,
            }),
            owner,
        })
    }

    pub(crate) fn get_or_create(
        &self,
        key: IpcKey,
        flags: u32,
        thread: &PosixThread,
    ) -> Result<i32> {
        let options = IpcFlags::from_bits_truncate(flags);
        let mode = (flags & 0o777) as u16;
        let mut registry = self.registry.lock();
        if key != IPC_PRIVATE {
            if let Some(&id) = registry.keys.get(&key) {
                if options.contains(IpcFlags::IPC_CREAT | IpcFlags::IPC_EXCL) {
                    return_errno_with_message!(Errno::EEXIST, "message queue key already exists");
                }
                let state = registry.get(id)?.state.lock();
                self.check_access(
                    &state.status.msg_perm,
                    (mode | mode >> 3 | mode >> 6) & 0o7,
                    thread,
                )?;
                return Ok(id);
            }
            if !options.contains(IpcFlags::IPC_CREAT) {
                return_errno_with_message!(Errno::ENOENT, "message queue key does not exist");
            }
        }
        if registry.slots.len() >= registry.max_queues {
            return_errno_with_message!(Errno::ENOSPC, "message queue limit reached");
        }
        let id = registry.allocate_id()?;
        let credentials = thread.credentials();
        let uid: u32 = credentials.euid().into();
        let gid: u32 = credentials.egid().into();
        let status = MsqidDs {
            msg_perm: IpcPerm {
                key: key.cast_unsigned(),
                uid,
                gid,
                cuid: uid,
                cgid: gid,
                mode,
                seq: (id.cast_unsigned() >> ID_SHIFT) as u16,
                ..Default::default()
            },
            msg_ctime: now(),
            msg_qbytes: registry.default_capacity,
            ..Default::default()
        };
        let queue = Arc::new(MessageQueue {
            id,
            state: Mutex::new(QueueState {
                sender: SavedPid::default(),
                receiver: SavedPid::default(),
                status,
                messages: VecDeque::new(),
                removed: false,
            }),
            readers: WaitQueue::new(),
            writers: WaitQueue::new(),
        });
        registry.slots.insert(id.cast_unsigned() & ID_MASK, queue);
        if key != IPC_PRIVATE {
            registry.keys.insert(key, id);
        }
        Ok(id)
    }

    pub(crate) fn send(
        &self,
        id: i32,
        message: Message,
        nowait: bool,
        ctx: &Context,
    ) -> Result<()> {
        let queue = self.registry.lock().get(id)?.clone();
        let payload_size = message.bytes.len();
        let mut message = Some(message);
        queue.writers.pause_until(|| {
            let mut state = queue.state.lock();
            if let Err(err) = state
                .live()
                .and_then(|_| self.check_access(&state.status.msg_perm, WRITE, ctx.posix_thread))
            {
                return Some(Err(err));
            }
            // Enforce a message count bound even for zero-length messages.
            if state.status.msg_qnum >= state.status.msg_qbytes
                || state.status.msg_cbytes > state.status.msg_qbytes
                || payload_size
                    > state
                        .status
                        .msg_qbytes
                        .saturating_sub(state.status.msg_cbytes)
            {
                return nowait.then(|| Err(Error::new(Errno::EAGAIN)));
            }
            if state.messages.try_reserve(1).is_err() {
                return Some(Err(Error::new(Errno::ENOMEM)));
            }
            state.messages.push_back(Arc::new(message.take().unwrap()));
            state.status.msg_cbytes += payload_size;
            state.status.msg_qnum += 1;
            state.sender = SavedPid::new(&ctx.process);
            state.status.msg_stime = now();
            drop(state);
            queue.readers.wake_all();
            Some(Ok(()))
        })?
    }

    pub(crate) fn receive(
        &self,
        id: i32,
        selection: Selection,
        max_size: usize,
        allow_truncate: bool,
        nowait: bool,
        ctx: &Context,
    ) -> Result<Arc<Message>> {
        let queue = self.registry.lock().get(id)?.clone();
        queue.readers.pause_until(|| {
            let mut state = queue.state.lock();
            if let Err(err) = state
                .live()
                .and_then(|_| self.check_access(&state.status.msg_perm, READ, ctx.posix_thread))
            {
                return Some(Err(err));
            }
            let Some(index) = selection.find(&state.messages) else {
                return nowait.then(|| Err(Error::new(Errno::ENOMSG)));
            };
            let message = &state.messages[index];
            if message.bytes.len() > max_size {
                if !allow_truncate {
                    return Some(Err(Error::new(Errno::E2BIG)));
                }
                if selection.is_peek() {
                    return Some(Err(Error::new(Errno::EINVAL)));
                }
            }
            if selection.is_peek() {
                return Some(Ok(message.clone()));
            }
            let message = state.messages.remove(index).unwrap();
            state.status.msg_cbytes -= message.bytes.len();
            state.status.msg_qnum -= 1;
            state.receiver = SavedPid::new(&ctx.process);
            state.status.msg_rtime = now();
            drop(state);
            queue.writers.wake_all();
            Some(Ok(message))
        })?
    }

    pub(crate) fn stat(&self, lookup: QueueLookup, thread: &PosixThread) -> Result<(i32, MsqidDs)> {
        let queue = {
            let registry = self.registry.lock();
            match lookup {
                QueueLookup::ById(id) => registry.get(id)?,
                QueueLookup::ByIndex(index) | QueueLookup::Inventory(index) => registry
                    .slots
                    .get(&(index.cast_unsigned() & ID_MASK))
                    .ok_or_else(|| Error::new(Errno::EINVAL))?,
            }
            .clone()
        };
        let state = queue.state.lock();
        state.live()?;
        if !matches!(lookup, QueueLookup::Inventory(_)) {
            self.check_access(&state.status.msg_perm, READ, thread)?;
        }
        Ok((queue.id, state.descriptor(thread.process().pid_ns())))
    }

    pub(crate) fn set(&self, id: i32, input: MsqidDs, ctx: &Context) -> Result<()> {
        let (queue, default_capacity) = {
            let registry = self.registry.lock();
            (registry.get(id)?.clone(), registry.default_capacity)
        };
        let mut state = queue.state.lock();
        state.live()?;
        self.check_owner(&state.status.msg_perm, ctx.posix_thread)?;
        if input.msg_qbytes > default_capacity
            && !is_capable(
                UserNamespace::get_init_singleton(),
                ctx.posix_thread,
                CapSet::SYS_RESOURCE,
            )
        {
            return_errno_with_message!(
                Errno::EPERM,
                "message queue capacity exceeds the namespace default"
            );
        }
        let namespace = ctx.thread_local.borrow_user_ns();
        let uid = namespace.make_kuid(input.msg_perm.uid)?;
        let gid = namespace.make_kgid(input.msg_perm.gid)?;
        state.status.msg_perm.uid = uid.into();
        state.status.msg_perm.gid = gid.into();
        state.status.msg_perm.mode = input.msg_perm.mode & 0o777;
        state.status.msg_qbytes = input.msg_qbytes;
        state.status.msg_ctime = now();
        drop(state);
        queue.readers.wake_all();
        queue.writers.wake_all();
        Ok(())
    }

    pub(crate) fn remove(&self, id: i32, thread: &PosixThread) -> Result<()> {
        let (queue, removed_messages) = {
            let mut registry = self.registry.lock();
            let queue = registry.get(id)?.clone();
            let mut state = queue.state.lock();
            self.check_owner(&state.status.msg_perm, thread)?;
            let key = state.status.msg_perm.key.cast_signed();
            if key != IPC_PRIVATE {
                registry.keys.remove(&key);
            }
            registry.slots.remove(&(id.cast_unsigned() & ID_MASK));
            state.removed = true;
            let removed_messages = core::mem::take(&mut state.messages);
            drop(state);
            (queue, removed_messages)
        };
        queue.readers.wake_all();
        queue.writers.wake_all();
        drop(removed_messages);
        Ok(())
    }

    pub(crate) fn info(&self, usage: bool) -> (i32, MsgInfo) {
        let registry = self.registry.lock();
        let (pool, messages, bytes) = if usage {
            let (messages, bytes) =
                registry
                    .slots
                    .values()
                    .fold((0usize, 0usize), |(num, bytes), queue| {
                        let state = queue.state.lock();
                        (
                            num.saturating_add(state.status.msg_qnum),
                            bytes.saturating_add(state.status.msg_cbytes),
                        )
                    });
            (registry.slots.len(), messages, bytes)
        } else {
            (
                DEFAULT_MSGMNI * DEFAULT_MSGMNB / 1024,
                DEFAULT_MSGMNB,
                DEFAULT_MSGMNB,
            )
        };
        let max_index = registry
            .slots
            .last_key_value()
            .map_or(0, |(&slot, _)| slot as i32);
        let info = MsgInfo {
            msgpool: pool as i32,
            msgmap: messages.min(i32::MAX as usize) as i32,
            msgmax: registry.max_message_size as i32,
            msgmnb: registry.default_capacity as i32,
            msgmni: registry.max_queues as i32,
            msgssz: 16,
            msgtql: bytes.min(i32::MAX as usize) as i32,
            msgseg: u16::MAX,
            ..Default::default()
        };
        (max_index, info)
    }

    pub(crate) fn read_limit(&self, limit: MessageLimit) -> i32 {
        let registry = self.registry.lock();
        match limit {
            MessageLimit::MaxMessageSize => registry.max_message_size as i32,
            MessageLimit::DefaultCapacity => registry.default_capacity as i32,
            MessageLimit::QueueCount => registry.max_queues as i32,
            MessageLimit::NextId => registry.next_id.unwrap_or(-1),
        }
    }

    pub(crate) fn proc_snapshot(&self, namespace: &UserNamespace) -> Result<String> {
        let registry = self.registry.lock();
        let mut output = String::new();
        output
            .try_reserve(128 + registry.slots.len() * 256)
            .map_err(|_| Error::new(Errno::ENOMEM))?;
        output.push_str("       key      msqid perms      cbytes       qnum lspid lrpid   uid   gid  cuid  cgid      stime      rtime      ctime\n");
        for queue in registry.slots.values() {
            let descriptor = queue
                .state
                .lock()
                .descriptor(current!().pid_ns())
                .for_user_namespace(namespace);
            let permission = descriptor.msg_perm;
            writeln!(
                output,
                "{:10} {:10} {:5o} {:11} {:10} {:5} {:5} {:5} {:5} {:5} {:5} {:10} {:10} {:10}",
                permission.key.cast_signed(),
                queue.id,
                permission.mode,
                descriptor.msg_cbytes,
                descriptor.msg_qnum,
                descriptor.msg_lspid,
                descriptor.msg_lrpid,
                permission.uid,
                permission.gid,
                permission.cuid,
                permission.cgid,
                descriptor.msg_stime,
                descriptor.msg_rtime,
                descriptor.msg_ctime,
            )
            .expect("formatting into a String must succeed");
        }
        Ok(output)
    }

    pub(crate) fn write_limit(
        &self,
        limit: MessageLimit,
        value: u64,
        thread: &PosixThread,
    ) -> Result<()> {
        let is_admin = is_capable(&self.owner, thread, CapSet::SYS_ADMIN);
        let can_restore = matches!(limit, MessageLimit::NextId)
            && is_capable(&self.owner, thread, CapSet::CHECKPOINT_RESTORE);
        if !is_admin && !can_restore {
            return_errno_with_message!(
                Errno::EPERM,
                "changing message queue settings requires a capability"
            );
        }
        let value = i32::try_from(value).map_err(|_| Error::new(Errno::EINVAL))?;
        let mut registry = self.registry.lock();
        match limit {
            MessageLimit::MaxMessageSize => registry.max_message_size = value as usize,
            MessageLimit::DefaultCapacity => registry.default_capacity = value as usize,
            MessageLimit::QueueCount => {
                if value as u32 > SLOT_COUNT {
                    return_errno_with_message!(
                        Errno::EINVAL,
                        "message queue count exceeds the number of slots"
                    );
                }
                registry.max_queues = value as usize;
            }
            MessageLimit::NextId => registry.next_id = Some(value),
        }
        Ok(())
    }

    fn check_access(
        &self,
        permission: &IpcPerm,
        requested: u16,
        thread: &PosixThread,
    ) -> Result<()> {
        let credentials = thread.credentials();
        let uid: u32 = credentials.euid().into();
        let gid: u32 = credentials.egid().into();
        let granted = if uid == permission.uid || uid == permission.cuid {
            permission.mode >> 6
        } else if gid == permission.gid || gid == permission.cgid || {
            let groups = credentials.groups();
            groups.contains(&permission.gid.into()) || groups.contains(&permission.cgid.into())
        } {
            permission.mode >> 3
        } else {
            permission.mode
        };
        if requested & granted == requested || is_capable(&self.owner, thread, CapSet::IPC_OWNER) {
            return Ok(());
        }
        return_errno_with_message!(Errno::EACCES, "message queue access is denied");
    }

    fn check_owner(&self, permission: &IpcPerm, thread: &PosixThread) -> Result<()> {
        let uid: u32 = thread.credentials().euid().into();
        if uid == permission.uid
            || uid == permission.cuid
            || is_capable(&self.owner, thread, CapSet::SYS_ADMIN)
        {
            return Ok(());
        }
        return_errno_with_message!(Errno::EPERM, "message queue owner permission is required");
    }
}

fn is_capable(namespace: &UserNamespace, thread: &PosixThread, cap: CapSet) -> bool {
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(namespace, thread, cap)).is_ok()
}

fn now() -> i64 {
    RealTimeCoarseClock::get().read_time().as_secs() as i64
}

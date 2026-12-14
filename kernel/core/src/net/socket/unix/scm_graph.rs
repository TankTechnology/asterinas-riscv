// SPDX-License-Identifier: MPL-2.0

//! Collect cycles formed by UNIX sockets carrying SCM_RIGHTS.
//!
//! An edge goes from the socket that can receive a message to each UNIX
//! socket in its file list. A strong reference outside these lists (including
//! a file in transit through sendmsg or recvmsg) roots the entire reachable
//! subgraph. Other file types are opaque and may conservatively retain sockets.
//!
//! Queue locks precede GRAPH. Never lock sockets or destroy files under GRAPH:
//! closing a file can itself discard queued messages.

use core::{
    mem,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use spin::Once;

use super::{UnixDatagramSocket, UnixStreamSocket};
use crate::{
    fs::file::FileLike,
    prelude::*,
    thread::work_queue::{WorkPriority, submit_work_func},
    time::{
        Timer,
        clocks::MonotonicClock,
        timer::{Timeout, TimerGuard},
    },
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SocketId(u64);

impl SocketId {
    pub(super) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    fn of(file: &dyn FileLike) -> Option<Self> {
        if let Some(socket) = file.downcast_ref::<UnixStreamSocket>() {
            return Some(socket.id);
        }
        file.downcast_ref::<UnixDatagramSocket>()
            .map(UnixDatagramSocket::id)
    }
}

/// A pending stream's messages belong to the listener until accept.
/// Keep the identity alive independently of both the file and its queue.
#[derive(Clone)]
pub(super) struct Receiver(Arc<AtomicU64>);

impl Receiver {
    pub(super) fn new() -> Self {
        Self(Arc::new(AtomicU64::new(SocketId::new().0)))
    }

    pub(super) fn id(&self) -> SocketId {
        SocketId(self.0.load(Ordering::Relaxed))
    }

    /// Only before publishing the connection to its peer.
    pub(super) fn initialize(&self, id: SocketId) {
        self.0.store(id.0, Ordering::Relaxed);
    }

    pub(super) fn accept(&self) -> SocketId {
        let id = SocketId::new();
        // Serialize the change for all messages, including concurrent sends.
        let _graph = GRAPH.lock();
        self.0.store(id.0, Ordering::Relaxed);
        id
    }
}

struct Batch {
    receiver: Receiver,
    files: Vec<Arc<dyn FileLike>>,
}

struct Graph {
    batches: BTreeMap<u64, Batch>,
    scheduled: bool,
}

static GRAPH: Mutex<Graph> = Mutex::new(Graph {
    batches: BTreeMap::new(),
    scheduled: false,
});

/// The queue's exclusive handle to a batch. Plain files stay in the queue.
pub(super) struct InFlight(u64);

impl InFlight {
    pub(super) fn enqueue(receiver: &Receiver, files: &mut Vec<Arc<dyn FileLike>>) -> Option<Self> {
        if !files
            .iter()
            .any(|file| SocketId::of(file.as_ref()).is_some())
        {
            return None;
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let key = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut graph = GRAPH.lock();
        graph.batches.insert(
            key,
            Batch {
                receiver: receiver.clone(),
                files: mem::take(files),
            },
        );
        if !graph.scheduled {
            graph.scheduled = true;
            schedule();
        }
        Some(Self(key))
    }

    pub(super) fn peek(&self) -> Vec<Arc<dyn FileLike>> {
        GRAPH
            .lock()
            .batches
            .get(&self.0)
            .map(|batch| batch.files.clone())
            .unwrap_or_default()
    }

    pub(super) fn take(mut self) -> Vec<Arc<dyn FileLike>> {
        let key = mem::take(&mut self.0);
        let batch = GRAPH.lock().batches.remove(&key);
        batch.map(|batch| batch.files).unwrap_or_default()
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if self.0 != 0 {
            let batch = GRAPH.lock().batches.remove(&self.0);
            drop(batch);
        }
    }
}

// A socket may lose its last external reference without any queue operation
// (e.g. close-on-exec). Recheck while UNIX rights are pending. The timer only
// submits work; scanning and file destruction require task context.
fn schedule() {
    static TIMER: Once<Arc<Timer>> = Once::new();
    let timer = TIMER.call_once(|| {
        MonotonicClock::timer_manager().create_timer(|_: TimerGuard| {
            submit_work_func(collect, WorkPriority::Normal);
        })
    });
    timer
        .lock()
        .set_timeout(Timeout::After(Duration::from_millis(200)));
}

#[derive(Default)]
struct Node {
    queued: usize,
    strong: usize,
    targets: Vec<SocketId>,
    live: bool,
}

#[derive(Default)]
struct Snapshot(BTreeMap<SocketId, Node>);

impl Snapshot {
    fn edge(&mut self, from: SocketId, to: SocketId, strong: usize) {
        self.0.entry(from).or_default().targets.push(to);
        let target = self.0.entry(to).or_default();
        target.queued += 1;
        target.strong = strong;
    }

    fn mark(&mut self) {
        // Owners absent from the file lists cannot be part of a cycle.
        let mut pending: Vec<_> = self
            .0
            .iter()
            .filter(|(_, node)| node.queued == 0 || node.strong > node.queued)
            .map(|(&id, _)| id)
            .collect();
        while let Some(id) = pending.pop() {
            let node = self.0.get_mut(&id).unwrap();
            if !node.live {
                node.live = true;
                pending.append(&mut node.targets);
            }
        }
    }
}

fn collect() {
    let mut garbage = Vec::new();
    {
        let mut graph = GRAPH.lock();
        let mut snapshot = Snapshot::default();
        for batch in graph.batches.values() {
            for file in &batch.files {
                if let Some(id) = SocketId::of(file.as_ref()) {
                    snapshot.edge(batch.receiver.id(), id, Arc::strong_count(file));
                }
            }
        }
        snapshot.mark();
        graph.batches.retain(|_, batch| {
            if snapshot.0[&batch.receiver.id()].live {
                return true;
            }
            garbage.push(mem::take(&mut batch.files));
            false
        });
        graph.scheduled = !graph.batches.is_empty();
        if graph.scheduled {
            schedule();
        }
    }
    drop(garbage);
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn duplicate_rights_count_individually() {
        let a = SocketId::new();
        let mut graph = Snapshot::default();
        graph.edge(a, a, 2);
        graph.edge(a, a, 2);
        graph.mark();
        assert!(!graph.0[&a].live);
    }

    #[ktest]
    fn external_reference_roots_cycle() {
        let a = SocketId::new();
        let b = SocketId::new();
        let mut graph = Snapshot::default();
        graph.edge(a, b, 1);
        graph.edge(b, a, 2);
        graph.mark();
        assert!(graph.0[&a].live && graph.0[&b].live);
    }

    #[ktest]
    fn reachability_follows_receive_direction() {
        let root = SocketId::new();
        let a = SocketId::new();
        let b = SocketId::new();
        let mut graph = Snapshot::default();
        graph.edge(root, a, 3);
        graph.edge(a, a, 3);
        graph.edge(b, a, 3);
        graph.edge(b, b, 1);
        graph.mark();
        assert!(graph.0[&root].live && graph.0[&a].live);
        assert!(!graph.0[&b].live);
    }
}

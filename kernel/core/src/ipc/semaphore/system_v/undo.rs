// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::sem_set::SemaphoreSet;
use crate::{
    ipc::{IpcId, IpcNamespace},
    prelude::*,
    process::SavedPid,
};

/// Only attached tasks and their synchronous semops hold strong references.
/// Observers compare the list ID,
/// so an inspection cannot postpone the last task's adjustments.
pub(crate) struct SemUndo {
    list: SpinLock<Option<Arc<UndoList>>>,
}

pub(in crate::ipc) struct UndoList {
    id: u64,
    last_key: AtomicUsize,
    targets: SpinLock<BTreeMap<usize, UndoTarget>>,
}

struct UndoTarget {
    namespace: Weak<IpcNamespace>,
    semid: IpcId,
    // Keeps the identity distinct even if IPC_RMID recycles the numeric semid.
    identity: Weak<()>,
}

impl UndoList {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(in crate::ipc) fn register(
        &self,
        ns: &Arc<IpcNamespace>,
        semid: IpcId,
        set: &SemaphoreSet,
    ) {
        let key = Arc::as_ptr(&set.identity) as usize;
        if self.last_key.load(Ordering::Acquire) == key {
            return;
        }
        let mut targets = self.targets.lock();
        if !targets.contains_key(&key) {
            targets.retain(|_, t| t.identity.strong_count() != 0);
            targets.insert(
                key,
                UndoTarget {
                    namespace: Arc::downgrade(ns),
                    semid,
                    identity: Arc::downgrade(&set.identity),
                },
            );
        }
        self.last_key.store(key, Ordering::Release);
    }

    fn new() -> Arc<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            last_key: AtomicUsize::new(0),
            targets: SpinLock::new(BTreeMap::new()),
        })
    }
}

impl Default for SemUndo {
    fn default() -> Self {
        Self {
            list: SpinLock::new(None),
        }
    }
}

impl SemUndo {
    pub(crate) fn fork(&self, shared: bool) -> Self {
        let list = shared.then(|| self.get_or_create());
        Self {
            list: SpinLock::new(list),
        }
    }

    pub(crate) fn id(&self) -> u64 {
        self.list.lock().as_ref().map_or(0, |list| list.id)
    }

    pub(super) fn get_or_create(&self) -> Arc<UndoList> {
        self.list.lock().get_or_insert_with(UndoList::new).clone()
    }

    pub(crate) fn detach(&self, pid: SavedPid) {
        let list = self.list.lock().take();
        let Some(mut list) = list.and_then(Arc::into_inner) else {
            return;
        };
        // Release all list locks before acquiring the namespace and set locks.
        for target in core::mem::take(list.targets.get_mut()).into_values() {
            if let Some(ns) = target.namespace.upgrade() {
                ns.apply_sem_undo(target.semid, &target.identity, list.id, pid.clone());
            }
        }
    }
}

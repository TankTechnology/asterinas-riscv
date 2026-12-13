// SPDX-License-Identifier: MPL-2.0

use alloc::{collections::btree_map::Entry, format};

use crate::prelude::*;

#[derive(Debug)]
pub(crate) struct AbstractHandle {
    name: Arc<[u8]>,
    table: Weak<AbstractNameTable>,
}

impl AbstractHandle {
    pub(crate) fn name(&self) -> Arc<[u8]> {
        self.name.clone()
    }
}

impl Drop for AbstractHandle {
    fn drop(&mut self) {
        if let Some(table) = self.table.upgrade() {
            table.remove(self.name());
        }
    }
}

/// Abstract UNIX socket addresses within one network namespace.
pub(in crate::net) struct AbstractNameTable {
    handles: RwLock<BTreeMap<Arc<[u8]>, Weak<AbstractHandle>>>,
}

impl AbstractNameTable {
    pub(in crate::net) const fn new() -> Self {
        Self {
            handles: RwLock::new(BTreeMap::new()),
        }
    }

    pub(in crate::net::socket::unix) fn create(
        self: &Arc<Self>,
        name: Arc<[u8]>,
    ) -> Result<Arc<AbstractHandle>> {
        self.try_create(name)
            .ok_or_else(|| errno!(EADDRINUSE, "the abstract name is already in use"))
    }

    fn try_create(self: &Arc<Self>, name: Arc<[u8]>) -> Option<Arc<AbstractHandle>> {
        let mut handles = self.handles.write();

        let mut entry = handles.entry(name.clone());

        if let Entry::Occupied(ref occupied) = entry {
            // The handle is in use only if its strong count is greater than zero.
            if occupied.get().strong_count() > 0 {
                return None;
            }
        }

        let new_handle = Arc::new(AbstractHandle {
            name,
            table: Arc::downgrade(self),
        });
        let weak_handle = Arc::downgrade(&new_handle);

        match entry {
            Entry::Occupied(ref mut occupied) => {
                occupied.insert(weak_handle);
            }
            Entry::Vacant(vacant) => {
                vacant.insert(weak_handle);
            }
        }

        Some(new_handle)
    }

    fn remove(&self, name: Arc<[u8]>) {
        let mut handles = self.handles.write();

        let Entry::Occupied(occupied) = handles.entry(name) else {
            return;
        };

        // Due to race conditions between `AbstractHandle::drop` and `AbstractNameTable::create`, the
        // entry may be occupied by another handle.
        //
        // Therefore, before removing the entry, we must check again if the entry should be removed.
        if occupied.get().strong_count() == 0 {
            occupied.remove();
        }
    }

    pub(in crate::net::socket::unix) fn lookup(&self, name: &[u8]) -> Result<Arc<AbstractHandle>> {
        let handles = self.handles.read();

        handles
            .get(name)
            .and_then(Weak::upgrade)
            .ok_or_else(|| errno!(ECONNREFUSED, "the abstract name does not exist"))
    }

    pub(in crate::net::socket::unix) fn alloc_ephemeral(
        self: &Arc<Self>,
    ) -> Result<Arc<AbstractHandle>> {
        // See "Autobind feature" in the man pages:
        // <https://man7.org/linux/man-pages/man7/unix.7.html>.
        //
        // Note that false negatives are fine here. So we don't mind race conditions.
        //
        // TODO: Always starting with the first name is inefficient and leads to contention.
        // Instead, we should generate some random names and check their availability.
        (0..(1 << 20))
            .map(|num| format!("{:05x}", num))
            .map(|name| Arc::from(name.as_bytes()))
            .find_map(|name| self.try_create(name))
            .ok_or_else(|| errno!(ENOSPC, "no ephemeral abstract name is available"))
    }
}

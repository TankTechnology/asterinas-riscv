// SPDX-License-Identifier: MPL-2.0

use core::{
    iter::successors,
    sync::atomic::{AtomicU32, Ordering},
};

use hashbrown::HashMap;
use spin::Once;

use crate::{
    prelude::*,
    process::{Uid, UserNamespace},
};

const MAX_LIMIT: u32 = i32::MAX as u32;
static MAX_QUEUED_EVENTS: AtomicU32 = AtomicU32::new(16384);
static MAX_USER_INSTANCES: AtomicU32 = AtomicU32::new(128);
static MAX_USER_WATCHES: AtomicU32 = AtomicU32::new(65536);

#[derive(Clone, Copy)]
pub(crate) enum InotifyLimit {
    QueuedEvents,
    UserInstances,
    UserWatches,
}

impl InotifyLimit {
    fn value(self) -> &'static AtomicU32 {
        match self {
            Self::QueuedEvents => &MAX_QUEUED_EVENTS,
            Self::UserInstances => &MAX_USER_INSTANCES,
            Self::UserWatches => &MAX_USER_WATCHES,
        }
    }

    pub(crate) fn get(self) -> u32 {
        self.value().load(Ordering::Relaxed)
    }

    pub(crate) fn set(self, value: u64) -> Result<()> {
        if value > u64::from(MAX_LIMIT) {
            return Err(errno!(EINVAL, "inotify limit exceeds INT_MAX"));
        }
        self.value().store(value as u32, Ordering::Relaxed);
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Resource {
    Instance,
    Watch,
}

type Account = (usize, u32, Resource);

fn counts() -> &'static SpinLock<HashMap<Account, u32>> {
    // Marks may be destroyed while holding a publisher spinlock.
    static COUNTS: Once<SpinLock<HashMap<Account, u32>>> = Once::new();
    COUNTS.call_once(|| SpinLock::new(HashMap::new()))
}

/// An instance charges its opener's effective UID. Its watches are charged to
/// the same account even if the descriptor is inherited or passed to another user.
pub(super) struct InotifyCharge {
    user_ns: Arc<UserNamespace>,
    uid: Uid,
    resource: Resource,
}

impl InotifyCharge {
    pub(super) fn instance(user_ns: Arc<UserNamespace>, uid: Uid) -> Result<Self> {
        Self::charge(user_ns, uid, Resource::Instance)
    }

    pub(super) fn watch(&self) -> Result<Self> {
        Self::charge(self.user_ns.clone(), self.uid, Resource::Watch)
    }

    fn charge(user_ns: Arc<UserNamespace>, uid: Uid, resource: Resource) -> Result<Self> {
        let mut counts = counts().lock();
        let (limit, error) = match resource {
            Resource::Instance => (InotifyLimit::UserInstances, Errno::EMFILE),
            Resource::Watch => (InotifyLimit::UserWatches, Errno::ENOSPC),
        };

        for (key, is_initial) in Self::accounts(&user_ns, uid, resource) {
            let maximum = if is_initial { limit.get() } else { MAX_LIMIT };
            if counts.get(&key).copied().unwrap_or(0) >= maximum {
                return Err(Error::new(error));
            }
        }
        for (key, _) in Self::accounts(&user_ns, uid, resource) {
            *counts.entry(key).or_default() += 1;
        }
        drop(counts);
        Ok(Self {
            user_ns,
            uid,
            resource,
        })
    }

    fn accounts(
        user_ns: &Arc<UserNamespace>,
        uid: Uid,
        resource: Resource,
    ) -> impl Iterator<Item = (Account, bool)> + '_ {
        successors(Some((user_ns, uid)), |(ns, _)| {
            ns.parent_ns().zip(ns.owner_uid().ok())
        })
        .map(move |(ns, uid)| {
            // Every charge owns the namespace and retains its ancestors.
            (
                (Arc::as_ptr(ns) as usize, uid.into(), resource),
                ns.parent_ns().is_none(),
            )
        })
    }
}

impl Drop for InotifyCharge {
    fn drop(&mut self) {
        use hashbrown::hash_map::Entry;

        let mut counts = counts().lock();
        for (key, _) in Self::accounts(&self.user_ns, self.uid, self.resource) {
            if let Entry::Occupied(mut entry) = counts.entry(key) {
                if *entry.get() == 1 {
                    entry.remove();
                } else {
                    *entry.get_mut() -= 1;
                }
            }
        }
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn reject_out_of_range_without_mutating_limits() {
        for limit in [
            InotifyLimit::UserInstances,
            InotifyLimit::UserWatches,
            InotifyLimit::QueuedEvents,
        ] {
            let saved = limit.get();
            assert_eq!(
                limit.set(u64::from(MAX_LIMIT) + 1).unwrap_err().error(),
                Errno::EINVAL
            );
            assert_eq!(limit.get(), saved);
        }
    }

    #[ktest]
    fn release_last_charge_removes_account() {
        let ns = UserNamespace::initial_for_ktest();
        let uid = Uid::new(23890);
        let get_count = |res| {
            let (key, _) = InotifyCharge::accounts(ns, uid, res).next().unwrap();
            counts().lock().get(&key).copied()
        };
        let opener = InotifyCharge::instance(ns.clone(), uid).unwrap();
        let a = opener.watch().unwrap();
        let b = opener.watch().unwrap();
        assert_eq!(get_count(Resource::Watch), Some(2));
        drop(a);
        assert_eq!(get_count(Resource::Watch), Some(1));
        drop(opener);
        assert_eq!(get_count(Resource::Instance), None);
        drop(b);
        assert_eq!(get_count(Resource::Watch), None);
    }

    #[ktest]
    fn instance_charge_is_per_user() {
        let ns = UserNamespace::initial_for_ktest();
        let reserve = |uid| InotifyCharge::instance(ns.clone(), Uid::new(uid));
        let mut held = Vec::new();
        for _ in 0..InotifyLimit::UserInstances.get() {
            held.push(reserve(23891).unwrap());
        }
        assert_eq!(reserve(23891).err().unwrap().error(), Errno::EMFILE);
        assert!(reserve(23892).is_ok());
        held.pop();
        assert!(reserve(23891).is_ok());
    }
}

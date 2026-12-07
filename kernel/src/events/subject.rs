// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicUsize, Ordering};

use keyable_arc::KeyableWeak;
use ostd::sync::LocalIrqDisabled;

use super::{Events, EventsFilter, Observer};
use crate::prelude::*;

/// A subject that notifies interesting events to registered observers.
///
/// This type does not have any inner locks. Therefore, users need to maintain an outer lock to
/// obtain a mutable reference. Consequently, observers can break the atomic mode as long as the
/// outer lock also permits it.
pub struct Subject<E: Events>(BTreeSet<KeyableWeak<dyn Observer<E>>>);

#[expect(dead_code)]
impl<E: Events> Subject<E> {
    /// Creates an empty subject.
    pub const fn new() -> Self {
        Self(BTreeSet::new())
    }

    /// Registers an observer.
    ///
    /// A registered observer will get notified through its `on_events` method.
    pub fn register_observer(&mut self, observer: Weak<dyn Observer<E>>) {
        self.0.insert(KeyableWeak::from(observer));
    }

    /// Unregisters an observer.
    ///
    /// If such an observer is found, then the registered observer will be
    /// removed from the set and this method will return `true`. Otherwise,
    /// a `false` will be returned.
    pub fn unregister_observer(&mut self, observer: &Weak<dyn Observer<E>>) -> bool {
        self.0.remove(&KeyableWeak::from(observer.clone()))
    }

    /// Notifies events to all registered observers.
    ///
    /// It will remove the observers which have been freed.
    pub fn notify_observers(&mut self, events: &E) {
        self.0.retain(|observer| {
            if let Some(observer) = observer.upgrade() {
                observer.on_events(events);
                true
            } else {
                false
            }
        });
    }
}

impl<E: Events> Default for Subject<E> {
    fn default() -> Self {
        Self::new()
    }
}

/// A synchronized subject that notifies interesting events to registered observers.
///
/// This type can be used via an immutable reference across threads. To enable this, the type
/// maintains registered observers in a spin lock. As a result, when called on events, all
/// registered observers should not break atomic mode. See also [`Subject`] if the condition may be
/// violated.
pub struct SyncSubject<E: Events, F: EventsFilter<E> = ()> {
    // A list that maintains all interesting observers while retaining capacity
    // across 0 <-> 1 observer transitions so blocking waits do not allocate or
    // free heap nodes with local IRQs disabled.
    observers: SpinLock<Vec<(Weak<dyn Observer<E>>, F)>, LocalIrqDisabled>,
    // To reduce lock contentions, we maintain a counter for the size of the table
    num_observers: AtomicUsize,
}

impl<E: Events, F: EventsFilter<E>> SyncSubject<E, F> {
    /// Creates an empty subject.
    pub const fn new() -> Self {
        Self {
            observers: SpinLock::new(Vec::new()),
            num_observers: AtomicUsize::new(0),
        }
    }

    /// Registers an observer.
    ///
    /// A registered observer will get notified through its `on_events` method.
    /// If events `filter` is provided, only filtered events will notify the observer.
    ///
    /// If the given observer has already been registered, then its registered events
    /// filter will be updated.
    pub fn register_observer(&self, observer: Weak<dyn Observer<E>>, filter: F) {
        let mut observers = self.observers.lock();
        if let Some((_, existing_filter)) = observers
            .iter_mut()
            .find(|(existing, _)| Weak::ptr_eq(existing, &observer))
        {
            *existing_filter = filter;
            return;
        }
        if observers.capacity() == 0 {
            observers.reserve(2);
        }
        observers.push((observer, filter));
        // This `Acquire` pairs with the `Release` in `notify_observers`.
        self.num_observers.fetch_add(1, Ordering::Acquire);
    }

    /// Unregisters an observer.
    ///
    /// If such an observer is found, then the registered observer will be
    /// removed from the subject and returned as the return value. Otherwise,
    /// a `None` will be returned.
    pub fn unregister_observer(
        &self,
        observer: &Weak<dyn Observer<E>>,
    ) -> Option<Weak<dyn Observer<E>>> {
        let mut observers = self.observers.lock();
        let pos = observers
            .iter()
            .position(|(existing, _)| Weak::ptr_eq(existing, observer))?;
        let (removed, _) = observers.swap_remove(pos);
        self.num_observers.fetch_sub(1, Ordering::Relaxed);
        Some(removed)
    }

    /// Returns whether any observers are currently registered.
    #[inline]
    pub fn has_observers(&self) -> bool {
        self.num_observers.load(Ordering::Acquire) != 0
    }

    /// Notifies events to all registered observers.
    ///
    /// It will remove the observers which have been freed.
    pub fn notify_observers(&self, events: &E) {
        self.notify_observers_impl(events, false);
    }

    /// Notifies synchronous-IPC events to all registered observers.
    pub fn notify_observers_sync(&self, events: &E) {
        self.notify_observers_impl(events, true);
    }

    fn notify_observers_impl(&self, events: &E, sync: bool) {
        // Fast path.
        //
        // Note: This must be an `Acquire` load, to ensure that even if this fast path is used, a
        // concurrently registered observer will see the event we want to notify. It must not be a
        // read-modify-write: `notify_observers` runs on every readiness event (pipe writes, wake
        // ups, epoll), and taking the cache line exclusively there costs more than the whole
        // check on an in-order RISC-V core.
        if self.num_observers.load(Ordering::Acquire) == 0 {
            return;
        }

        // Slow path: broadcast the new events to all observers.
        let mut num_freed = 0;
        let mut observers = self.observers.lock();
        observers.retain(|(observer, filter)| {
            if !filter.filter(events) {
                if observer.strong_count() == 0 {
                    num_freed += 1;
                    return false;
                }
                return true;
            }
            if let Some(observer) = observer.upgrade() {
                if sync {
                    observer.on_events_sync(events);
                } else {
                    observer.on_events(events);
                }
                true
            } else {
                num_freed += 1;
                false
            }
        });
        if num_freed > 0 {
            self.num_observers.fetch_sub(num_freed, Ordering::Relaxed);
        }
    }
}

impl<E: Events> Default for SyncSubject<E> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(ktest)]
mod test {
    use core::sync::atomic::AtomicU32;

    use ostd::prelude::*;

    use super::*;
    use crate::events::IoEvents;

    struct MaskObserver(AtomicU32);

    impl Observer<IoEvents> for MaskObserver {
        fn on_events(&self, events: &IoEvents) {
            self.0.fetch_or(events.bits(), Ordering::Relaxed);
        }
    }

    #[ktest]
    fn sync_subject_retains_capacity_and_updates_filters() {
        let subject: SyncSubject<IoEvents, IoEvents> = SyncSubject::new();
        let obs = Arc::new(MaskObserver(AtomicU32::new(0)));
        let weak: Weak<dyn Observer<IoEvents>> = Arc::downgrade(&obs) as _;

        subject.register_observer(weak.clone(), IoEvents::IN);
        subject.notify_observers(&IoEvents::OUT);
        assert_eq!(obs.0.load(Ordering::Relaxed), 0);

        subject.register_observer(weak.clone(), IoEvents::IN | IoEvents::OUT);
        subject.notify_observers(&IoEvents::OUT);
        assert_eq!(obs.0.load(Ordering::Relaxed), IoEvents::OUT.bits());

        assert!(subject.unregister_observer(&weak).is_some());
        assert!(subject.unregister_observer(&weak).is_none());
        assert!(subject.observers.lock().capacity() >= 2);
    }
}

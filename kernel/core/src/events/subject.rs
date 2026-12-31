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
pub(crate) struct Subject<E: Events>(BTreeSet<KeyableWeak<dyn Observer<E>>>);

#[expect(dead_code)]
impl<E: Events> Subject<E> {
    /// Creates an empty subject.
    pub(crate) const fn new() -> Self {
        Self(BTreeSet::new())
    }

    /// Registers an observer.
    ///
    /// A registered observer will get notified through its `on_events` method.
    pub(crate) fn register_observer(&mut self, observer: Weak<dyn Observer<E>>) {
        self.0.insert(KeyableWeak::from(observer));
    }

    /// Unregisters an observer.
    ///
    /// If such an observer is found, then the registered observer will be
    /// removed from the set and this method will return `true`. Otherwise,
    /// a `false` will be returned.
    pub(crate) fn unregister_observer(&mut self, observer: &Weak<dyn Observer<E>>) -> bool {
        self.0.remove(&KeyableWeak::from(observer.clone()))
    }

    /// Notifies events to all registered observers.
    ///
    /// It will remove the observers which have been freed.
    pub(crate) fn notify_observers(&mut self, events: &E) {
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

struct ObserverTable<E: Events, F: EventsFilter<E>> {
    inline: [Option<(KeyableWeak<dyn Observer<E>>, F)>; 2],
    overflow: BTreeMap<KeyableWeak<dyn Observer<E>>, F>,
}

impl<E: Events, F: EventsFilter<E>> ObserverTable<E, F> {
    const fn new() -> Self {
        Self {
            inline: [None, None],
            overflow: BTreeMap::new(),
        }
    }
}

/// A synchronized subject that notifies interesting events to registered observers.
///
/// This type can be used via an immutable reference across threads. To enable this, the type
/// maintains registered observers in a spin lock. As a result, when called on events, all
/// registered observers should not break atomic mode. See also [`Subject`] if the condition may be
/// violated.
pub(crate) struct SyncSubject<E: Events, F: EventsFilter<E> = ()> {
    // A table that maintains all interesting observers (2 inline slots avoid heap
    // allocation on the common pipe/socket single-waiter path).
    observers: SpinLock<ObserverTable<E, F>, LocalIrqDisabled>,
    // To reduce lock contentions, we maintain a counter for the size of the table
    num_observers: AtomicUsize,
}

impl<E: Events, F: EventsFilter<E>> SyncSubject<E, F> {
    /// Creates an empty subject.
    pub(crate) const fn new() -> Self {
        Self {
            observers: SpinLock::new(ObserverTable::new()),
            num_observers: AtomicUsize::new(0),
        }
    }

    /// Registers an observer with the given event filter.
    ///
    /// A registered observer will get notified through its `on_events` method.
    /// Only filtered events will notify the observer.
    ///
    /// If the observer is already registered, the two filters will be merged with
    /// [`EventsFilter::merge`].
    pub(crate) fn register_observer(&self, observer: Weak<dyn Observer<E>>, filter: F) {
        let key: KeyableWeak<dyn Observer<E>> = observer.into();
        let mut table = self.observers.lock();
        let mut free_slot = None;
        for (i, slot) in table.inline.iter_mut().enumerate() {
            match slot {
                Some((existing, existing_filter)) if *existing == key => {
                    existing_filter.merge(filter);
                    return;
                }
                None if free_slot.is_none() => free_slot = Some(i),
                _ => {}
            }
        }
        if let Some(existing_filter) = table.overflow.get_mut(&key) {
            existing_filter.merge(filter);
            return;
        }
        if let Some(i) = free_slot {
            table.inline[i] = Some((key, filter));
        } else {
            table.overflow.insert(key, filter);
        }
        // This `Acquire` pairs with the `Release` in `notify_observers`.
        self.num_observers.fetch_add(1, Ordering::Acquire);
    }

    /// Unregisters an observer.
    ///
    /// If such an observer is found, then the registered observer will be
    /// removed from the subject and returned as the return value. Otherwise,
    /// a `None` will be returned.
    pub(crate) fn unregister_observer(
        &self,
        observer: &Weak<dyn Observer<E>>,
    ) -> Option<Weak<dyn Observer<E>>> {
        let key: KeyableWeak<dyn Observer<E>> = observer.clone().into();
        let mut table = self.observers.lock();
        for slot in table.inline.iter_mut() {
            if let Some((existing, _)) = slot
                && *existing == key
            {
                let (removed, _) = slot.take().unwrap();
                self.num_observers.fetch_sub(1, Ordering::Relaxed);
                return Some(removed.into());
            }
        }
        let removed = table
            .overflow
            .remove_entry(&key)
            .map(|(observer, _)| observer.into());
        if removed.is_some() {
            self.num_observers.fetch_sub(1, Ordering::Relaxed);
        }
        removed
    }

    /// Notifies events to all registered observers.
    ///
    /// It will remove the observers which have been freed.
    pub(crate) fn notify_observers(&self, events: &E) {
        // Fast path.
        //
        // Note: This must use `Release`, which pairs with `Acquire` in `register_observer`, to
        // ensure that even if this fast path is used, a concurrently registered observer will see
        // the event we want to notify.
        if self.num_observers.fetch_add(0, Ordering::Release) == 0 {
            return;
        }

        self.notify_observers_slow(events);
    }

    /// Notifies events to all registered observers when the caller is serialized
    /// with observer registration / state checks via a shared lock.
    #[inline(always)]
    pub(crate) fn notify_observers_serialized(&self, events: &E) {
        if self.num_observers.load(Ordering::Relaxed) == 0 {
            return;
        }

        self.notify_observers_slow(events);
    }

    #[cold]
    fn notify_observers_slow(&self, events: &E) {
        // Slow path: broadcast the new events to all observers.
        let mut num_freed = 0;
        let mut table = self.observers.lock();
        for slot in table.inline.iter_mut() {
            let mut drop_slot = false;
            if let Some((observer, filter)) = slot {
                if let Some(observer) = observer.upgrade() {
                    if filter.filter(events) {
                        observer.on_events(events);
                    }
                } else {
                    drop_slot = true;
                    num_freed += 1;
                }
            }
            if drop_slot {
                *slot = None;
            }
        }
        if !table.overflow.is_empty() {
            table.overflow.retain(|observer, filter| {
                if let Some(observer) = observer.upgrade() {
                    if filter.filter(events) {
                        observer.on_events(events);
                    }
                    true
                } else {
                    num_freed += 1;
                    false
                }
            });
        }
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

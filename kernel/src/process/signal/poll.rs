// SPDX-License-Identifier: MPL-2.0

use core::{
    sync::atomic::{AtomicIsize, Ordering},
    time::Duration,
};

use ostd::{
    sync::{Waiter, Waker},
    task::Task,
};

use crate::{
    events::{IoEvents, Observer, SyncSubject},
    prelude::*,
    process::posix_thread::AsThreadLocal,
    time::wait::TimeoutExt,
};

/// A pollee represents any I/O object (e.g., a file or socket) that can be polled.
///
/// `Pollee` provides a standard mechanism to allow
/// 1. An I/O object to maintain its I/O readiness; and
/// 2. An interested part to poll the object's I/O readiness.
///
/// To use the pollee correctly, you must follow the rules below carefully:
///  * [`Pollee::notify`] needs to be called whenever a new event arrives.
///  * [`Pollee::invalidate`] needs to be called whenever an old event disappears and no new event
///    arrives.
///
/// Then, [`Pollee::poll_with`] can allow you to register a [`Poller`] to wait for certain events,
/// or register a [`PollAdaptor`] to be notified when certain events occur.
#[derive(Clone)]
pub struct Pollee {
    inner: Arc<PolleeInner>,
}

const INV_STATE: isize = -1;

struct PolleeInner {
    /// A subject which is monitored with pollers.
    subject: SyncSubject<IoEvents, IoEvents>,
    /// A state that describes how events are cached in the pollee.
    ///
    /// The meaning of this field depends on its value:
    ///
    /// * A non-negative value represents cached events. The events are guaranteed to be
    ///   up-to-date, i.e., no one has called [`Pollee::notify`] or [`Pollee::invalidate`] since we
    ///   started checking the events.
    ///
    /// * A value of [`INV_STATE`] means no cached events. We may have previously cached some
    ///   events, but they are no longer valid due to calls of [`Pollee::notify`] or
    ///   [`Pollee::invalidate`].
    ///
    /// * A negative value other than [`INV_STATE`] represents a [`Task`] that is currently
    ///   checking events. When the task has finished checking and the state is neither invalidated
    ///   nor overwritten by another task checking events, the state can be used to cache the
    ///   checked events.
    state: AtomicIsize,
}

impl Default for Pollee {
    fn default() -> Self {
        Self::new()
    }
}

impl Pollee {
    /// Creates a new pollee.
    pub fn new() -> Self {
        let inner = PolleeInner {
            subject: SyncSubject::new(),
            state: AtomicIsize::new(INV_STATE),
        };
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Returns the current events filtered by the given event mask.
    ///
    /// If a poller is provided, the poller will start monitoring the pollee and receive event
    /// notification when the pollee receives interesting events.
    ///
    /// This operation is _atomic_ in the sense that if there are interesting events, either the
    /// events are returned or the poller is notified.
    ///
    /// The above statement about atomicity is true even if `check` contains race conditions (and
    /// in fact it always will, because even if it holds a lock, the lock will be released when
    /// `check` returns).
    pub fn poll_with<F>(
        &self,
        mask: IoEvents,
        poller: Option<&mut PollHandle>,
        check: F,
    ) -> IoEvents
    where
        F: FnOnce() -> IoEvents,
    {
        let mask = mask | IoEvents::ALWAYS_POLL;

        // Register the provided poller.
        if let Some(poller) = poller {
            self.register_poller(poller, mask);
        }

        // Return the cached events, if any.
        let events = self.inner.state.load(Ordering::Acquire);
        if events >= 0 {
            return IoEvents::from_bits_truncate(events as _) & mask;
        }

        // If we know some task is checking the events, let it finish.
        if events != INV_STATE {
            return check() & mask;
        }

        // We will store `task_ptr` in `state` to indicate that we're checking the events. But we
        // need to make sure it's a negative value.
        const {
            use ostd::mm::KERNEL_VADDR_RANGE;
            assert!((KERNEL_VADDR_RANGE.start as isize) < 0);
        }
        let task_ptr = Task::current().unwrap().as_ref() as *const _ as isize;

        // Store `task_ptr` in `state` to indicate we're checking the events.
        //
        // Note that:
        // * If there are race conditions, `state` may contain something other than `INV_STATE` (as
        //   checked above), but that's okay.
        // * Given the first point, we only need to do a store here. However, we need the `Acquire`
        //   order, which forces us to do a `swap` operation. We ignore the returned value to allow
        //   the compiler to produce better assembly code.
        let _ = self.inner.state.swap(task_ptr, Ordering::Acquire);

        // Check events after the registration to prevent race conditions.
        let new_events = check();

        // If this `compare_exchange_weak` succeeds, we can guarantee that we are the only task
        // trying to cache the checked events, and that the events are not invalidated in the
        // middle, so we can cache them with confidence.
        //
        // Otherwise, we cache nothing, but returning the obsolete events is still okay.
        let _ = self.inner.state.compare_exchange_weak(
            task_ptr,
            new_events.bits() as _,
            Ordering::Release,
            Ordering::Relaxed,
        );

        // Return the events filtered by the mask.
        new_events & mask
    }

    /// Registers a poller to listen notification for new events.
    ///
    /// The functionality of this method is a subset of calling [`Self::poll_with`] and providing
    /// the same poller. Unlike [`Self::poll_with`], this method performs poller registration
    /// without checking (and perhaps caching) the current events.
    pub fn register_poller(&self, poller: &mut PollHandle, mask: IoEvents) {
        // One handle may register on the same pollee more than once: `poll(2)`
        // accepts duplicate entries for one descriptor, and the entries may
        // carry different masks (OpenSSH polls a connection with `POLLIN` and
        // then with an empty mask that only asks for `ERR`/`HUP`). The subject
        // keeps a single filter per observer, so an unmerged second
        // registration would replace the first one and silently drop the
        // wakeups the earlier mask asked for. Merge the masks of all
        // registrations of this handle on this pollee instead.
        let weak_inner = Arc::downgrade(&self.inner);
        let merged_mask = if let Some((pollee, registered_mask)) = &mut poller.primary {
            if Weak::ptr_eq(pollee, &weak_inner) {
                *registered_mask |= mask;
                *registered_mask
            } else {
                match poller
                    .extra_pollees
                    .iter_mut()
                    .find(|(pollee, _)| Weak::ptr_eq(pollee, &weak_inner))
                {
                    Some((_, registered_mask)) => {
                        *registered_mask |= mask;
                        *registered_mask
                    }
                    None => {
                        poller.extra_pollees.push((weak_inner, mask));
                        mask
                    }
                }
            }
        } else {
            poller.primary = Some((weak_inner, mask));
            mask
        };

        self.inner
            .subject
            .register_observer(poller.observer.clone(), merged_mask);
    }

    /// Returns whether any pollers/observers are currently registered on this pollee.
    #[inline]
    pub fn has_observers(&self) -> bool {
        self.inner.subject.has_observers()
    }

    /// Notifies pollers of some events.
    ///
    /// This method invalidates the (internal) cached events and wakes up all registered pollers
    /// that are interested in the events.
    ///
    /// This method should be called whenever new events arrive. The events can be spurious. This
    /// way, the caller can avoid expensive calculations and simply add all possible ones.
    pub fn notify(&self, events: IoEvents) {
        self.invalidate();

        self.inner.subject.notify_observers(&events);
    }

    /// Notifies pollers of synchronous-IPC events (e.g. pipe or `AF_UNIX` peer handoff).
    pub fn notify_sync(&self, events: IoEvents) {
        self.invalidate();

        self.inner.subject.notify_observers_sync(&events);
    }

    /// Invalidates the (internal) cached events.
    ///
    /// This method should be called whenever old events disappear but no new events arrive. The
    /// invalidation can be spurious, so the caller can avoid complex calculations and simply
    /// invalidate even if no events disappear.
    pub fn invalidate(&self) {
        // The memory order must be `Release`, so that the reader is guaranteed to see the changes
        // that trigger the invalidation.
        self.inner.state.store(INV_STATE, Ordering::Release);
    }
}

/// An opaque handle that can be used as an argument of the [`Pollable::poll`] method.
///
/// This type can represent an entity of [`PollAdaptor`] or [`Poller`], which is done via the
/// [`PollAdaptor::as_handle_mut`] and [`Poller::as_handle_mut`] methods.
///
/// When this handle is dropped or reset (via [`PollHandle::reset`]), the entity will no longer be
/// notified of the events from the pollee.
pub struct PollHandle {
    // The event observer.
    observer: Weak<dyn Observer<IoEvents>>,
    // Inline primary slot so single-FD waits and epoll entries avoid allocating
    // a heap `Vec`.
    primary: Option<(Weak<PolleeInner>, IoEvents)>,
    // Additional associated pollees and the event mask registered on each one.
    //
    // A handle may register on one pollee repeatedly with different masks (see
    // `Pollee::register_poller`), so the mask has to be remembered per pollee.
    extra_pollees: Vec<(Weak<PolleeInner>, IoEvents)>,
}

impl PollHandle {
    /// Constructs a new handle with the observer.
    ///
    /// Note: It is a *logic error* to construct the multiple handles with the same observer (where
    /// "same" means [`Weak::ptr_eq`]). If possible, consider using [`PollAdaptor::with_observer`]
    /// instead.
    pub fn new(observer: Weak<dyn Observer<IoEvents>>) -> Self {
        Self {
            observer,
            primary: None,
            extra_pollees: Vec::new(),
        }
    }

    /// Resets the handle.
    ///
    /// The observer will be unregistered and will no longer receive events.
    pub fn reset(&mut self) {
        let observer = &self.observer;

        if let Some((pollee, _)) = self.primary.take()
            && let Some(pollee) = pollee.upgrade()
        {
            pollee.subject.unregister_observer(observer);
        }

        for (pollee, _) in self.extra_pollees.drain(..) {
            if let Some(pollee) = pollee.upgrade() {
                pollee.subject.unregister_observer(observer);
            }
        }
    }

    fn clear_observer(&mut self) {
        self.observer = Weak::<()>::new();
    }
}

impl Drop for PollHandle {
    fn drop(&mut self) {
        self.reset();
    }
}

/// An adaptor to make an [`Observer`] usable for [`Pollable::poll`].
///
/// Normally, [`Pollable::poll`] accepts a [`Poller`] which is used to wait for events. By using
/// this adaptor, it is possible to use any [`Observer`] with [`Pollable::poll`]. The observer will
/// be notified whenever there are new events.
pub struct PollAdaptor<O> {
    // The event observer.
    observer: Arc<O>,
    // The inner with observer type erased.
    inner: PollHandle,
}

impl<O: Observer<IoEvents> + 'static> PollAdaptor<O> {
    /// Constructs a new adaptor with the specified observer.
    pub fn with_observer(observer: O) -> Self {
        let observer = Arc::new(observer);
        let inner = PollHandle::new(Arc::downgrade(&observer) as _);

        Self { observer, inner }
    }
}

impl<O> PollAdaptor<O> {
    /// Gets a reference to the observer.
    #[expect(dead_code, reason = "Keep this `Arc` to avoid dropping the observer")]
    pub fn observer(&self) -> &Arc<O> {
        &self.observer
    }

    /// Returns a mutable reference of [`PollHandle`].
    pub fn as_handle_mut(&mut self) -> &mut PollHandle {
        &mut self.inner
    }
}

/// A poller that can be used to wait for some events.
pub struct Poller {
    poller: PollHandle,
    waiter: Option<Waiter>,
    timeout: TimeoutExt<'static>,
}

impl Poller {
    /// Constructs a new poller to wait for interesting events.
    ///
    /// If `timeout` is specified, [`Self::wait`] will fail with [`ETIME`] after the specified
    /// timeout is expired.
    ///
    /// [`ETIME`]: crate::error::Errno::ETIME
    pub fn new(timeout: Option<&Duration>) -> Self {
        Self::new_with_timeout(TimeoutExt::from(timeout))
    }

    /// Constructs a poller with an explicit timeout clock and deadline.
    pub(crate) fn new_with_timeout(mut timeout: TimeoutExt<'static>) -> Self {
        let waiter = Task::current()
            .and_then(|task| task.as_thread_local()?.take_reusable_waiter())
            .unwrap_or_else(|| Waiter::new_pair().0);
        let weak_observer = waiter.downgrade_waker() as Weak<dyn Observer<IoEvents>>;
        timeout.freeze();

        Self {
            poller: PollHandle::new(weak_observer),
            waiter: Some(waiter),
            timeout,
        }
    }

    /// Returns a mutable reference of [`PollHandle`].
    pub fn as_handle_mut(&mut self) -> &mut PollHandle {
        &mut self.poller
    }

    /// Waits until some interesting events happen since the last wait.
    ///
    /// This method will fail with [`EINTR`] if interrupted by signals or [`ETIME`] on timeout.
    ///
    /// [`EINTR`]: crate::error::Errno::EINTR
    /// [`ETIME`]: crate::error::Errno::ETIME
    pub fn wait(&self) -> Result<()> {
        self.waiter
            .as_ref()
            .expect("poller waiter is present until drop")
            .pause_timeout(&self.timeout)
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        self.poller.reset();
        self.poller.clear_observer();
        if let Some(waiter) = self.waiter.take() {
            if let Some(task) = Task::current()
                && let Some(thread_local) = task.as_thread_local()
            {
                thread_local.recycle_waiter(waiter);
            }
        }
    }
}

impl Observer<IoEvents> for Waker {
    fn on_events(&self, _events: &IoEvents) {
        self.wake_up();
    }

    fn on_events_sync(&self, _events: &IoEvents) {
        self.wake_up_sync();
    }
}

/// The `Pollable` trait allows for waiting for events and performing event-based operations.
///
/// Implementors are required to provide a method, [`Pollable::poll`], which is usually implemented
/// by simply calling [`Pollable::poll`] on the internal [`Pollee`]. This trait provides another
/// method, [`Pollable::wait_events`], to allow waiting for events and performing operations
/// according to the events.
///
/// This trait is added instead of creating a new method in [`Pollee`] because sometimes we do not
/// have access to the internal [`Pollee`], but there is a method that provides the same semantics
/// as [`Pollable::poll`] and we need to perform event-based operations using that method.
pub trait Pollable {
    /// Returns the interesting events now and monitors their occurrence in the future if the
    /// poller is provided.
    ///
    /// This method has the same semantics as [`Pollee::poll_with`].
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents;

    /// Waits for events and performs event-based operations.
    ///
    /// If a call to `try_op()` succeeds or fails with an error code other than `EAGAIN`, the
    /// method will return whatever the call to `try_op()` returns. Otherwise, the method will wait
    /// for some interesting events specified in `mask` to happen and try again.
    ///
    /// This method will fail with `ETIME` if the timeout is specified and the event does not occur
    /// before the timeout expires.
    ///
    /// The user must ensure that a call to `try_op()` does not fail with `EAGAIN` when the
    /// interesting events occur. However, it is allowed to have spurious `EAGAIN` failures due to
    /// race options where the events are consumed by another thread.
    #[track_caller]
    fn wait_events<F, R>(
        &self,
        mask: IoEvents,
        timeout: Option<&Duration>,
        mut try_op: F,
    ) -> Result<R>
    where
        Self: Sized,
        F: FnMut() -> Result<R>,
    {
        // Fast path: Return immediately if the operation gives a result.
        match try_op() {
            Err(err) if err.error() == Errno::EAGAIN => (),
            result => return result,
        }

        // Fast path: Return immediately if the timeout is zero.
        if timeout.is_some_and(|duration| duration.is_zero()) {
            return_errno_with_message!(Errno::ETIME, "the timeout expired");
        }

        // Create the poller and register to wait for the events.
        let mut poller = Poller::new(timeout);
        if self.poll(mask, Some(poller.as_handle_mut())).is_empty() {
            poller.wait()?;
        }

        loop {
            // Try again after the event happens.
            match try_op() {
                Err(err) if err.error() == Errno::EAGAIN => (),
                result => return result,
            };

            // Wait until the next event happens.
            poller.wait()?;
        }
    }
}

#[cfg(ktest)]
mod test {
    use core::sync::atomic::{AtomicBool, AtomicU32};

    use ostd::{prelude::*, task::TaskOptions};

    use super::*;

    #[ktest]
    fn one_poller_wakes_from_one_of_three_pollees() {
        let pollees = [Pollee::new(), Pollee::new(), Pollee::new()];
        let middle_is_ready = Arc::new(AtomicBool::new(false));
        let mut poller = Poller::new(None);

        for (index, pollee) in pollees.iter().enumerate() {
            let events = pollee.poll_with(IoEvents::IN, Some(poller.as_handle_mut()), || {
                if index == 1 && middle_is_ready.load(Ordering::Acquire) {
                    IoEvents::IN
                } else {
                    IoEvents::empty()
                }
            });
            assert!(events.is_empty());
        }

        let middle_pollee = pollees[1].clone();
        let middle_is_ready_cloned = middle_is_ready.clone();
        TaskOptions::new(move || {
            Task::yield_now();
            middle_is_ready_cloned.store(true, Ordering::Release);
            middle_pollee.notify(IoEvents::IN);
        })
        .data(())
        .spawn()
        .unwrap();

        poller.wait().unwrap();

        for (index, pollee) in pollees.iter().enumerate() {
            let events = pollee.poll_with(IoEvents::IN, None, || {
                if index == 1 && middle_is_ready.load(Ordering::Acquire) {
                    IoEvents::IN
                } else {
                    IoEvents::empty()
                }
            });
            assert_eq!(
                events,
                if index == 1 {
                    IoEvents::IN
                } else {
                    IoEvents::empty()
                }
            );
        }
    }

    #[ktest]
    fn duplicate_registration_keeps_the_earlier_mask() {
        // `poll(2)` allows the same descriptor to appear more than once with
        // different masks. Registering the second entry must not replace the
        // first entry's interest in `IN`, or the waiter never wakes for data.
        // Recording the delivery through an observer keeps the check
        // deterministic: no task has to be scheduled for the assertion.
        struct RecordingObserver {
            events: Arc<AtomicU32>,
        }

        impl Observer<IoEvents> for RecordingObserver {
            fn on_events(&self, events: &IoEvents) {
                self.events.fetch_or(events.bits(), Ordering::Relaxed);
            }
        }

        let pollee = Pollee::new();
        let delivered = Arc::new(AtomicU32::new(0));
        let mut observer = PollAdaptor::with_observer(RecordingObserver {
            events: delivered.clone(),
        });

        let events = pollee.poll_with(IoEvents::IN, Some(observer.as_handle_mut()), || {
            IoEvents::empty()
        });
        assert!(events.is_empty());
        let events = pollee.poll_with(IoEvents::empty(), Some(observer.as_handle_mut()), || {
            IoEvents::empty()
        });
        assert!(events.is_empty());

        pollee.notify(IoEvents::IN);

        assert!(
            IoEvents::from_bits_truncate(delivered.load(Ordering::Relaxed)).contains(IoEvents::IN),
            "the second registration dropped the interest in IN"
        );
    }

    #[ktest]
    fn notify_before() {
        let pollee = Pollee::new();

        pollee.notify(IoEvents::OUT);

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || IoEvents::IN),
            // This is allowed, as we invoke the checking closure.
            IoEvents::IN
        );

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || IoEvents::OUT),
            // This is allowed, as the cached state is still valid.
            IoEvents::IN
        );
    }

    #[ktest]
    fn notify_middle() {
        let pollee = Pollee::new();

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || {
                pollee.notify(IoEvents::OUT);
                IoEvents::IN
            }),
            // This is allowed, as we invoke the checking closure.
            IoEvents::IN
        );

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || IoEvents::OUT),
            // This is allowed, as we invoke the checking closure.
            //
            // Reusing the cached state is NOT allowed as we've been notified above.
            IoEvents::OUT
        );
    }

    #[ktest]
    fn notify_after() {
        let pollee = Pollee::new();

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || IoEvents::IN),
            // This is allowed, as we invoke the checking closure.
            IoEvents::IN
        );

        pollee.notify(IoEvents::OUT);

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || IoEvents::OUT),
            // This is allowed, as we invoke the checking closure.
            //
            // Reusing the cached state is NOT allowed as we've been notified above.
            IoEvents::OUT
        );
    }

    #[ktest]
    fn nested_notify_before() {
        let pollee = Pollee::new();

        pollee.notify(IoEvents::OUT);

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || {
                assert_eq!(
                    pollee.poll_with(IoEvents::all(), None, || IoEvents::OUT),
                    // This is allowed, as we invoke the checking closure.
                    IoEvents::OUT
                );
                IoEvents::IN
            }),
            // This is allowed, as we invoke the checking closure.
            IoEvents::IN
        );

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || IoEvents::OUT),
            // This is allowed, as the cached state is still valid.
            IoEvents::IN
        );
    }

    #[ktest]
    fn nested_notify_between() {
        let pollee = Pollee::new();

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || {
                pollee.notify(IoEvents::OUT);
                assert_eq!(
                    pollee.poll_with(IoEvents::all(), None, || IoEvents::OUT),
                    // This is allowed, as we invoke the checking closure.
                    IoEvents::OUT
                );
                IoEvents::IN
            }),
            // This is allowed, as we invoke the checking closure.
            IoEvents::IN
        );

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || IoEvents::OUT),
            // This is allowed, as we invoke the checking closure.
            //
            // Reusing the cached state is NOT allowed as we've been notified above.
            IoEvents::OUT
        );
    }

    #[ktest]
    fn nested_notify_inside() {
        let pollee = Pollee::new();

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || {
                assert_eq!(
                    pollee.poll_with(IoEvents::all(), None, || {
                        pollee.notify(IoEvents::OUT);
                        IoEvents::OUT
                    }),
                    // This is allowed, as we invoke the checking closure.
                    IoEvents::OUT
                );
                IoEvents::IN
            }),
            // This is allowed, as we invoke the checking closure.
            IoEvents::IN
        );

        assert_eq!(
            pollee.poll_with(IoEvents::all(), None, || IoEvents::OUT),
            // This is allowed, as we invoke the checking closure.
            //
            // Reusing the cached state is NOT allowed as we've been notified above.
            IoEvents::OUT,
        );
    }
}

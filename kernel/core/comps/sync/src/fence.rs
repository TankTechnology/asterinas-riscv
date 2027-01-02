// SPDX-License-Identifier: MPL-2.0

//! Asynchronous DMA fences, monotonic timelines, and cross-timeline merge arrays.

use alloc::{borrow::Cow, boxed::Box, sync::Arc, vec, vec::Vec};
use core::{
    fmt,
    sync::atomic::{AtomicI32, AtomicU8, AtomicU64, AtomicUsize, Ordering},
};

use ostd::sync::{Mutex, WaitQueue};

const STATE_UNSIGNALLED: u8 = 0;
const STATE_SIGNALLED: u8 = 1;
const STATE_ERROR: u8 = 2;

static NEXT_FENCE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_CONTEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Allocates a globally unique synchronization timeline context ID.
pub fn alloc_fence_context() -> u64 {
    NEXT_CONTEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Lifecycle state of a [`DmaFence`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceState {
    /// The asynchronous hardware/software operation is still in flight.
    Unsignalled,
    /// Completed successfully.
    Signalled,
    /// Completed with a negative Linux errno status.
    Error(i32),
}

/// Snapshot metadata for a single leaf fence (used by `SYNC_IOC_FILE_INFO` and fdinfo).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FenceInfoSnapshot {
    pub driver_name: &'static str,
    pub timeline_name: Cow<'static, str>,
    pub context: u64,
    pub seqno: u64,
    /// `0` = unsignalled, `1` = signalled, `< 0` = negative errno.
    pub status: i32,
    pub timestamp_ns: u64,
}

type FenceCallback = Box<dyn FnOnce(i32) + Send>;

struct FenceInner {
    status: i32,
    timestamp_ns: u64,
    callbacks: Vec<FenceCallback>,
}

/// A hardware-agnostic one-shot asynchronous completion fence.
///
/// Once transitioned from `Unsignalled` to `Signalled` or `Error`, the state
/// is immutable. Callbacks registered via [`DmaFence::add_callback`] are always
/// invoked outside the internal lock to prevent lock-inversion deadlocks when
/// chaining cross-driver fences or notifying pollers.
pub struct DmaFence {
    id: u64,
    context: u64,
    seqno: u64,
    driver_name: &'static str,
    timeline_name: Cow<'static, str>,
    state: AtomicU8,
    inner: Mutex<FenceInner>,
    wait_queue: WaitQueue,
    /// Non-empty only for composite fences created by [`DmaFence::merge_many`].
    children: Vec<Arc<DmaFence>>,
}

impl fmt::Debug for DmaFence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaFence")
            .field("id", &self.id)
            .field("driver", &self.driver_name)
            .field("timeline", &self.timeline_name)
            .field("context", &self.context)
            .field("seqno", &self.seqno)
            .field("signalled", &self.is_signalled())
            .field("children", &self.children.len())
            .finish()
    }
}

impl DmaFence {
    /// Creates an unsignalled fence on `(context, seqno)`.
    pub fn new(
        context: u64,
        seqno: u64,
        driver_name: &'static str,
        timeline_name: impl Into<Cow<'static, str>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_FENCE_ID.fetch_add(1, Ordering::Relaxed),
            context,
            seqno,
            driver_name,
            timeline_name: timeline_name.into(),
            state: AtomicU8::new(STATE_UNSIGNALLED),
            inner: Mutex::new(FenceInner {
                status: 0,
                timestamp_ns: 0,
                callbacks: Vec::new(),
            }),
            wait_queue: WaitQueue::new(),
            children: Vec::new(),
        })
    }

    /// Creates a fence that is already signalled with status `1`.
    pub fn new_signalled(
        driver_name: &'static str,
        timeline_name: impl Into<Cow<'static, str>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_FENCE_ID.fetch_add(1, Ordering::Relaxed),
            context: 0,
            seqno: 0,
            driver_name,
            timeline_name: timeline_name.into(),
            state: AtomicU8::new(STATE_SIGNALLED),
            inner: Mutex::new(FenceInner {
                status: 1,
                timestamp_ns: 0,
                callbacks: Vec::new(),
            }),
            wait_queue: WaitQueue::new(),
            children: Vec::new(),
        })
    }

    /// Unique kernel-wide fence identifier.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Monotonic timeline context identifier (`0` for standalone/merged fences).
    pub fn context(&self) -> u64 {
        self.context
    }

    /// Monotonic sequence number within [`Self::context`].
    pub fn seqno(&self) -> u64 {
        self.seqno
    }

    /// Exporter driver name (for `SYNC_IOC_FILE_INFO` / diagnostics).
    pub fn driver_name(&self) -> &'static str {
        self.driver_name
    }

    /// Timeline name (for `SYNC_IOC_FILE_INFO` / diagnostics).
    pub fn timeline_name(&self) -> &str {
        &self.timeline_name
    }

    /// Lock-free check for whether this fence has completed (success or error).
    pub fn is_signalled(&self) -> bool {
        self.state.load(Ordering::Acquire) != STATE_UNSIGNALLED
    }

    /// Returns `0` while unsignalled, `1` on success, or a negative errno on error.
    pub fn status(&self) -> i32 {
        match self.state.load(Ordering::Acquire) {
            STATE_UNSIGNALLED => 0,
            STATE_SIGNALLED => 1,
            _ => self.inner.lock().status,
        }
    }

    /// Returns the detailed [`FenceState`].
    pub fn state(&self) -> FenceState {
        match self.state.load(Ordering::Acquire) {
            STATE_UNSIGNALLED => FenceState::Unsignalled,
            STATE_SIGNALLED => FenceState::Signalled,
            _ => FenceState::Error(self.inner.lock().status),
        }
    }

    /// Monotonic timestamp (nanoseconds) recorded at signal time, if provided.
    pub fn timestamp_ns(&self) -> u64 {
        self.inner.lock().timestamp_ns
    }

    /// Signals successful completion (`status = 1`).
    ///
    /// Returns `true` if this call performed the transition, or `false` if the
    /// fence was already signalled.
    pub fn signal(&self) -> bool {
        self.signal_inner(1, 0)
    }

    /// Signals successful completion with a monotonic timestamp in nanoseconds.
    pub fn signal_at(&self, timestamp_ns: u64) -> bool {
        self.signal_inner(1, timestamp_ns)
    }

    /// Signals completion with an error status (negative errno; positive values
    /// are negated automatically, and `0` is treated as `-5` (`-EIO`)).
    pub fn signal_error(&self, errno: i32, timestamp_ns: u64) -> bool {
        let neg = if errno < 0 {
            errno
        } else if errno > 0 {
            -errno
        } else {
            -5
        };
        self.signal_inner(neg, timestamp_ns)
    }

    fn signal_inner(&self, status: i32, timestamp_ns: u64) -> bool {
        if self.state.load(Ordering::Acquire) != STATE_UNSIGNALLED {
            return false;
        }
        let callbacks = {
            let mut inner = self.inner.lock();
            if self.state.load(Ordering::Relaxed) != STATE_UNSIGNALLED {
                return false;
            }
            inner.status = status;
            inner.timestamp_ns = timestamp_ns;
            let new_state = if status < 0 {
                STATE_ERROR
            } else {
                STATE_SIGNALLED
            };
            self.state.store(new_state, Ordering::Release);
            core::mem::take(&mut inner.callbacks)
        };
        self.wait_queue.wake_all();
        for cb in callbacks {
            cb(status);
        }
        true
    }

    /// Registers a one-shot callback invoked when the fence signals.
    ///
    /// If the fence is already signalled, `cb` is invoked immediately on the
    /// caller's thread outside the fence lock.
    pub fn add_callback(&self, cb: impl FnOnce(i32) + Send + 'static) {
        self.add_boxed_callback(Box::new(cb));
    }

    /// Registers a boxed one-shot callback invoked when the fence signals.
    pub fn add_boxed_callback(&self, cb: FenceCallback) {
        if self.is_signalled() {
            cb(self.status());
            return;
        }
        let mut maybe_cb = Some(cb);
        let immediate_status = {
            let mut inner = self.inner.lock();
            if self.state.load(Ordering::Acquire) != STATE_UNSIGNALLED {
                Some(inner.status)
            } else {
                if let Some(cb) = maybe_cb.take() {
                    inner.callbacks.push(cb);
                }
                None
            }
        };
        if let (Some(status), Some(cb)) = (immediate_status, maybe_cb) {
            cb(status);
        }
    }

    /// Blocks the current task until this fence signals and returns its status.
    pub fn wait(&self) -> i32 {
        self.wait_queue.wait_until(|| {
            if self.is_signalled() {
                Some(self.status())
            } else {
                None
            }
        })
    }

    /// Collects snapshots of all leaf fences represented by this fence.
    pub fn leaf_snapshots(&self) -> Vec<FenceInfoSnapshot> {
        if self.children.is_empty() {
            return vec![FenceInfoSnapshot {
                driver_name: self.driver_name,
                timeline_name: self.timeline_name.clone(),
                context: self.context,
                seqno: self.seqno,
                status: self.status(),
                timestamp_ns: self.timestamp_ns(),
            }];
        }
        let mut out = Vec::with_capacity(self.children.len());
        for child in &self.children {
            out.extend(child.leaf_snapshots());
        }
        out
    }

    /// Merges two fences from the same or different hardware timelines.
    ///
    /// - Fences sharing a non-zero timeline `context` are collapsed to the
    ///   higher `seqno`.
    /// - Already-signalled error-free fences are dropped.
    /// - Cross-timeline unsignalled fences produce a composite fence that
    ///   signals once all constituent fences have signalled (propagating the
    ///   first negative error, if any).
    pub fn merge(a: &Arc<Self>, b: &Arc<Self>) -> Arc<Self> {
        Self::merge_many([Arc::clone(a), Arc::clone(b)])
    }

    /// Merges an arbitrary collection of fences into one composite fence.
    pub fn merge_many(fences: impl IntoIterator<Item = Arc<Self>>) -> Arc<Self> {
        let mut leaves: Vec<Arc<Self>> = Vec::new();
        for fence in fences {
            collect_leaves(&fence, &mut leaves);
        }

        // Deduplicate by non-zero timeline context, keeping the highest seqno,
        // while preserving any leaf that already failed with an error.
        let mut active: Vec<Arc<Self>> = Vec::new();
        let mut first_error: Option<Arc<Self>> = None;

        for leaf in leaves {
            let status = leaf.status();
            if status < 0 {
                if first_error.is_none() {
                    first_error = Some(leaf);
                }
                continue;
            }
            if status > 0 {
                // Already signalled without error — satisfied.
                continue;
            }
            if leaf.context != 0
                && let Some(existing) = active.iter_mut().find(|f| f.context == leaf.context)
            {
                if leaf.seqno > existing.seqno {
                    *existing = leaf;
                }
                continue;
            }
            active.push(leaf);
        }

        if active.is_empty() {
            return first_error.unwrap_or_else(|| Self::new_signalled("aster-sync", "merged"));
        }

        if active.len() == 1 && first_error.is_none() {
            return active.pop().unwrap();
        }

        let mut all_children = active;
        if let Some(err_fence) = first_error {
            all_children.push(err_fence);
        }

        let composite = Arc::new(Self {
            id: NEXT_FENCE_ID.fetch_add(1, Ordering::Relaxed),
            context: 0,
            seqno: 0,
            driver_name: "aster-sync",
            timeline_name: Cow::Borrowed("merged"),
            state: AtomicU8::new(STATE_UNSIGNALLED),
            inner: Mutex::new(FenceInner {
                status: 0,
                timestamp_ns: 0,
                callbacks: Vec::new(),
            }),
            wait_queue: WaitQueue::new(),
            children: all_children.clone(),
        });

        let remaining = Arc::new(AtomicUsize::new(all_children.len()));
        let recorded_err = Arc::new(AtomicI32::new(0));

        for child in all_children {
            let composite_ref = Arc::clone(&composite);
            let remaining_ref = Arc::clone(&remaining);
            let err_ref = Arc::clone(&recorded_err);
            child.add_boxed_callback(Box::new(move |child_status| {
                if child_status < 0 {
                    let _ = err_ref.compare_exchange(
                        0,
                        child_status,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                }
                if remaining_ref.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let final_err = err_ref.load(Ordering::Acquire);
                    if final_err < 0 {
                        composite_ref.signal_error(final_err, 0);
                    } else {
                        composite_ref.signal();
                    }
                }
            }));
        }

        composite
    }
}

fn collect_leaves(fence: &Arc<DmaFence>, out: &mut Vec<Arc<DmaFence>>) {
    if fence.children.is_empty() {
        out.push(Arc::clone(fence));
    } else {
        for child in &fence.children {
            collect_leaves(child, out);
        }
    }
}

/// Monotonic timeline issuing ordered [`DmaFence`] points for one hardware
/// queue or software sync context.
pub struct FenceTimeline {
    context: u64,
    driver_name: &'static str,
    name: Cow<'static, str>,
    current_seqno: AtomicU64,
    next_seqno: AtomicU64,
    pending: Mutex<Vec<Arc<DmaFence>>>,
}

impl fmt::Debug for FenceTimeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FenceTimeline")
            .field("context", &self.context)
            .field("driver", &self.driver_name)
            .field("name", &self.name)
            .field("current_seqno", &self.current_seqno.load(Ordering::Relaxed))
            .field("next_seqno", &self.next_seqno.load(Ordering::Relaxed))
            .finish()
    }
}

impl FenceTimeline {
    /// Creates a new timeline with a globally unique context ID.
    pub fn new(driver_name: &'static str, name: impl Into<Cow<'static, str>>) -> Self {
        Self {
            context: alloc_fence_context(),
            driver_name,
            name: name.into(),
            current_seqno: AtomicU64::new(0),
            next_seqno: AtomicU64::new(1),
            pending: Mutex::new(Vec::new()),
        }
    }

    /// Globally unique context identifier of this timeline.
    pub fn context(&self) -> u64 {
        self.context
    }

    /// Current signalled sequence number.
    pub fn current_seqno(&self) -> u64 {
        self.current_seqno.load(Ordering::Acquire)
    }

    /// Allocates the next sequence number and returns `(seqno, fence)`.
    pub fn alloc_fence(&self) -> (u64, Arc<DmaFence>) {
        let seqno = self.next_seqno.fetch_add(1, Ordering::Relaxed);
        let fence = DmaFence::new(self.context, seqno, self.driver_name, self.name.clone());
        let mut pending = self.pending.lock();
        if self.current_seqno.load(Ordering::Acquire) >= seqno {
            drop(pending);
            fence.signal();
        } else {
            pending.push(Arc::clone(&fence));
        }
        (seqno, fence)
    }

    /// Creates an already-signalled fence tagged with this timeline's metadata.
    pub fn signalled_fence(&self) -> Arc<DmaFence> {
        DmaFence::new_signalled(self.driver_name, self.name.clone())
    }

    /// Advances the timeline by 1 and signals all pending fences with
    /// `seqno <= new_seqno`. Returns the new sequence number.
    pub fn advance(&self) -> u64 {
        self.advance_at(0)
    }

    /// Advances the timeline by 1 with an explicit timestamp in nanoseconds.
    pub fn advance_at(&self, timestamp_ns: u64) -> u64 {
        let new_seqno = self.current_seqno.fetch_add(1, Ordering::AcqRel) + 1;
        self.signal_up_to(new_seqno, timestamp_ns);
        new_seqno
    }

    /// Advances the timeline to at least `target_seqno` and signals all
    /// pending fences up to `target_seqno`.
    pub fn advance_to(&self, target_seqno: u64, timestamp_ns: u64) -> u64 {
        let mut cur = self.current_seqno.load(Ordering::Acquire);
        loop {
            if cur >= target_seqno {
                break;
            }
            match self.current_seqno.compare_exchange_weak(
                cur,
                target_seqno,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    cur = target_seqno;
                    break;
                }
                Err(actual) => cur = actual,
            }
        }
        self.signal_up_to(cur, timestamp_ns);
        cur
    }

    fn signal_up_to(&self, seqno: u64, timestamp_ns: u64) {
        let ready: Vec<Arc<DmaFence>> = {
            let mut pending = self.pending.lock();
            let mut ready = Vec::new();
            let mut keep = Vec::with_capacity(pending.len());
            for fence in pending.drain(..) {
                if fence.seqno <= seqno {
                    ready.push(fence);
                } else {
                    keep.push(fence);
                }
            }
            *pending = keep;
            ready
        };
        for fence in ready {
            fence.signal_at(timestamp_ns);
        }
    }
}

#[cfg(ktest)]
mod tests {
    use core::sync::atomic::AtomicBool;

    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn fence_signal_invokes_callbacks_once() {
        let fence = DmaFence::new(alloc_fence_context(), 1, "unit", "q0");
        assert!(!fence.is_signalled());
        assert_eq!(fence.status(), 0);

        let fired = Arc::new(AtomicUsize::new(0));
        let fired_cb = Arc::clone(&fired);
        fence.add_boxed_callback(Box::new(move |status| {
            assert_eq!(status, 1);
            fired_cb.fetch_add(1, Ordering::SeqCst);
        }));

        assert!(fence.signal_at(12345));
        assert!(!fence.signal());
        assert!(fence.is_signalled());
        assert_eq!(fence.status(), 1);
        assert_eq!(fence.timestamp_ns(), 12345);
        assert_eq!(fired.load(Ordering::SeqCst), 1);

        // Registering after signal runs immediately.
        let late = Arc::new(AtomicBool::new(false));
        let late_cb = Arc::clone(&late);
        fence.add_boxed_callback(Box::new(move |status| {
            assert_eq!(status, 1);
            late_cb.store(true, Ordering::SeqCst);
        }));
        assert!(late.load(Ordering::SeqCst));
    }

    #[ktest]
    fn timeline_orders_and_deduplicates_same_context_merge() {
        let tl = FenceTimeline::new("gpu", "gfx0");
        let (p1, f1) = tl.alloc_fence();
        let (p2, f2) = tl.alloc_fence();
        assert_eq!(p1, 1);
        assert_eq!(p2, 2);

        let merged = DmaFence::merge(&f1, &f2);
        assert_eq!(merged.context(), tl.context());
        assert_eq!(merged.seqno(), 2);
        assert!(!merged.is_signalled());

        assert_eq!(tl.advance(), 1);
        assert!(f1.is_signalled());
        assert!(!f2.is_signalled());
        assert!(!merged.is_signalled());

        assert_eq!(tl.advance(), 2);
        assert!(f2.is_signalled());
        assert!(merged.is_signalled());
    }

    #[ktest]
    fn cross_timeline_merge_waits_for_all_and_propagates_error() {
        let tl_vpu = FenceTimeline::new("eswin-vdec", "vcmd0");
        let tl_npu = FenceTimeline::new("eswin-npu", "e31");
        let (_, f_vpu) = tl_vpu.alloc_fence();
        let (_, f_npu) = tl_npu.alloc_fence();

        let merged = DmaFence::merge(&f_vpu, &f_npu);
        assert!(!merged.is_signalled());
        assert_eq!(merged.leaf_snapshots().len(), 2);

        assert_eq!(tl_vpu.advance(), 1);
        assert!(f_vpu.is_signalled());
        assert!(!merged.is_signalled());

        assert!(f_npu.signal_error(-110, 999)); // -ETIMEDOUT
        assert!(merged.is_signalled());
        assert_eq!(merged.status(), -110);
    }
}

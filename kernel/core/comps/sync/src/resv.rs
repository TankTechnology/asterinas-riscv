// SPDX-License-Identifier: MPL-2.0

//! DMA buffer reservation object (`DmaResv`) tracking implicit/explicit
//! producer-consumer fences attached to a shared buffer.

use alloc::{sync::Arc, vec::Vec};

use ostd::sync::Mutex;

use crate::DmaFence;

/// How a fence uses the reserved buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaResvUsage {
    /// Exclusive producer writing to the buffer.
    Write,
    /// Shared consumer reading from the buffer.
    Read,
}

#[derive(Default)]
struct DmaResvInner {
    write_fence: Option<Arc<DmaFence>>,
    read_fences: Vec<Arc<DmaFence>>,
}

/// Synchronization reservation attached to a shared `DmaBuf`.
///
/// Tracks the latest exclusive writer fence and any active shared reader
/// fences, automatically pruning completed fences on updates.
pub struct DmaResv {
    inner: Mutex<DmaResvInner>,
}

impl Default for DmaResv {
    fn default() -> Self {
        Self::new()
    }
}

impl DmaResv {
    /// Creates an empty reservation with no pending fences.
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(DmaResvInner {
                write_fence: None,
                read_fences: Vec::new(),
            }),
        }
    }

    /// Attaches a fence to this buffer reservation.
    pub fn add_fence(&self, fence: Arc<DmaFence>, usage: DmaResvUsage) {
        if fence.is_signalled() && fence.status() >= 0 {
            return;
        }
        let mut inner = self.inner.lock();
        prune_inner(&mut inner);
        match usage {
            DmaResvUsage::Write => {
                inner.write_fence = Some(fence);
            }
            DmaResvUsage::Read => {
                if fence.context() != 0
                    && let Some(existing) = inner
                        .read_fences
                        .iter_mut()
                        .find(|f| f.context() == fence.context())
                {
                    if fence.seqno() > existing.seqno() {
                        *existing = fence;
                    }
                    return;
                }
                inner.read_fences.push(fence);
            }
        }
    }

    /// Returns `true` if any tracked fence is still unsignalled.
    ///
    /// When `include_reads` is `false`, only the exclusive writer fence is
    /// checked (sufficient for readers waiting on the producer). When `true`,
    /// both writer and reader fences are checked (required before a new writer
    /// mutates the buffer).
    pub fn has_unsignalled(&self, include_reads: bool) -> bool {
        let inner = self.inner.lock();
        if inner
            .write_fence
            .as_ref()
            .is_some_and(|f| !f.is_signalled())
        {
            return true;
        }
        if include_reads && inner.read_fences.iter().any(|f| !f.is_signalled()) {
            return true;
        }
        false
    }

    /// Snapshots the currently active fences into a single merged [`DmaFence`].
    pub fn snapshot_fence(&self, include_reads: bool) -> Arc<DmaFence> {
        let mut fences = Vec::new();
        {
            let mut inner = self.inner.lock();
            prune_inner(&mut inner);
            if let Some(ref wf) = inner.write_fence {
                fences.push(Arc::clone(wf));
            }
            if include_reads {
                for rf in &inner.read_fences {
                    fences.push(Arc::clone(rf));
                }
            }
        }
        if fences.is_empty() {
            DmaFence::new_signalled("aster-sync", "dma-resv")
        } else {
            DmaFence::merge_many(fences)
        }
    }

    /// Blocks until all relevant fences in this reservation have signalled.
    pub fn wait(&self, include_reads: bool) -> i32 {
        self.snapshot_fence(include_reads).wait()
    }
}

fn prune_inner(inner: &mut DmaResvInner) {
    if inner
        .write_fence
        .as_ref()
        .is_some_and(|f| f.is_signalled() && f.status() >= 0)
    {
        inner.write_fence = None;
    }
    inner
        .read_fences
        .retain(|f| !f.is_signalled() || f.status() < 0);
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;
    use crate::FenceTimeline;

    #[ktest]
    fn resv_tracks_write_and_read_fences_independently() {
        let resv = DmaResv::new();
        assert!(!resv.has_unsignalled(true));

        let tl_w = FenceTimeline::new("vpu", "decode");
        let tl_r = FenceTimeline::new("gpu", "sample");
        let (_, fw) = tl_w.alloc_fence();
        let (_, fr) = tl_r.alloc_fence();

        resv.add_fence(Arc::clone(&fw), DmaResvUsage::Write);
        resv.add_fence(Arc::clone(&fr), DmaResvUsage::Read);

        assert!(resv.has_unsignalled(false));
        assert!(resv.has_unsignalled(true));

        let snap_all = resv.snapshot_fence(true);
        assert!(!snap_all.is_signalled());

        tl_w.advance();
        // Writer is done, so read-only wait sees no pending writer, while
        // writer wait (`include_reads = true`) still sees the active reader.
        assert!(!resv.has_unsignalled(false));
        assert!(resv.has_unsignalled(true));
        assert!(!snap_all.is_signalled());

        tl_r.advance();
        assert!(!resv.has_unsignalled(true));
        assert!(snap_all.is_signalled());
    }
}

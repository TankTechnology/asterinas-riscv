// SPDX-License-Identifier: MPL-2.0

//! DRM completion fence helper backed by the unified [`crate::device::sync_file`]
//! and [`aster_sync::DmaFence`] subsystem.

use alloc::sync::Arc;

use aster_sync::DmaFence;

use crate::device::sync_file::{SyncFile, new_file_with_name};

/// Creates a completed fence file descriptor for a synchronous 3D submission.
#[expect(dead_code)]
pub(super) fn new_signalled() -> Arc<SyncFile> {
    new_file_with_name(DmaFence::new_signalled("drm", "drm-fence"), "drm-fence")
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use crate::{device::sync_file::fence_readiness, events::IoEvents};

    #[ktest]
    fn a_signalled_fence_reports_readable() {
        assert_eq!(fence_readiness(IoEvents::IN, true), IoEvents::IN);
        assert!(fence_readiness(IoEvents::IN, true).contains(IoEvents::IN));
    }

    #[ktest]
    fn a_signalled_fence_reports_only_what_it_was_asked_about() {
        assert_eq!(fence_readiness(IoEvents::OUT, true), IoEvents::empty());
        assert_eq!(fence_readiness(IoEvents::empty(), true), IoEvents::empty());
        assert_eq!(
            fence_readiness(IoEvents::IN | IoEvents::OUT, true),
            IoEvents::IN,
            "the fence must not claim writability nobody asked about",
        );
    }

    #[ktest]
    fn an_unsignalled_fence_reports_nothing_until_signalled() {
        assert_eq!(
            fence_readiness(IoEvents::IN | IoEvents::OUT, false),
            IoEvents::empty()
        );
    }
}

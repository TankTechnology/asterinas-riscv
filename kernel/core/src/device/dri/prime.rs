// SPDX-License-Identifier: MPL-2.0

//! PRIME / dma-buf sharing for GEM objects backed by the unified
//! [`aster_dmabuf::DmaBuf`] & [`crate::device::dmabuf::DmaBufFile`] subsystem.
//!
//! `DRM_IOCTL_PRIME_HANDLE_TO_FD` exports a GEM handle as a unified
//! [`DmaBufFile`] carrying a [`DriGemBacking`]; `DRM_IOCTL_PRIME_FD_TO_HANDLE`
//! re-imports it back into `card0`'s handle space, while external consumers
//! (PowerVR GPU, VPU, NPU, DSP, G2D) import the exact same fd zero-copy via
//! [`DmaBufBacking::export_frames`] with zero compile-time coupling to `prime`.

use core::{fmt, ops::Range};

use aster_dmabuf::{
    DmaAccess, DmaBuf, DmaBufBacking, DmaBufError, DmaBufMmapPlan, DmaDirection,
    sync_platform_frames,
};
use ostd::mm::{Paddr, UFrame};

use super::{DriHandle, GEM_OBJECTS, ensure_pool, object_for_handle};
use crate::{
    device::dmabuf::{DmaBufFile, new_file_with_vmo},
    fs::file::{AccessMode, CreationFlags, file_table::FdFlags},
    prelude::*,
};

/// Unified [`DmaBufBacking`] naming one exported `card0` GEM object.
struct DriGemBacking {
    object_id: u32,
    size: usize,
}

impl Debug for DriGemBacking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriGemBacking")
            .field("object_id", &self.object_id)
            .field("size", &self.size)
            .finish()
    }
}

impl Drop for DriGemBacking {
    fn drop(&mut self) {
        // The export took a reference on the object; dropping the backing
        // (once every descriptor and VMA reference is gone) gives it back.
        super::release_object(self.object_id);
    }
}

impl DmaBufBacking for DriGemBacking {
    fn exporter_name(&self) -> &'static str {
        "drm-prime"
    }

    fn size(&self) -> usize {
        self.size
    }

    fn export_frames(&self) -> core::result::Result<(Vec<UFrame>, Vec<Paddr>), DmaBufError> {
        let (_aligned_size, frames, paddrs) =
            super::prime_object_backing(self.object_id).map_err(|_| DmaBufError::OutOfMemory)?;
        Ok((frames, paddrs))
    }

    fn mmap_plan(
        &self,
        _offset: usize,
        _max_len: usize,
    ) -> core::result::Result<DmaBufMmapPlan, DmaBufError> {
        Ok(DmaBufMmapPlan::Delegated)
    }

    fn sync_for_device(&self, dir: DmaDirection, _range: Option<Range<usize>>) {
        if let Ok((_size, frames, _paddrs)) = super::prime_object_backing(self.object_id) {
            sync_platform_frames(&frames, dir);
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Exports a per-file GEM handle as a unified [`DmaBufFile`] plus descriptor flags.
pub(super) fn handle_to_fd(
    handle: &DriHandle,
    gem_handle: u32,
    flags: u32,
) -> Result<(Arc<DmaBufFile>, FdFlags)> {
    let (access_mode, fd_flags) = export_flags(flags)?;

    let object_id = object_for_handle(&handle.inner.lock(), gem_handle)?;

    // Take the object's reference before releasing the lock that found it, so
    // it cannot be freed between the lookup and the descriptor existing.
    let (size, pool) = {
        let mut objects = GEM_OBJECTS.lock();
        let object = objects
            .objects
            .get_mut(&object_id)
            .ok_or_else(|| errno!(EINVAL, "unknown GEM object"))?;
        object.refs = object.refs.saturating_add(1);
        (object.size, ensure_pool(&mut objects)?)
    };

    let backing = Arc::new(DriGemBacking { object_id, size });
    let dmabuf = DmaBuf::new(backing);
    // DRM GEM dumb buffers may be written by userspace via the delegated GEM
    // VMO mmap without explicit `DMA_BUF_IOCTL_SYNC`, so start them CpuDirty.
    dmabuf.begin_cpu_access(DmaAccess::Write);
    let file = new_file_with_vmo(dmabuf, access_mode, pool);

    Ok((file, fd_flags))
}

/// Interprets `DRM_IOCTL_PRIME_HANDLE_TO_FD`'s `flags` argument.
fn export_flags(flags: u32) -> Result<(AccessMode, FdFlags)> {
    /// `DRM_CLOEXEC`, which is `O_CLOEXEC` under another name.
    const DRM_CLOEXEC: u32 = CreationFlags::O_CLOEXEC.bits();
    /// `DRM_RDWR`, which is `O_RDWR` under another name.
    const DRM_RDWR: u32 = AccessMode::O_RDWR as u32;

    if flags & !(DRM_CLOEXEC | DRM_RDWR) != 0 {
        return Err(errno!(EINVAL, "unsupported PRIME export flags"));
    }

    let access_mode = if flags & DRM_RDWR != 0 {
        AccessMode::O_RDWR
    } else {
        AccessMode::O_RDONLY
    };
    let fd_flags = if flags & DRM_CLOEXEC != 0 {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    Ok((access_mode, fd_flags))
}

/// Imports a `card0`-exported [`DmaBuf`] as a new handle in this file's handle space.
pub(super) fn fd_to_handle(handle: &DriHandle, dmabuf: &DmaBuf) -> Result<u32> {
    let gem = dmabuf
        .downcast_backing::<DriGemBacking>()
        .ok_or_else(|| errno!(EINVAL, "descriptor is not a dma-buf from this device"))?;

    let mut inner = handle.inner.lock();
    let mut objects = GEM_OBJECTS.lock();
    let object = objects
        .objects
        .get_mut(&gem.object_id)
        .ok_or_else(|| errno!(EINVAL, "unknown GEM object"))?;
    object.refs = object.refs.saturating_add(1);

    let new_handle = inner.next_handle;
    inner.next_handle = inner.next_handle.saturating_add(1);
    inner.handles.insert(new_handle, gem.object_id);
    Ok(new_handle)
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn prime_export_flags_alias_the_open_flags() {
        assert_eq!(CreationFlags::O_CLOEXEC.bits(), 0o2000000);
        assert_eq!(AccessMode::O_RDWR as u32, 0o2);
    }

    #[ktest]
    fn no_flags_means_a_read_only_descriptor_that_survives_exec() {
        let (access, fd_flags) = export_flags(0).expect("no flags is legal");
        assert_eq!(access, AccessMode::O_RDONLY);
        assert!(!fd_flags.contains(FdFlags::CLOEXEC));
    }

    #[ktest]
    fn each_flag_selects_its_own_field() {
        let cloexec = CreationFlags::O_CLOEXEC.bits();
        let rdwr = AccessMode::O_RDWR as u32;

        let (access, fd_flags) = export_flags(rdwr).expect("DRM_RDWR");
        assert_eq!(access, AccessMode::O_RDWR);
        assert!(!fd_flags.contains(FdFlags::CLOEXEC));

        let (access, fd_flags) = export_flags(cloexec).expect("DRM_CLOEXEC");
        assert_eq!(access, AccessMode::O_RDONLY);
        assert!(fd_flags.contains(FdFlags::CLOEXEC));

        let (access, fd_flags) = export_flags(cloexec | rdwr).expect("both");
        assert_eq!(access, AccessMode::O_RDWR);
        assert!(fd_flags.contains(FdFlags::CLOEXEC));
    }

    #[ktest]
    fn a_flag_the_uapi_does_not_define_is_refused() {
        let undefined = 0o4000;
        assert!(export_flags(undefined).is_err());
        assert!(export_flags(CreationFlags::O_CLOEXEC.bits() | undefined).is_err());
        assert!(export_flags(0o1).is_err());
    }
}

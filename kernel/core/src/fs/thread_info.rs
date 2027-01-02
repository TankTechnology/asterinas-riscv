// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicU32, Ordering};

use super::vfs::path::PathResolver;
use crate::prelude::*;

/// FS information for a POSIX thread.
pub(crate) struct ThreadFsInfo {
    resolver: RwMutex<PathResolver>,
    umask: Arc<AtomicU32>,
}

impl ThreadFsInfo {
    /// Creates a new `ThreadFsInfo` with the given [`PathResolver`].
    pub(crate) fn new(path_resolver: PathResolver) -> Self {
        Self {
            resolver: RwMutex::new(path_resolver),
            umask: Arc::new(AtomicU32::new(FileCreationMask::default().get() as u32)),
        }
    }

    /// Returns the associated `PathResolver`.
    pub(crate) fn resolver(&self) -> &RwMutex<PathResolver> {
        &self.resolver
    }

    /// Returns the associated `FileCreationMask`.
    pub(crate) fn umask(&self) -> FileCreationMask {
        FileCreationMask(
            (self.umask.load(Ordering::Acquire) & FileCreationMask::MASK as u32) as u16,
        )
    }

    /// Sets a new `FileCreationMask`, returning the old one.
    pub(crate) fn swap_umask(&self, new_mask: FileCreationMask) -> FileCreationMask {
        let old = self.umask.swap(new_mask.get() as u32, Ordering::AcqRel);
        FileCreationMask((old & FileCreationMask::MASK as u32) as u16)
    }

    /// Returns a shared handle to the atomic umask word for fast-syscall access.
    pub(crate) fn umask_atomic(&self) -> Arc<AtomicU32> {
        self.umask.clone()
    }
}

impl Clone for ThreadFsInfo {
    fn clone(&self) -> Self {
        Self {
            resolver: RwMutex::new(self.resolver.read().clone()),
            umask: Arc::new(AtomicU32::new(self.umask.load(Ordering::Acquire))),
        }
    }
}

/// A mask for the file mode of a newly-created file or directory.
///
/// This mask is always a subset of `0o777`.
pub(crate) struct FileCreationMask(u16);

impl FileCreationMask {
    /// The valid bits of a `FileCreationMask`.
    const MASK: u16 = 0o777;

    /// Get a new value.
    pub(crate) fn get(&self) -> u16 {
        self.0
    }
}

impl Default for FileCreationMask {
    fn default() -> Self {
        Self(0o022)
    }
}

impl TryFrom<u16> for FileCreationMask {
    type Error = Error;

    fn try_from(value: u16) -> Result<Self> {
        if value & !Self::MASK != 0 {
            Err(errno!(EINVAL, "Invalid FileCreationMask.",))
        } else {
            Ok(Self(value))
        }
    }
}

impl From<FileCreationMask> for u16 {
    fn from(value: FileCreationMask) -> Self {
        value.0
    }
}

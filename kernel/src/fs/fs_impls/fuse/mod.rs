// SPDX-License-Identifier: MPL-2.0

//! Safe-Rust FUSE (`/dev/fuse` + `"fuse"` / `"fuseblk"` VFS) implementation.
//!
//! Pairs the `/dev/fuse` character device (`10:229`) with the in-kernel
//! `aster_fuse` protocol definitions and `PageCache` integration so user-space
//! FUSE daemons (`libfuse3`, `fusermount3`, `sshfs`, AppImages) work natively.

mod conn;
mod dev;
mod fs;
mod inode;

use core::time::Duration;

pub(crate) use self::dev::{FuseDevFile, new_fuse_device};
use crate::time::{Clock, clocks::MonotonicCoarseClock};

pub(super) fn init() {
    crate::fs::vfs::registry::register(&fs::FUSE_FS_TYPE).unwrap();
    crate::fs::vfs::registry::register(&fs::FUSEBLK_FS_TYPE).unwrap();
    crate::fs::vfs::registry::register(&fs::FUSECTL_FS_TYPE).unwrap();
}

/// Computes the absolute monotonic deadline when a FUSE cache entry expires.
pub(self) fn valid_until(secs: u64, nsecs: u32) -> Duration {
    let extra_secs = (nsecs / 1_000_000_000) as u64;
    let nanos = (nsecs % 1_000_000_000) as u64;
    let valid_duration = Duration::from_secs(secs.saturating_add(extra_secs))
        .saturating_add(Duration::from_nanos(nanos));

    MonotonicCoarseClock::get()
        .read_time()
        .saturating_add(valid_duration)
}

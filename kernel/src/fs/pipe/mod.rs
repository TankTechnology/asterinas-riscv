// SPDX-License-Identifier: MPL-2.0

//! Pipes implementation.
//!
//! This module provides both anonymous and named pipes for inter-process communication.

use core::sync::atomic::{AtomicUsize, Ordering};

pub(super) use anon_pipe::AnonPipeInode;
pub use anon_pipe::new_file_pair;
pub(super) use common::Pipe;
pub(crate) use common::PipeHandle;

use crate::prelude::*;

/// The maximum capacity of a pipe buffer (`F_SETPIPE_SZ`), writable through
/// `/proc/sys/fs/pipe-max-size`.
///
/// The default matches Linux: 1 MiB.
pub static PIPE_MAX_SIZE: AtomicUsize = AtomicUsize::new(1024 * 1024);

/// Sets [`PIPE_MAX_SIZE`], rejecting values Linux would refuse.
pub fn set_pipe_max_size(value: u32) -> Result<()> {
    PIPE_MAX_SIZE.store(round_pipe_size(value as usize)?, Ordering::Relaxed);
    Ok(())
}

/// Rounds a pipe capacity to a power of two in the inclusive range PAGE_SIZE..=2 GiB.
fn round_pipe_size(value: usize) -> Result<usize> {
    if value > (1 << 31) {
        return_errno_with_message!(Errno::EINVAL, "the requested pipe size is too large");
    }
    Ok(value.max(PAGE_SIZE).next_power_of_two())
}

mod anon_pipe;
mod common;

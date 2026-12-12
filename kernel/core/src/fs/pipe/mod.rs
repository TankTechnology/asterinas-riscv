// SPDX-License-Identifier: MPL-2.0

//! Pipes implementation.
//!
//! This module provides both anonymous and named pipes for inter-process communication.

use core::sync::atomic::{AtomicUsize, Ordering};

pub(super) use anon_pipe::AnonPipeInode;
pub(crate) use anon_pipe::new_file_pair;
pub(super) use common::Pipe;
pub(crate) use common::PipeHandle;

use crate::prelude::*;

/// The unprivileged pipe capacity limit exposed by /proc/sys/fs/pipe-max-size.
/// It does not publish other state, so relaxed accesses suffice.
static PIPE_MAX_SIZE: AtomicUsize = AtomicUsize::new(1024 * 1024);

pub(super) fn pipe_max_size() -> usize {
    PIPE_MAX_SIZE.load(Ordering::Relaxed)
}

pub(super) fn set_pipe_max_size(value: usize) -> Result<()> {
    PIPE_MAX_SIZE.store(round_pipe_size(value)?, Ordering::Relaxed);
    Ok(())
}

/// Rounds a pipe capacity to a power of two in the inclusive range PAGE_SIZE..=2 GiB.
fn round_pipe_size(value: usize) -> Result<usize> {
    if value > (1 << 31) {
        return Err(errno!(EINVAL, "the requested pipe size is too large"));
    }
    Ok(value.max(PAGE_SIZE).next_power_of_two())
}

mod anon_pipe;
mod common;

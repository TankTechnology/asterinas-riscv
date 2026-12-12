// SPDX-License-Identifier: MPL-2.0

//! Pipes implementation.
//!
//! This module provides both anonymous and named pipes for inter-process communication.

pub(super) use anon_pipe::AnonPipeInode;
pub(crate) use anon_pipe::new_file_pair;
pub(super) use common::Pipe;
pub(crate) use common::PipeHandle;

use crate::prelude::*;

/// Unprivileged limit for F_SETPIPE_SZ.
const PIPE_MAX_SIZE: usize = 1024 * 1024;

/// Rounds a pipe capacity to a power of two in the inclusive range PAGE_SIZE..=2 GiB.
fn round_pipe_size(value: usize) -> Result<usize> {
    if value > (1 << 31) {
        return Err(errno!(EINVAL, "the requested pipe size is too large"));
    }
    Ok(value.max(PAGE_SIZE).next_power_of_two())
}

mod anon_pipe;
mod common;

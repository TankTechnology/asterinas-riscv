// SPDX-License-Identifier: MPL-2.0

//! This module offers `/proc/meminfo` file support, which tells the user space
//! about the memory statistics in the entire system. The definition of the
//! fields are similar to that of Linux's but there exist differences.
//!
//! Reference: <https://man7.org/linux/man-pages/man5/proc_meminfo.5.html>

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
};

/// Represents the inode at `/proc/meminfo`.
pub struct MemInfoFileOps;

impl MemInfoFileOps {
    pub fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        // Reference:
        // <https://elixir.bootlin.com/linux/v6.16.5/source/fs/proc/meminfo.c#L178>
        // <https://elixir.bootlin.com/linux/v6.16.5/source/fs/proc/generic.c#L549-L550>
        ProcFile::new(Self, parent, mkmod!(a+r))
    }
}

impl ProcFileOps for MemInfoFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);

        // The total amount of physical memory available to the system.
        let total = crate::vm::mem_total();
        let free = osdk_frame_allocator::load_total_free_size();
        let cached = crate::vm::page_cache::backend_pagecache_bytes();
        let available = free.saturating_add(cached).min(total);

        // Convert the values to KiB.
        let total = total / 1024;
        let free = free / 1024;
        let cached = cached / 1024;
        let available = available / 1024;

        writeln!(printer, "MemTotal:\t{} kB", total)?;
        writeln!(printer, "MemFree:\t{} kB", free)?;
        writeln!(printer, "MemAvailable:\t{} kB", available)?;
        writeln!(printer, "Buffers:\t0 kB")?;
        writeln!(printer, "Cached:\t{} kB", cached)?;
        writeln!(printer, "SwapTotal:\t0 kB")?;
        writeln!(printer, "SwapFree:\t0 kB")?;

        Ok(printer.bytes_written())
    }
}

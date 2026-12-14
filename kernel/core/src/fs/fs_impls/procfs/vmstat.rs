// SPDX-License-Identifier: MPL-2.0

//! Paging and allocation statistics for /proc/vmstat.
//!
//! pgpgin and pgpgout report KiB submitted to block devices, including
//! metadata. Faults use the same classification as getrusage. Untracked
//! reclaim and swap counters have zero placeholders for existing readers.

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
    process::{block_io_kib, page_fault_counts},
};

/// Represents the inode at `/proc/vmstat`.
pub(super) struct VmStatFileOps;

impl VmStatFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r))
    }
}

impl ProcFileOps for VmStatFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);

        let free_pages = osdk_frame_allocator::load_total_free_size() / PAGE_SIZE;
        let (faults, major) = page_fault_counts();
        let (kib_in, kib_out) = block_io_kib();
        let orders = osdk_frame_allocator::load_free_chunks_by_order();
        let free_chunks: usize = orders.iter().sum();

        // Memory.
        writeln!(printer, "nr_free_pages {}", free_pages)?;
        writeln!(printer, "nr_free_cma 0")?;
        writeln!(printer, "nr_slab_reclaimable 0")?;
        writeln!(printer, "nr_slab_unreclaimable 0")?;
        writeln!(printer, "nr_dirty 0")?;
        writeln!(printer, "nr_writeback 0")?;
        writeln!(printer, "nr_page_table_pages 0")?;
        // Free chunks exactly as `/proc/buddyinfo` counts them; where the two
        // differ from `nr_free_pages` a chunk is larger than one page.
        writeln!(printer, "nr_free_chunks {}", free_chunks)?;

        // Paging, from the block layer's own counters.
        writeln!(printer, "pgpgin {}", kib_in)?;
        writeln!(printer, "pgpgout {}", kib_out)?;
        writeln!(printer, "pswpin 0")?;
        writeln!(printer, "pswpout 0")?;
        writeln!(printer, "pgfault {}", faults)?;
        writeln!(printer, "pgmajfault {}", major)?;

        // Allocation activity. The allocator counts free pages and chunks, not
        // each transition, so these read as zero.
        for key in [
            "pgalloc_dma",
            "pgalloc_dma32",
            "pgalloc_normal",
            "pgfree",
            "pgactivate",
            "pgdeactivate",
            "pgrefill",
            "pgscan_kswapd",
            "pgscan_direct",
            "pgsteal_kswapd",
            "pgsteal_direct",
            "pgrotated",
        ] {
            writeln!(printer, "{} 0", key)?;
        }

        // Reclaim activity: there is no page reclaim in this kernel.
        for key in [
            "allocstall_dma",
            "allocstall_normal",
            "compact_stall",
            "compact_fail",
            "compact_success",
            "kswapd_inodesteal",
        ] {
            writeln!(printer, "{} 0", key)?;
        }

        Ok(printer.bytes_written())
    }
}

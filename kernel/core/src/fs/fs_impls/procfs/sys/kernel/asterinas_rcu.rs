// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;
use ostd::util::id_set::Id;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
};

/// A read-only snapshot of grace periods and pending callbacks.
pub(super) struct RcuFileOps;

impl RcuFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(u+r))
    }
}

impl ProcFileOps for RcuFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let stats = ostd::sync::rcu_stats().ok_or_else(|| errno!(EAGAIN))?;
        // Copy the snapshot before writing to user memory. A page fault must
        // never block while the RCU monitor's lock is held.
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(
            printer,
            "rcu active={} completed={} current={} next={}",
            u8::from(stats.active),
            stats.completed,
            stats.current_callbacks,
            stats.next_callbacks
        )?;
        if stats.active {
            for cpu in ostd::cpu::all_cpus() {
                if !stats.quiescent_cpus.contains(cpu) {
                    writeln!(printer, "rcu_waiting cpu={}", cpu.as_usize())?;
                }
            }
        }
        Ok(printer.bytes_written())
    }
}

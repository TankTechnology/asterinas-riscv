// SPDX-License-Identifier: MPL-2.0

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use aster_systree::{Error, MAX_ATTR_SIZE, Result, SysAttrSetBuilder, SysPerms, SysStr};
use aster_util::printer::VmPrinter;
use ostd::{
    impl_untyped_frame_meta_for,
    mm::{PAGE_SIZE, VmReader, VmWriter},
};

use crate::util::ReadCString;

/// Resident private pages remain charged to the allocating cgroup after
/// migration and while any child still shares them. The account outlives
/// controller activation and, through frame metadata, cgroup removal.
pub(crate) struct MemoryAccount {
    parent: Option<Arc<Self>>,
    current: AtomicU64,
    max_memory: AtomicU64,
    high_memory: AtomicU64,
    high_events: AtomicU64,
    max_events: AtomicU64,
    oom_events: AtomicU64,
    oom_kill_events: AtomicU64,
}

impl MemoryAccount {
    pub(super) fn new(parent: Option<Arc<Self>>) -> Arc<Self> {
        Arc::new(Self {
            parent,
            current: AtomicU64::new(0),
            max_memory: AtomicU64::new(u64::MAX),
            high_memory: AtomicU64::new(u64::MAX),
            high_events: AtomicU64::new(0),
            max_events: AtomicU64::new(0),
            oom_events: AtomicU64::new(0),
            oom_kill_events: AtomicU64::new(0),
        })
    }

    pub(super) fn clear_limits(&self) {
        self.max_memory.store(u64::MAX, Ordering::Release);
        self.high_memory.store(u64::MAX, Ordering::Release);
    }

    /// Only the unlimited root can preallocate speculative fault-around pages.
    /// Descendants must check every limit on the single-page fault path.
    pub(crate) fn is_root(&self) -> bool {
        self.parent.is_none()
    }

    pub(crate) fn charge_root_page(self: &Arc<Self>) -> MemoryCharge {
        assert!(self.is_root());
        self.current.fetch_add(PAGE_SIZE as u64, Ordering::Relaxed);
        MemoryCharge(self.clone())
    }

    pub(crate) fn charge_page(
        self: &Arc<Self>,
    ) -> core::result::Result<(MemoryCharge, bool), Arc<Self>> {
        let bytes = PAGE_SIZE as u64;
        let mut throttled = false;
        let mut next = Some(self);
        while let Some(account) = next {
            let charged =
                account
                    .current
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                        current
                            .checked_add(bytes)
                            .filter(|total| *total <= account.max_memory.load(Ordering::Acquire))
                    });
            if charged.is_err() {
                account.max_events.fetch_add(1, Ordering::Relaxed);
                let mut rollback = self.as_ref();
                while !core::ptr::eq(rollback, account.as_ref()) {
                    rollback.current.fetch_sub(bytes, Ordering::Release);
                    rollback = rollback.parent.as_deref().unwrap();
                }
                return Err(account.clone());
            }
            next = account.parent.as_ref();
        }

        let mut next = Some(self.as_ref());
        while let Some(account) = next {
            if account.current.load(Ordering::Relaxed) > account.high_memory.load(Ordering::Relaxed)
            {
                account.high_events.fetch_add(1, Ordering::Relaxed);
                throttled = true;
            }
            next = account.parent.as_deref();
        }
        Ok((MemoryCharge(self.clone()), throttled))
    }

    pub(crate) fn record_oom(&self) {
        let mut next = Some(self);
        while let Some(account) = next {
            account.oom_events.fetch_add(1, Ordering::Relaxed);
            next = account.parent.as_deref();
        }
    }

    pub(crate) fn record_oom_kill(&self) {
        let mut next = Some(self);
        while let Some(account) = next {
            account.oom_kill_events.fetch_add(1, Ordering::Relaxed);
            next = account.parent.as_deref();
        }
    }
}

impl Drop for MemoryAccount {
    fn drop(&mut self) {
        let mut parent = self.parent.take();
        while let Some(account) = parent {
            let Some(mut account) = Arc::into_inner(account) else {
                break;
            };
            parent = account.parent.take();
        }
    }
}

pub(crate) struct MemoryCharge(Arc<MemoryAccount>);

impl Drop for MemoryCharge {
    fn drop(&mut self) {
        let mut next = Some(self.0.as_ref());
        while let Some(account) = next {
            account
                .current
                .fetch_sub(PAGE_SIZE as u64, Ordering::Release);
            next = account.parent.as_deref();
        }
    }
}

impl_untyped_frame_meta_for!(MemoryCharge);

/// Exposes the stable account through the active cgroup-v2 memory controller.
pub(crate) struct MemoryController {
    pub(super) account: Arc<MemoryAccount>,
}

impl MemoryController {
    pub(super) fn init_attr_set(builder: &mut SysAttrSetBuilder, is_root: bool) {
        // These attributes only exist on the non-root cgroup nodes.
        // However, it seems that the `memory.stat` attribute is also present on the root node in practice.
        // Currently the implementation follows the documentation strictly.
        //
        // Reference: <https://www.kernel.org/doc/html/latest/admin-guide/cgroup-v2.html#memory-interface-files>
        builder.add(
            SysStr::from("memory.current"),
            SysPerms::DEFAULT_RO_ATTR_PERMS,
        );
        if !is_root {
            builder.add(
                SysStr::from("memory.events"),
                SysPerms::DEFAULT_RO_ATTR_PERMS,
            );
            // `memory.max` is writable so systemd can reset the limit to "max"
            // when it creates its init.scope (cgroup-v2 semantics).
            builder.add(SysStr::from("memory.max"), SysPerms::DEFAULT_RW_ATTR_PERMS);
            // `memory.high` follows the same semantics ("max" sentinel, writable);
            // systemd sets it on slices that configure MemoryHigh.
            builder.add(SysStr::from("memory.high"), SysPerms::DEFAULT_RW_ATTR_PERMS);
            builder.add(SysStr::from("memory.stat"), SysPerms::DEFAULT_RO_ATTR_PERMS);
        }
    }

    /// Writes `key 0` for every key in `keys`.
    ///
    /// The values are constant until the controller accounts memory; the
    /// keys are what user space parses, so they must always be present.
    fn write_zero_counters(printer: &mut VmPrinter, keys: &[&str]) -> Result<()> {
        for key in keys {
            writeln!(printer, "{} 0", key)?;
        }
        Ok(())
    }

    /// Reads a byte-limit attribute, rendering `u64::MAX` as "max".
    fn read_limit(limit: &AtomicU64, printer: &mut VmPrinter) -> Result<()> {
        let value = limit.load(Ordering::Relaxed);
        if value == u64::MAX {
            writeln!(printer, "max")?;
        } else {
            writeln!(printer, "{}", value)?;
        }
        Ok(())
    }

    /// Writes a byte-limit attribute, accepting a decimal number or "max".
    fn write_limit(limit: &AtomicU64, reader: &mut VmReader) -> Result<usize> {
        let (content, len) = reader
            .read_cstring_until_end(MAX_ATTR_SIZE)
            .map_err(|_| Error::PageFault)?;
        let value = content
            .to_str()
            .map_err(|_| Error::InvalidOperation)?
            .trim();
        let value = if value == "max" {
            u64::MAX
        } else if let Ok(value) = value.parse::<u64>() {
            value
        } else {
            return Err(Error::InvalidOperation);
        };

        limit.store(value, Ordering::Release);

        Ok(len)
    }
}

impl super::SubControl for MemoryController {
    fn read_attr_at(&self, name: &str, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        match name {
            "memory.current" => {
                writeln!(printer, "{}", self.account.current.load(Ordering::Acquire))?
            }
            "memory.max" => Self::read_limit(&self.account.max_memory, &mut printer)?,
            "memory.high" => Self::read_limit(&self.account.high_memory, &mut printer)?,
            "memory.events" => {
                let high = self.account.high_events.load(Ordering::Relaxed);
                let max = self.account.max_events.load(Ordering::Relaxed);
                let oom = self.account.oom_events.load(Ordering::Relaxed);
                let oom_kill = self.account.oom_kill_events.load(Ordering::Relaxed);
                writeln!(
                    printer,
                    "low 0\nhigh {high}\nmax {max}\noom {oom}\noom_kill {oom_kill}\noom_group_kill 0"
                )?;
            }
            "memory.stat" => {
                writeln!(
                    printer,
                    "anon {}",
                    self.account.current.load(Ordering::Acquire)
                )?;
                // Retain the existing ABI keys for categories not yet charged.
                Self::write_zero_counters(
                    &mut printer,
                    &[
                        "file",
                        "kernel",
                        "kernel_stack",
                        "pagetables",
                        "sec_pagetables",
                        "percpu",
                        "sock",
                        "vmalloc",
                        "shmem",
                        "zswap",
                        "zswapped",
                        "file_mapped",
                        "file_dirty",
                        "file_writeback",
                        "swapcached",
                        "anon_thp",
                        "file_thp",
                        "shmem_thp",
                        "inactive_anon",
                        "active_anon",
                        "inactive_file",
                        "active_file",
                        "unevictable",
                        "slab_reclaimable",
                        "slab_unreclaimable",
                        "slab",
                        "workingset_refault_anon",
                        "workingset_refault_file",
                        "workingset_activate_anon",
                        "workingset_activate_file",
                        "workingset_restore_anon",
                        "workingset_restore_file",
                        "workingset_nodereclaim",
                        "pgfault",
                        "pgmajfault",
                        "pgrefill",
                        "pgscan",
                        "pgsteal",
                        "pgactivate",
                        "pgdeactivate",
                        "pglazyfree",
                        "pglazyfreed",
                        "thp_fault_alloc",
                        "thp_collapse_alloc",
                    ],
                )?;
            }
            _ => return Err(Error::AttributeError),
        }

        Ok(printer.bytes_written())
    }

    fn write_attr(&self, name: &str, reader: &mut VmReader) -> Result<usize> {
        match name {
            "memory.max" => Self::write_limit(&self.account.max_memory, reader),
            "memory.high" => Self::write_limit(&self.account.high_memory, reader),
            _ => Err(Error::AttributeError),
        }
    }
}

impl super::SubControlStatic for MemoryController {
    fn new(_is_root: bool, _is_active: bool) -> Self {
        Self {
            account: MemoryAccount::new(None),
        }
    }

    fn type_() -> super::SubCtrlType {
        super::SubCtrlType::Memory
    }

    fn read_from(controller: &super::Controller) -> Arc<super::SubController<Self>> {
        controller.memory.read().get().clone()
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn memory_max_charge_reports_limit_account_and_recovers_on_drop() {
        let parent = MemoryAccount::new(None);
        let child = MemoryAccount::new(Some(parent.clone()));
        let grandchild = MemoryAccount::new(Some(child.clone()));
        parent
            .max_memory
            .store(4 * PAGE_SIZE as u64, Ordering::Relaxed);
        child
            .max_memory
            .store(2 * PAGE_SIZE as u64, Ordering::Relaxed);

        let (c1, _) = grandchild.charge_page().ok().unwrap();
        let (c2, _) = grandchild.charge_page().ok().unwrap();
        assert_eq!(child.current.load(Ordering::Relaxed), 2 * PAGE_SIZE as u64);
        let failed = grandchild.charge_page().err().unwrap();
        assert!(Arc::ptr_eq(&failed, &child));
        assert_eq!(
            grandchild.current.load(Ordering::Relaxed),
            2 * PAGE_SIZE as u64
        );

        child.max_memory.store(u64::MAX, Ordering::Relaxed);
        let (c3, _) = grandchild.charge_page().ok().unwrap();
        let (c4, _) = grandchild.charge_page().ok().unwrap();
        assert_eq!(parent.current.load(Ordering::Relaxed), 4 * PAGE_SIZE as u64);
        let failed_parent = grandchild.charge_page().err().unwrap();
        assert!(Arc::ptr_eq(&failed_parent, &parent));

        failed_parent.record_oom();
        assert_eq!(parent.oom_events.load(Ordering::Relaxed), 1);
        assert_eq!(parent.oom_kill_events.load(Ordering::Relaxed), 0);
        failed_parent.record_oom();
        failed_parent.record_oom_kill();
        assert_eq!(parent.oom_events.load(Ordering::Relaxed), 2);
        assert_eq!(parent.oom_kill_events.load(Ordering::Relaxed), 1);

        drop((c1, c2, c3, c4));
        assert_eq!(grandchild.current.load(Ordering::Relaxed), 0);
        assert_eq!(parent.current.load(Ordering::Relaxed), 0);
        let (again, _) = grandchild.charge_page().ok().unwrap();
        drop(again);
        assert_eq!(parent.current.load(Ordering::Relaxed), 0);
    }
}

// SPDX-License-Identifier: MPL-2.0

#![short_vis_path::add(vmar)]

use align_ext::AlignExt;

use super::{Interval, RssDelta, Vmar};
use crate::{prelude::*, vm::perms::VmPerms};

#[derive(Debug)]
pub(crate) enum PageFaultError {
    Access(Error),
    OutsideObject(Vaddr),
}

impl Vmar {
    pub(crate) fn handle_page_fault(&self, page_fault_info: &PageFaultInfo) -> Result<()> {
        self.resolve_page_fault(page_fault_info)
            .map(|_| ())
            .map_err(|e| match e {
                PageFaultError::Access(error) => error,
                PageFaultError::OutsideObject(_) => {
                    errno!(EFAULT, "fault beyond the mapped object")
                }
            })
    }

    /// Resolves a fault and reports whether the demand page missed in the file cache.
    pub(crate) fn resolve_page_fault(
        &self,
        page_fault_info: &PageFaultInfo,
    ) -> Result<bool, PageFaultError> {
        let address = page_fault_info.address;
        let mut inner = self.inner.read();
        if inner.vm_mappings.find_one(&address).is_none() {
            drop(inner);
            self.try_grow_stack_down(address);
            inner = self.inner.read();
        }

        if let Some(vm_mapping) = inner.vm_mappings.find_one(&address) {
            debug_assert!(vm_mapping.range().contains(&address));

            let mut rss_delta = RssDelta::new(self);
            // Observe the demand page before fault-around or readahead populates it.
            // Speculatively read neighbours must not count as separate faults.
            let major = vm_mapping.vmo().is_some_and(|mapping| {
                let offset = address - vm_mapping.map_to_addr();
                mapping.vmo().has_backend()
                    && mapping.offset().checked_add(offset).is_some_and(|index| {
                        index < mapping.vmo().size() && !mapping.vmo().is_page_resident(index)
                    })
            });
            if let Err(error) =
                vm_mapping.handle_page_fault(&self.vm_space, page_fault_info, &mut rss_delta)
            {
                // Access checks take precedence. Check object bounds under the
                // same VMAR guard, including when a file shrank during the fault.
                if vm_mapping
                    .check_perms_for_page_fault(page_fault_info)
                    .is_ok()
                    && let Some(mapping) = vm_mapping.vmo()
                    && ((address - vm_mapping.map_to_addr()).align_down(PAGE_SIZE)
                        >= mapping.valid_size()
                        || (mapping.vmo().is_mounted_tmpfs() && error.error() == Errno::ENOSPC))
                {
                    return Err(PageFaultError::OutsideObject(address));
                }
                return Err(PageFaultError::Access(error));
            }
            return Ok(major);
        }

        Err(PageFaultError::Access(errno!(
            EACCES,
            "no VM mappings contain the page fault address"
        )))
    }

    /// Expands a `MAP_GROWSDOWN` anonymous mapping downwards to cover a fault in
    /// the hole immediately below it, honoring the Linux `stack_guard_gap` of
    /// 256 pages against both the mapping below and oversized jumps.
    fn try_grow_stack_down(&self, address: Vaddr) {
        const STACK_GUARD_GAP: usize = 256 * PAGE_SIZE;

        let new_start = address.align_down(PAGE_SIZE);
        if new_start < crate::vm::vmar::VMAR_LOWEST_ADDR {
            return;
        }

        let mut inner = self.inner.write();
        if inner.vm_mappings.find_one(&address).is_some() {
            return;
        }
        let Some(candidate) = inner.vm_mappings.find_next(&address) else {
            return;
        };
        if candidate.map_to_addr() <= address || !candidate.can_grow_down() {
            return;
        }

        let old_start = candidate.map_to_addr();
        let Some(growth) = old_start.checked_sub(new_start) else {
            return;
        };
        if growth == 0
            || growth > STACK_GUARD_GAP
            || inner.query(&(new_start..old_start)).next().is_some()
        {
            return;
        }
        if let Some(prev) = inner.vm_mappings.find_prev(&new_start)
            && (prev.map_end() > new_start || new_start - prev.map_end() < STACK_GUARD_GAP)
        {
            return;
        }
        if inner.check_extra_size_fits_rlimit(growth).is_err() {
            return;
        }

        let Some((mapping, _)) = inner.remove(&old_start) else {
            return;
        };
        let mapping = mapping.expand_downwards(new_start);
        inner.insert_without_try_merge(self, mapping, None);
    }
}

/// Page fault information converted from [`CpuException`].
///
/// `TryFrom<CpuException>` should be implemented for this struct.
/// If [`CpuException`] is a page fault, `try_from` should return `Ok(PageFaultInfo)`,
/// or `Err(())` (no error information) otherwise.
///
/// [`CpuException`]: ostd::arch::cpu::context::CpuException
#[derive(Debug)]
pub(crate) struct PageFaultInfo {
    /// The virtual address where a page fault occurred.
    pub(in vmar) address: Vaddr,

    /// The [`VmPerms`] required by the memory operation that causes page fault.
    /// For example, a "store" operation may require `VmPerms::WRITE`.
    pub(in vmar) required_perms: VmPerms,

    /// Whether this page fault is forced (e.g., manually triggered by `ptrace`).
    /// A forced page fault may bypass some permission checks.
    is_forced: bool,
}

impl PageFaultInfo {
    pub(crate) fn trace_user_fault(&self, pid: u32, tid: u32) {
        let event = &crate::trace::events::mm::PAGE_FAULT_USER;
        if event.enabled() && crate::trace::records_pid(pid) {
            let write = self.required_perms.contains(VmPerms::WRITE) as u64;
            event.trace(
                pid,
                tid,
                [self.address as u64, write, 0],
                format_args!("address={:#x} write={write}", self.address),
            );
        }
    }

    /// Creates a new `PageFaultInfo`.
    pub(crate) fn new(address: Vaddr, required_perms: VmPerms) -> Self {
        Self {
            address,
            required_perms,
            is_forced: false,
        }
    }

    /// Returns whether this page fault is forced.
    pub(in vmar) fn is_forced(&self) -> bool {
        self.is_forced
    }

    /// Marks this page fault as forced.
    pub(super) fn force(mut self) -> Self {
        self.is_forced = true;
        self
    }
}

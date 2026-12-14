// SPDX-License-Identifier: MPL-2.0

use core::ops::Range;

use ostd::{mm::VmSpace, sync::RwMutexReadGuard, task::disable_preempt};

use super::{VmMapping, Vmar, VmarInner};
use crate::{
    fs::file::Permission, prelude::*, process::credentials::capabilities::CapSet,
    security::lsm::hooks as lsm_hooks,
};

impl Vmar {
    /// Finds all the mapped regions that intersect with the specified range.
    pub(crate) fn query(&self, range: Range<usize>) -> VmarQueryGuard<'_> {
        VmarQueryGuard {
            vmar: self.inner.read(),
            vm_space: self.vm_space(),
            range,
        }
    }
}

/// A guard that allows querying a [`Vmar`] for its mappings.
pub(crate) struct VmarQueryGuard<'a> {
    vmar: RwMutexReadGuard<'a, VmarInner>,
    vm_space: &'a VmSpace,
    range: Range<usize>,
}

impl VmarQueryGuard<'_> {
    /// Returns an iterator over the [`VmMapping`]s that intersect with the
    /// provided range when calling [`Vmar::query`].
    pub(crate) fn iter(&self) -> impl Iterator<Item = &VmMapping> {
        self.vmar.query(&self.range)
    }

    /// Returns whether the range is fully mapped.
    ///
    /// In other words, this method will return `false` if and only if the
    /// range contains pages that are not mapped.
    pub(crate) fn is_fully_mapped(&self) -> bool {
        let mut last_mapping_end = self.range.start;

        for mapping in self.iter() {
            if last_mapping_end < mapping.map_to_addr() {
                return false;
            }
            last_mapping_end = mapping.map_end();
        }

        last_mapping_end >= self.range.end
    }

    /// Writes one `mincore(2)` residency byte for every page in the query range.
    ///
    /// The query range must be page-aligned and match the output slice exactly.
    /// Returns the mapped prefix length in pages without faulting in any pages.
    pub(crate) fn fill_page_residency(&self, residency: &mut [u8], ctx: &Context) -> Result<usize> {
        debug_assert!(self.range.start.is_multiple_of(PAGE_SIZE));
        debug_assert!(self.range.end.is_multiple_of(PAGE_SIZE));
        debug_assert_eq!(self.range.len() / PAGE_SIZE, residency.len());

        let mut next_page_addr = self.range.start;
        let mut output_idx = 0;

        for mapping in self.iter() {
            if next_page_addr < mapping.map_to_addr() {
                break;
            }

            let mapping_end = mapping.map_end().min(self.range.end);
            let can_reveal_page_cache = can_reveal_page_cache(mapping, ctx);
            while next_page_addr < mapping_end {
                let is_present = self.vmar_is_page_present(next_page_addr)?;
                let is_resident = is_present
                    || !can_reveal_page_cache
                    || backing_page_is_resident(mapping, next_page_addr);
                residency[output_idx] = u8::from(is_resident);

                next_page_addr += PAGE_SIZE;
                output_idx += 1;
            }
        }

        Ok(output_idx)
    }

    /// Checks the actual page table, independently of the backing file cache.
    pub(crate) fn vmar_is_page_present(&self, page_addr: Vaddr) -> Result<bool> {
        let preempt_guard = disable_preempt();
        let mut cursor = self
            .vm_space
            .cursor(&preempt_guard, &(page_addr..page_addr + PAGE_SIZE))?;

        Ok(cursor.query()?.1.is_some())
    }
}

fn can_reveal_page_cache(mapping: &VmMapping, ctx: &Context) -> bool {
    let Some(inode) = mapping.inode() else {
        return true;
    };

    // CAP_FOWNER only covers files whose owner is mapped into the caller's
    // user namespace. The file's group need not have a mapping.
    inode.metadata().is_ok_and(|metadata| {
        if metadata.uid == ctx.posix_thread.credentials().fsuid() {
            return true;
        }
        let user_ns = ctx.thread_local.borrow_user_ns();
        let mapped = user_ns
            .lock_uid_map()
            .map_down(metadata.uid.into())
            .is_some();
        mapped
            && lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
                &user_ns,
                ctx.posix_thread,
                CapSet::FOWNER,
            ))
            .is_ok()
    }) || inode.check_permission(Permission::MAY_WRITE).is_ok()
}

fn backing_page_is_resident(mapping: &VmMapping, page_addr: Vaddr) -> bool {
    let Some(mapped_vmo) = mapping.vmo() else {
        return false;
    };

    let offset_in_mapping = page_addr - mapping.map_to_addr();
    let Some(vmo_offset) = mapped_vmo.offset().checked_add(offset_in_mapping) else {
        return false;
    };
    mapped_vmo.vmo().is_page_resident(vmo_offset)
}

// SPDX-License-Identifier: MPL-2.0

use ostd::{
    mm::{
        CachePolicy, HasPaddr, HasSize, PageFlags,
        tlb::TlbFlushOp,
        vm_space::{CursorMut, VmQueriedItem},
    },
    task::disable_preempt,
};

use super::{RssDelta, Vmar};
use crate::{
    prelude::*,
    process::ProcessVm,
    vm::vmar::{VmarHandle, flush_stats::Site},
};

impl Vmar {
    /// Creates a new VMAR whose content is inherited from another
    /// using copy-on-write (COW) technique.
    pub(crate) fn fork_from(vmar: &Self, child_pid: crate::process::SavedPid) -> VmarHandle {
        // Obtain the heap lock and hold it for the entire method to avoid race conditions.
        let heap_guard = vmar.process_vm.heap().lock();

        let new_vmar = VmarHandle::new(ProcessVm::fork_from(&vmar.process_vm, &heap_guard));

        {
            let inner = vmar.inner.read();
            let mut new_inner = new_vmar.inner.write();

            let mut rss_delta = RssDelta::new(&new_vmar);
            const MAX_SELECTIVE_FLUSH_PAGES: usize = 8;
            let mut protected_vas = [0usize; MAX_SELECTIVE_FLUSH_PAGES];
            let mut protected_count = 0usize;

            // Pass 1 (sleepable): clone all `VmMapping` metadata and register
            // reverse mappings while tracking the bounding VA range that needs
            // page-table copying. Reuse the held `Rmap` lock across adjacent
            // mappings of the same VMO (e.g., `.text`/`.rodata`/`.data` of an
            // ELF binary or shared library) to cut lock acquisitions ~3x.
            let mut copy_start = usize::MAX;
            let mut copy_end = 0usize;
            let mut cached_rmap: Option<(
                &crate::vm::page_cache::VmoHandle,
                MutexGuard<'_, crate::vm::vmar::Rmap>,
            )> = None;
            for vm_mapping in inner.vm_mappings.iter() {
                let vmo = vm_mapping.vmo_for_rmap();
                let same_vmo = match (vmo, &cached_rmap) {
                    (Some(v), Some((prev_v, _))) => Arc::ptr_eq(v, prev_v),
                    _ => false,
                };
                if !same_vmo {
                    cached_rmap = None;
                    if let Some(v) = vmo {
                        cached_rmap = Some((v, v.rmap().lock()));
                    }
                }
                let mut new_mapping = vm_mapping.new_fork();
                new_mapping.set_shm_owner(&child_pid);
                new_inner.insert_without_try_merge(
                    &new_vmar,
                    new_mapping,
                    cached_rmap.as_mut().map(|(_, guard)| &mut **guard),
                );

                if !vm_mapping.wipe_on_fork() && !vm_mapping.perms().is_empty() {
                    copy_start = copy_start.min(vm_mapping.map_to_addr());
                    copy_end = copy_end.max(vm_mapping.map_end());
                }
            }
            drop(cached_rmap);

            // Pass 2 (atomic): open ONE pair of page-table cursors covering
            // `[copy_start, copy_end)` instead of two per mapping (~50 walks).
            if copy_start < copy_end {
                let full_range = copy_start..copy_end;
                let preempt_guard = disable_preempt();
                let mut new_cursor = new_vmar
                    .vm_space()
                    .cursor_mut(&preempt_guard, &full_range)
                    .unwrap();
                let mut cur_cursor = vmar
                    .vm_space()
                    .cursor_mut(&preempt_guard, &full_range)
                    .unwrap();

                for vm_mapping in inner.vm_mappings.iter() {
                    if vm_mapping.wipe_on_fork() || vm_mapping.perms().is_empty() {
                        continue;
                    }
                    let base = vm_mapping.map_to_addr();
                    if cur_cursor.virt_addr() != base {
                        cur_cursor.jump(base).unwrap();
                    }
                    if new_cursor.virt_addr() != base {
                        new_cursor.jump(base).unwrap();
                    }

                    let num_copied = cow_copy_pt(
                        &mut cur_cursor,
                        &mut new_cursor,
                        vm_mapping.map_size(),
                        vm_mapping.is_device(),
                        &mut protected_vas,
                        &mut protected_count,
                    );

                    rss_delta.add(vm_mapping.rss_type(), num_copied as isize);
                }

                // Flush only the parent pages whose write permission was actually
                // revoked for COW, reusing the already-open parent cursor.
                if protected_count > 0 {
                    if protected_count <= MAX_SELECTIVE_FLUSH_PAGES {
                        for &va in &protected_vas[..protected_count] {
                            cur_cursor
                                .flusher()
                                .issue_tlb_flush(TlbFlushOp::for_single(va));
                        }
                    } else {
                        cur_cursor.flusher().issue_tlb_flush(TlbFlushOp::for_all());
                    }
                    cur_cursor.flusher().dispatch_tlb_flush();
                    Site::Fork.record();
                    cur_cursor.flusher().sync_tlb_flush();
                }
            }
        }

        new_vmar
    }
}

/// Sets mappings in the source page table as read-only to trigger COW, and
/// copies the mappings to the destination page table.
///
/// The copied range starts from `src`'s current position with the given
/// `size`. The destination range starts from `dst`'s current position.
///
/// The number of physical frames copied is returned.
fn cow_copy_pt(
    src: &mut CursorMut<'_>,
    dst: &mut CursorMut<'_>,
    size: usize,
    preserve_write: bool,
    protected_vas: &mut [Vaddr],
    protected_count: &mut usize,
) -> usize {
    let start_va = src.virt_addr();
    let end_va = start_va + size;
    let mut remain_size = size;

    let mut num_copied = 0;
    let mut cached_iomem: Option<ostd::io::IoMem> = None;

    let op = |flags: &mut PageFlags, _cache: &mut CachePolicy| {
        *flags -= PageFlags::W;
    };

    while let Some(mapped_va) = src.find_next(remain_size) {
        let (va, Some(item)) = src.query().unwrap() else {
            panic!("Found mapped page but query failed");
        };
        debug_assert_eq!(mapped_va, va.start);

        match item {
            VmQueriedItem::MappedRam { frame, mut prop } => {
                let frame = (*frame).clone();

                if preserve_write || !prop.flags.contains(PageFlags::W) {
                    // Device RAM mappings (e.g. GPU PMR buffers mapped via
                    // `MapHandle::map_frame`) are shared hardware backing memory
                    // and never use COW; already read-only pages (`.text`,
                    // `.rodata`, shared libraries) already lack `PageFlags::W`,
                    // so we skip the redundant parent PTE write.
                    if dst.virt_addr() != mapped_va {
                        dst.jump(mapped_va).unwrap();
                    }
                    dst.map(frame, prop);
                    num_copied += 1;

                    let next_va = mapped_va + PAGE_SIZE;
                    if next_va == end_va {
                        break;
                    }
                    src.jump(next_va).unwrap();
                } else {
                    src.protect_next(end_va - mapped_va, op).unwrap();
                    if *protected_count < protected_vas.len() {
                        protected_vas[*protected_count] = mapped_va;
                    }
                    *protected_count += 1;

                    if dst.virt_addr() != mapped_va {
                        dst.jump(mapped_va).unwrap();
                    }
                    op(&mut prop.flags, &mut prop.cache);
                    dst.map(frame, prop);

                    num_copied += 1;
                }
            }
            VmQueriedItem::MappedIoMem { paddr, prop } => {
                // Fast path: reuse the previously matched `IoMem` instead of
                // linearly scanning `src.iomems` on every 4 KiB page.
                let (iomem, start_offset) = match cached_iomem.as_ref() {
                    Some(prev) if paddr >= prev.paddr() && paddr < prev.paddr() + prev.size() => {
                        (prev.clone(), paddr - prev.paddr())
                    }
                    _ => {
                        let (found, off) = src.find_iomem_by_paddr(paddr).unwrap();
                        cached_iomem = Some(found.clone());
                        (found, off)
                    }
                };
                // Coalesce contiguous pages belonging to the same `IoMem` and
                // `PageProperty` into a single `dst.map_iomem` call so `fork()`
                // stays O(runs) rather than O(pages * iomems) under `disable_preempt`.
                let iomem_end = iomem.paddr() + iomem.size();
                let mut run_len = PAGE_SIZE;
                let mut next_va = mapped_va + PAGE_SIZE;
                let mut expected_paddr = paddr + PAGE_SIZE;
                while next_va < end_va && expected_paddr < iomem_end {
                    src.jump(next_va).unwrap();
                    match src.query().unwrap() {
                        (
                            _,
                            Some(VmQueriedItem::MappedIoMem {
                                paddr: np,
                                prop: nprop,
                            }),
                        ) if np == expected_paddr && nprop == prop => {
                            run_len += PAGE_SIZE;
                            next_va += PAGE_SIZE;
                            expected_paddr += PAGE_SIZE;
                        }
                        _ => break,
                    }
                }
                if dst.virt_addr() != mapped_va {
                    dst.jump(mapped_va).unwrap();
                }
                dst.map_iomem(iomem, prop, run_len, start_offset);

                if next_va == end_va {
                    break;
                }
                if src.virt_addr() != next_va {
                    src.jump(next_va).unwrap();
                }
            }
        }

        remain_size = end_va - src.virt_addr();
    }

    num_copied
}

#[cfg(ktest)]
mod test {
    use ostd::{
        io::IoMem,
        mm::{FrameAllocOptions, PageProperty, VmSpace},
        prelude::*,
    };

    use super::*;

    // Check permissions independently of accessed and dirty bits, which RISC-V
    // may set when constructing the PTE even before the first access.
    #[ktest]
    fn cow_copy_pt_basic() {
        let vm_space = VmSpace::new();
        let map_range = PAGE_SIZE..(PAGE_SIZE * 2);
        let cow_range = 0..PAGE_SIZE * 512 * 512;
        let page_property = PageProperty::new_user(PageFlags::RW, CachePolicy::Writeback);
        let preempt_guard = disable_preempt();

        // Allocates and maps a frame.
        let frame = FrameAllocOptions::default().alloc_frame().unwrap();
        let paddr = frame.paddr();
        let frame_clone_for_assert = frame.clone();

        vm_space
            .cursor_mut(&preempt_guard, &map_range)
            .unwrap()
            .map(frame.into(), page_property); // Original frame moved here

        // Confirms the initial mapping.
        assert!(matches!(
            vm_space.cursor(&preempt_guard, &map_range).unwrap().query().unwrap(),
            (va, Some(VmQueriedItem::MappedRam { frame, prop }))  if va.start == map_range.start && frame.paddr() == paddr && prop.flags & PageFlags::RWX == PageFlags::RW
        ));

        // Creates a child page table with copy-on-write protection.
        let child_space = VmSpace::new();
        {
            let mut child_cursor = child_space.cursor_mut(&preempt_guard, &cow_range).unwrap();
            let mut parent_cursor = vm_space.cursor_mut(&preempt_guard, &cow_range).unwrap();
            let mut protected_vas = [0usize; 4];
            let mut protected_count = 0;
            let num_copied = cow_copy_pt(
                &mut parent_cursor,
                &mut child_cursor,
                cow_range.len(),
                false,
                &mut protected_vas,
                &mut protected_count,
            );
            assert_eq!(num_copied, 1); // Only one page should be copied
            assert_eq!(protected_count, 1);
        };

        // Confirms that parent and child VAs map to the same physical address.
        {
            let child_map_frame_addr = {
                let mut cursor = child_space.cursor(&preempt_guard, &map_range).unwrap();
                let (_, Some(VmQueriedItem::MappedRam { frame, prop })) = cursor.query().unwrap()
                else {
                    panic!("Child mapping query failed");
                };
                assert_eq!(prop.flags & PageFlags::RWX, PageFlags::R);
                frame.paddr()
            };
            let parent_map_frame_addr = {
                let mut cursor = vm_space.cursor(&preempt_guard, &map_range).unwrap();
                let (_, Some(VmQueriedItem::MappedRam { frame, prop })) = cursor.query().unwrap()
                else {
                    panic!("Parent mapping query failed");
                };
                assert_eq!(prop.flags & PageFlags::RWX, PageFlags::R);
                frame.paddr()
            };
            assert_eq!(child_map_frame_addr, parent_map_frame_addr);
            assert_eq!(child_map_frame_addr, paddr);
        }

        // Unmaps the range from the parent.
        vm_space
            .cursor_mut(&preempt_guard, &map_range)
            .unwrap()
            .unmap(map_range.len());

        // Confirms that the child VA remains mapped.
        assert!(matches!(
            child_space.cursor(&preempt_guard, &map_range).unwrap().query().unwrap(),
            (va, Some(VmQueriedItem::MappedRam { frame, prop }))  if va.start == map_range.start && frame.paddr() == paddr && prop.flags & PageFlags::RWX == PageFlags::R
        ));

        // Creates a sibling page table (from the now-modified parent).
        let sibling_space = VmSpace::new();
        {
            let mut sibling_cursor = sibling_space
                .cursor_mut(&preempt_guard, &cow_range)
                .unwrap();
            let mut parent_cursor = vm_space.cursor_mut(&preempt_guard, &cow_range).unwrap();
            let mut protected_vas = [0usize; 4];
            let mut protected_count = 0;
            let num_copied = cow_copy_pt(
                &mut parent_cursor,
                &mut sibling_cursor,
                cow_range.len(),
                false,
                &mut protected_vas,
                &mut protected_count,
            );
            assert_eq!(num_copied, 0); // No pages should be copied
            assert_eq!(protected_count, 0);
        }

        // Verifies that the sibling is unmapped as it was created after the parent unmapped the range.
        assert!(matches!(
            sibling_space
                .cursor(&preempt_guard, &map_range)
                .unwrap()
                .query()
                .unwrap(),
            (_, None)
        ));

        // Drops the parent page table.
        drop(vm_space);

        // Confirms that the child VA remains mapped after the parent is dropped.
        assert!(matches!(
            child_space.cursor(&preempt_guard, &map_range).unwrap().query().unwrap(),
            (va, Some(VmQueriedItem::MappedRam { frame, prop }))  if va.start == map_range.start && frame.paddr() == paddr && prop.flags & PageFlags::RWX == PageFlags::R
        ));

        // Unmaps the range from the child.
        child_space
            .cursor_mut(&preempt_guard, &map_range)
            .unwrap()
            .unmap(map_range.len());

        // Maps the range in the sibling using the third clone.
        sibling_space
            .cursor_mut(&preempt_guard, &map_range)
            .unwrap()
            .map(frame_clone_for_assert.into(), page_property);

        // Confirms that the sibling mapping points back to the original frame's physical address.
        assert!(matches!(
            sibling_space.cursor(&preempt_guard, &map_range).unwrap().query().unwrap(),
            (va, Some(VmQueriedItem::MappedRam { frame, prop }))  if va.start == map_range.start && frame.paddr() == paddr && prop.flags & PageFlags::RWX == PageFlags::RW
        ));

        // Confirms that the child remains unmapped.
        assert!(matches!(
            child_space
                .cursor(&preempt_guard, &map_range)
                .unwrap()
                .query()
                .unwrap(),
            (_, None)
        ));
    }

    #[ktest]
    fn cow_copy_pt_iomem() {
        /// A very large address (1TiB) beyond typical physical memory for testing.
        const IOMEM_PADDR: usize = 0x100_000_000_000;

        let vm_space = VmSpace::new();
        let map_range = PAGE_SIZE..(PAGE_SIZE * 2);
        let cow_range = map_range.clone();
        let page_property = PageProperty::new_user(PageFlags::RW, CachePolicy::Uncacheable);
        let preempt_guard = disable_preempt();

        // Creates and maps an `IoMem` instead of a frame.
        let iomem = IoMem::acquire(IOMEM_PADDR..IOMEM_PADDR + PAGE_SIZE)
            .expect("Failed to acquire `IoMem` for testing");
        let iomem_clone_for_assert = iomem.clone();

        vm_space
            .cursor_mut(&preempt_guard, &map_range)
            .unwrap()
            .map_iomem(iomem.clone(), page_property, PAGE_SIZE, 0);

        // Confirms the initial mapping.
        assert!(matches!(
            vm_space.cursor(&preempt_guard, &map_range).unwrap().query().unwrap(),
            (va, Some(VmQueriedItem::MappedIoMem { paddr, prop }))  if va.start == map_range.start && paddr == IOMEM_PADDR && prop.flags & PageFlags::RWX == PageFlags::RW
        ));

        // Creates a child page table with copy-on-write protection.
        let child_space = VmSpace::new();
        {
            let mut child_cursor = child_space.cursor_mut(&preempt_guard, &cow_range).unwrap();
            let mut parent_cursor = vm_space.cursor_mut(&preempt_guard, &cow_range).unwrap();
            let mut protected_vas = [0usize; 4];
            let mut protected_count = 0;
            let num_copied = cow_copy_pt(
                &mut parent_cursor,
                &mut child_cursor,
                cow_range.len(),
                false,
                &mut protected_vas,
                &mut protected_count,
            );
            assert_eq!(num_copied, 0); // `IoMem` pages are not "copied" in the same sense as RAM pages.
            assert_eq!(protected_count, 0);
        };

        // Confirms that parent and child VAs map to the same physical address.
        {
            let child_map_paddr = {
                let (_, Some(VmQueriedItem::MappedIoMem { paddr, .. })) = child_space
                    .cursor(&preempt_guard, &map_range)
                    .unwrap()
                    .query()
                    .unwrap()
                else {
                    panic!("Child mapping query failed");
                };
                paddr
            };
            let parent_map_paddr = {
                let (_, Some(VmQueriedItem::MappedIoMem { paddr, .. })) = vm_space
                    .cursor(&preempt_guard, &map_range)
                    .unwrap()
                    .query()
                    .unwrap()
                else {
                    panic!("Parent mapping query failed");
                };
                paddr
            };
            assert_eq!(child_map_paddr, parent_map_paddr);
            assert_eq!(child_map_paddr, IOMEM_PADDR);
        }

        // Unmaps the range from the parent.
        vm_space
            .cursor_mut(&preempt_guard, &map_range)
            .unwrap()
            .unmap(map_range.len());

        // Confirms that the child VA remains mapped.
        assert!(matches!(
            child_space.cursor(&preempt_guard, &map_range).unwrap().query().unwrap(),
            (va, Some(VmQueriedItem::MappedIoMem { paddr, prop }))  if va.start == map_range.start && paddr == IOMEM_PADDR && prop.flags & PageFlags::RWX == PageFlags::RW
        ));

        // Creates a sibling page table (from the now-modified parent).
        let sibling_space = VmSpace::new();
        {
            let mut sibling_cursor = sibling_space
                .cursor_mut(&preempt_guard, &cow_range)
                .unwrap();
            let mut parent_cursor = vm_space.cursor_mut(&preempt_guard, &cow_range).unwrap();
            let mut protected_vas = [0usize; 4];
            let mut protected_count = 0;
            let num_copied = cow_copy_pt(
                &mut parent_cursor,
                &mut sibling_cursor,
                cow_range.len(),
                false,
                &mut protected_vas,
                &mut protected_count,
            );
            assert_eq!(num_copied, 0); // No pages should be copied
            assert_eq!(protected_count, 0);
        }

        // Verifies that the sibling is unmapped as it was created after the parent unmapped the range.
        assert!(matches!(
            sibling_space
                .cursor(&preempt_guard, &map_range)
                .unwrap()
                .query()
                .unwrap(),
            (_, None)
        ));

        // Drops the parent page table.
        drop(vm_space);

        // Confirms that the child VA remains mapped after the parent is dropped.
        assert!(matches!(
            child_space.cursor(&preempt_guard, &map_range).unwrap().query().unwrap(),
            (va, Some(VmQueriedItem::MappedIoMem { paddr, prop }))  if va.start == map_range.start && paddr == IOMEM_PADDR && prop.flags & PageFlags::RWX == PageFlags::RW
        ));

        // Unmaps the range from the child.
        child_space
            .cursor_mut(&preempt_guard, &map_range)
            .unwrap()
            .unmap(map_range.len());

        // Maps the range in the sibling using the cloned IoMem.
        sibling_space
            .cursor_mut(&preempt_guard, &map_range)
            .unwrap()
            .map_iomem(iomem_clone_for_assert, page_property, PAGE_SIZE, 0);

        // Confirms that the sibling mapping points back to the original `IoMem`'s physical address.
        assert!(matches!(
            sibling_space.cursor(&preempt_guard, &map_range).unwrap().query().unwrap(),
            (va, Some(VmQueriedItem::MappedIoMem { paddr, prop }))  if va.start == map_range.start && paddr == IOMEM_PADDR && prop.flags & PageFlags::RWX == PageFlags::RW
        ));

        // Confirms that the child remains unmapped.
        assert!(matches!(
            child_space
                .cursor(&preempt_guard, &map_range)
                .unwrap()
                .query()
                .unwrap(),
            (_, None)
        ));
    }
}

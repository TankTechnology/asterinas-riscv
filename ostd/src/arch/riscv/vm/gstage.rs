// SPDX-License-Identifier: MPL-2.0

//! RISC-V G-stage (Sv39x4) second-stage page table for hardware virtualization.

use alloc::{collections::BTreeMap, vec::Vec};
use core::arch::asm;

use crate::{
    Error, Result,
    cpu::{CpuSet, PinCurrentCpu},
    mm::{
        Frame, FrameAllocOptions, HasPaddr, PAGE_SIZE, Paddr, Segment, UFrame, VmIo, paddr_to_vaddr,
    },
    smp::inter_processor_call,
    sync::SpinLock,
    task::disable_preempt,
};

/// Maximum Sv39x4 guest physical address (41-bit GPA space = 2 TiB).
pub const GSTAGE_MAX_GPA: usize = 1usize << 41;

/// `hgatp` mode value for Sv39x4 (bits `[63:60] = 8`).
const HGATP_MODE_SV39X4: usize = 8usize << 60;

/// Sv39x4 root page table size (16 KiB = 4 contiguous 4 KiB pages, 16 KiB aligned).
const ROOT_ALIGN: usize = 4 * PAGE_SIZE;

// RISC-V page table entry bits.
const PTE_V: usize = 1 << 0;
const PTE_R: usize = 1 << 1;
const PTE_W: usize = 1 << 2;
const PTE_X: usize = 1 << 3;
/// G-stage leaf PTEs MUST have `U` set; hardware checks guest accesses as U-mode.
const PTE_U: usize = 1 << 4;
const PTE_A: usize = 1 << 6;
const PTE_D: usize = 1 << 7;

/// Executes `hfence.gvma zero, zero` on the local hart.
///
/// # Safety
///
/// The caller must ensure the RISC-V H-extension is present on this hart.
#[inline]
pub(super) unsafe fn hfence_gvma_local() {
    // SAFETY: `0x62000073` is the exact encoding of `hfence.gvma zero, zero`.
    // The caller guarantees the H-extension is supported.
    unsafe {
        asm!(".word 0x62000073", options(nostack, preserves_flags));
    }
}

/// Executes `hfence.vvma zero, zero` on the local hart.
///
/// # Safety
///
/// The caller must ensure the RISC-V H-extension is present on this hart.
#[inline]
pub(super) unsafe fn hfence_vvma_local() {
    // SAFETY: `0x22000073` is the exact encoding of `hfence.vvma zero, zero`.
    // The caller guarantees the H-extension is supported.
    unsafe {
        asm!(".word 0x22000073", options(nostack, preserves_flags));
    }
}

/// Flushes G-stage TLB entries across all online harts.
fn hfence_gvma_all_cpus() {
    let preempt_guard = disable_preempt();
    let cur = preempt_guard.current_cpu();
    let mut others = CpuSet::new_full();
    others.remove(cur);

    // SAFETY: `GStageSpace` can only be constructed when H-extension is present.
    unsafe {
        hfence_gvma_local();
    }
    if !others.is_empty() {
        inter_processor_call(&others, || {
            // SAFETY: H-extension is global across all usable harts.
            unsafe {
                hfence_gvma_local();
            }
        });
    }
}

struct GStageInner {
    /// Intermediate L1/L0 page table frames owned by this G-stage table.
    pt_frames: Vec<Frame<()>>,
    /// Pinned guest backing frames keyed by page-aligned GPA.
    mapped_frames: BTreeMap<usize, UFrame>,
}

/// RISC-V Sv39x4 G-stage address space.
///
/// Maps 4 KiB guest physical pages to pinned host [`UFrame`]s.
pub struct GStageSpace {
    /// Backing contiguous segment (7 pages) guaranteeing a 16 KiB-aligned 4-page root.
    _root_seg: Segment<()>,
    /// 16 KiB-aligned physical address of the Sv39x4 root page table.
    root_paddr: Paddr,
    inner: SpinLock<GStageInner>,
}

impl GStageSpace {
    /// Creates an empty Sv39x4 G-stage page table.
    pub fn new() -> Result<Self> {
        if !super::is_supported() {
            return Err(Error::NotEnoughResources);
        }

        // Allocate 7 contiguous zeroed pages so we always have a 16 KiB-aligned
        // 4-page sub-range inside the segment.
        let root_seg = FrameAllocOptions::new().zeroed(true).alloc_segment(7)?;
        let base = root_seg.paddr();
        let root_paddr = (base + ROOT_ALIGN - 1) & !(ROOT_ALIGN - 1);
        debug_assert!(root_paddr + ROOT_ALIGN <= base + 7 * PAGE_SIZE);

        Ok(Self {
            _root_seg: root_seg,
            root_paddr,
            inner: SpinLock::new(GStageInner {
                pt_frames: Vec::new(),
                mapped_frames: BTreeMap::new(),
            }),
        })
    }

    /// Returns the `hgatp` CSR value for this G-stage page table (Sv39x4, VMID=0).
    #[inline]
    pub fn hgatp_value(&self) -> usize {
        HGATP_MODE_SV39X4 | (self.root_paddr >> 12)
    }

    /// Maps a single 4 KiB guest physical page to `frame`.
    pub fn map_page(
        &self,
        gpa: usize,
        frame: UFrame,
        writable: bool,
        executable: bool,
    ) -> Result<()> {
        if !gpa.is_multiple_of(PAGE_SIZE) || gpa >= GSTAGE_MAX_GPA {
            return Err(Error::InvalidArgs);
        }

        let vpn2 = (gpa >> 30) & 0x7ff; // 11 bits -> 0..2048 entries in 16 KiB root
        let vpn1 = (gpa >> 21) & 0x1ff; // 9 bits -> 0..512 entries in 4 KiB L1
        let vpn0 = (gpa >> 12) & 0x1ff; // 9 bits -> 0..512 entries in 4 KiB L0

        let frame_paddr = frame.paddr();
        let mut leaf_pte = ((frame_paddr >> 12) << 10) | PTE_V | PTE_R | PTE_U | PTE_A;
        if writable {
            leaf_pte |= PTE_W | PTE_D;
        }
        if executable {
            leaf_pte |= PTE_X;
        }

        let replaced = {
            let mut inner = self.inner.lock();

            let l1_paddr = Self::ensure_next_table(self.root_paddr, vpn2, &mut inner.pt_frames)?;
            let l0_paddr = Self::ensure_next_table(l1_paddr, vpn1, &mut inner.pt_frames)?;

            // SAFETY: `l0_paddr` is a valid 4 KiB page table owned by `self` and
            // exclusively mutated under `self.inner`.
            let l0_ptr = paddr_to_vaddr(l0_paddr) as *mut usize;
            unsafe {
                l0_ptr.add(vpn0).write_volatile(leaf_pte);
            }

            inner.mapped_frames.insert(gpa, frame)
        };

        if replaced.is_some() {
            hfence_gvma_all_cpus();
        } else {
            // SAFETY: `GStageSpace` guarantees H-extension is present.
            unsafe {
                hfence_gvma_local();
            }
        }
        drop(replaced);

        Ok(())
    }

    /// Unmaps all pages in `[gpa_start, gpa_start + size)`.
    pub fn unmap_range(&self, gpa_start: usize, size: usize) {
        if size == 0 {
            return;
        }
        let start = gpa_start & !(PAGE_SIZE - 1);
        let end = gpa_start
            .saturating_add(size)
            .min(GSTAGE_MAX_GPA);

        let removed: Vec<UFrame> = {
            let mut inner = self.inner.lock();
            let keys: Vec<usize> = inner
                .mapped_frames
                .range(start..end)
                .map(|(&k, _)| k)
                .collect();
            let mut frames = Vec::with_capacity(keys.len());
            for gpa in keys {
                self.clear_leaf_pte_locked(gpa);
                if let Some(f) = inner.mapped_frames.remove(&gpa) {
                    frames.push(f);
                }
            }
            frames
        };

        if !removed.is_empty() {
            hfence_gvma_all_cpus();
            drop(removed);
        }
    }

    /// Write-protects all currently mapped pages in `[gpa_start, gpa_start + size)`.
    ///
    /// Clears `PTE_W` and `PTE_D` on existing leaf PTEs without unmapping their
    /// pinned [`UFrame`]s, then flushes G-stage TLBs across all harts if any PTE
    /// was modified. Returns the number of pages whose write permission was cleared.
    pub fn write_protect_range(&self, gpa_start: usize, size: usize) -> usize {
        if size == 0 {
            return 0;
        }
        let start = gpa_start & !(PAGE_SIZE - 1);
        let end = gpa_start.saturating_add(size).min(GSTAGE_MAX_GPA);

        let protected = {
            let inner = self.inner.lock();
            let mut count = 0usize;
            for (&gpa, _) in inner.mapped_frames.range(start..end) {
                if self.update_leaf_writable_locked(gpa, false) {
                    count += 1;
                }
            }
            count
        };

        if protected > 0 {
            hfence_gvma_all_cpus();
        }
        protected
    }

    /// Write-protects a batch of specific page-aligned GPAs with a single global
    /// G-stage TLB flush.
    pub fn write_protect_pages(&self, gpas: &[usize]) -> usize {
        if gpas.is_empty() {
            return 0;
        }
        let protected = {
            let inner = self.inner.lock();
            let mut count = 0usize;
            for &gpa in gpas {
                let page_gpa = gpa & !(PAGE_SIZE - 1);
                if inner.mapped_frames.contains_key(&page_gpa)
                    && self.update_leaf_writable_locked(page_gpa, false)
                {
                    count += 1;
                }
            }
            count
        };

        if protected > 0 {
            hfence_gvma_all_cpus();
        }
        protected
    }

    /// Marks an already-mapped guest physical page as writable (`PTE_W | PTE_D`).
    ///
    /// Returns `true` if the page was already mapped in G-stage (and is now writable),
    /// or `false` if the page is not yet mapped and must be demand-paged.
    pub fn mark_writable(&self, gpa: usize) -> bool {
        let page_gpa = gpa & !(PAGE_SIZE - 1);
        let mapped = {
            let inner = self.inner.lock();
            if !inner.mapped_frames.contains_key(&page_gpa) {
                false
            } else {
                self.update_leaf_writable_locked(page_gpa, true);
                true
            }
        };

        if mapped {
            // SAFETY: `GStageSpace` guarantees H-extension is present.
            // Relaxing RO -> RW only requires invalidating the local hart's TLB;
            // any peer hart with a stale RO TLB entry will re-fault and execute
            // `hfence_gvma_local()` on itself.
            unsafe {
                hfence_gvma_local();
            }
        }
        mapped
    }

    /// Looks up the pinned host [`UFrame`] for the page containing `gpa`.
    pub fn translate(&self, gpa: usize) -> Option<UFrame> {
        let page_gpa = gpa & !(PAGE_SIZE - 1);
        self.inner.lock().mapped_frames.get(&page_gpa).cloned()
    }

    /// Reads bytes from guest physical memory starting at `gpa`.
    pub fn read_bytes(&self, mut gpa: usize, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let page_off = gpa & (PAGE_SIZE - 1);
            let chunk = buf.len().min(PAGE_SIZE - page_off);
            let frame = self.translate(gpa).ok_or(Error::PageFault)?;
            frame.read_bytes(page_off, &mut buf[..chunk])?;
            gpa += chunk;
            buf = &mut buf[chunk..];
        }
        Ok(())
    }

    /// Writes bytes to guest physical memory starting at `gpa`.
    pub fn write_bytes(&self, mut gpa: usize, mut buf: &[u8]) -> Result<()> {
        while !buf.is_empty() {
            let page_off = gpa & (PAGE_SIZE - 1);
            let chunk = buf.len().min(PAGE_SIZE - page_off);
            let frame = self.translate(gpa).ok_or(Error::PageFault)?;
            frame.write_bytes(page_off, &buf[..chunk])?;
            gpa += chunk;
            buf = &buf[chunk..];
        }
        Ok(())
    }

    fn ensure_next_table(
        table_paddr: Paddr,
        index: usize,
        pt_frames: &mut Vec<Frame<()>>,
    ) -> Result<Paddr> {
        // SAFETY: `table_paddr` is an owned page table frame, mutated under lock.
        let entry_ptr = (paddr_to_vaddr(table_paddr) as *mut usize).wrapping_add(index);
        let pte = unsafe { entry_ptr.read_volatile() };
        if (pte & PTE_V) != 0 {
            return Ok(((pte >> 10) & 0xfff_ffff_ffff) << 12);
        }

        let new_frame = FrameAllocOptions::new().zeroed(true).alloc_frame()?;
        let new_paddr = new_frame.paddr();
        let new_pte = ((new_paddr >> 12) << 10) | PTE_V;
        // SAFETY: `new_frame` is zero-initialized and pushed into `pt_frames`
        // so it lives as long as `self`.
        unsafe {
            entry_ptr.write_volatile(new_pte);
        }
        pt_frames.push(new_frame);
        Ok(new_paddr)
    }

    fn clear_leaf_pte_locked(&self, gpa: usize) {
        let vpn2 = (gpa >> 30) & 0x7ff;
        let vpn1 = (gpa >> 21) & 0x1ff;
        let vpn0 = (gpa >> 12) & 0x1ff;

        // SAFETY: Traversing owned page table frames under lock.
        unsafe {
            let pte2 = (paddr_to_vaddr(self.root_paddr) as *const usize)
                .add(vpn2)
                .read_volatile();
            if (pte2 & PTE_V) == 0 {
                return;
            }
            let l1_paddr = ((pte2 >> 10) & 0xfff_ffff_ffff) << 12;
            let pte1 = (paddr_to_vaddr(l1_paddr) as *const usize)
                .add(vpn1)
                .read_volatile();
            if (pte1 & PTE_V) == 0 {
                return;
            }
            let l0_paddr = ((pte1 >> 10) & 0xfff_ffff_ffff) << 12;
            (paddr_to_vaddr(l0_paddr) as *mut usize)
                .add(vpn0)
                .write_volatile(0);
        }
    }

    /// Updates `PTE_W | PTE_D` on an existing leaf PTE. Returns `true` if the PTE
    /// existed and its writable state changed.
    fn update_leaf_writable_locked(&self, gpa: usize, writable: bool) -> bool {
        let vpn2 = (gpa >> 30) & 0x7ff;
        let vpn1 = (gpa >> 21) & 0x1ff;
        let vpn0 = (gpa >> 12) & 0x1ff;

        // SAFETY: Traversing owned page table frames under `self.inner` lock.
        unsafe {
            let pte2 = (paddr_to_vaddr(self.root_paddr) as *const usize)
                .add(vpn2)
                .read_volatile();
            if (pte2 & PTE_V) == 0 {
                return false;
            }
            let l1_paddr = ((pte2 >> 10) & 0xfff_ffff_ffff) << 12;
            let pte1 = (paddr_to_vaddr(l1_paddr) as *const usize)
                .add(vpn1)
                .read_volatile();
            if (pte1 & PTE_V) == 0 {
                return false;
            }
            let l0_paddr = ((pte1 >> 10) & 0xfff_ffff_ffff) << 12;
            let leaf_ptr = (paddr_to_vaddr(l0_paddr) as *mut usize).add(vpn0);
            let old_pte = leaf_ptr.read_volatile();
            if (old_pte & PTE_V) == 0 {
                return false;
            }
            let new_pte = if writable {
                old_pte | PTE_W | PTE_D
            } else {
                old_pte & !(PTE_W | PTE_D)
            };
            if new_pte != old_pte {
                leaf_ptr.write_volatile(new_pte);
                true
            } else {
                false
            }
        }
    }
}

impl Drop for GStageSpace {
    fn drop(&mut self) {
        hfence_gvma_all_cpus();
    }
}

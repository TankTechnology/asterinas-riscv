// SPDX-License-Identifier: MPL-2.0

use core::ops::Range;

use spin::Once;
pub(crate) use util::{
    __atomic_cmpxchg_fallible, __atomic_load_fallible, __memcpy_fallible, __memset_fallible,
    __riscv_zero_frame,
};

use crate::{
    Error, Result,
    arch::{
        boot::smp::usable_harts,
        cpu::extension::{IsaExtensions, has_extensions},
    },
    io::IoMem,
    mm::{
        PAGE_SIZE, Paddr, PagingConstsTrait, PagingLevel, PodOnce, Vaddr,
        dma::{DmaDirection, ToDevice},
        page_prop::{
            CachePolicy, PageFlags, PageProperty, PageTableFlags, PrivilegedPageFlags as PrivFlags,
        },
        page_table::{PteScalar, PteTrait},
    },
};

mod eic7700_cache;
mod util;

pub(super) fn init_platform_cache(io_mem_builder: &crate::io::IoMemAllocatorBuilder) {
    eic7700_cache::init(io_mem_builder);
}

fn is_qemu_virt_platform() -> bool {
    crate::arch::boot::DEVICE_TREE
        .get()
        .and_then(|fdt| fdt.find_node("/"))
        .and_then(|root| root.compatible())
        .is_some_and(|compat| compat.all().any(|c| c == "riscv-virtio"))
}

pub(crate) fn sync_io_mem_to_device(
    physical_range: Range<Paddr>,
    virtual_range: Range<Vaddr>,
    cache_policy: CachePolicy,
) -> Result<()> {
    if matches!(
        cache_policy,
        CachePolicy::Uncacheable | CachePolicy::WriteCombining
    ) && (has_extensions(IsaExtensions::SVPBMT) || is_qemu_virt_platform())
    {
        crate::arch::device::io_mem::fence();
        return Ok(());
    }

    if has_extensions(IsaExtensions::ZICBOM) {
        // SAFETY: The caller supplies the mapped virtual range corresponding to
        // the I/O memory being synchronized, and Zicbom was detected above.
        unsafe { sync_dma_range::<ToDevice>(virtual_range) };
        return Ok(());
    }

    eic7700_cache::sync_to_device(physical_range)
}

pub(crate) fn sync_platform_dram_to_device(physical_range: Range<Paddr>) -> Result<()> {
    if !eic7700_cache::has_uncached_dram_alias() {
        return Ok(());
    }
    eic7700_cache::sync_to_device(physical_range)
}

pub(crate) fn sync_platform_dram_rect_to_device(
    first_row_start: Paddr,
    pitch: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<()> {
    if !eic7700_cache::has_uncached_dram_alias() {
        return Ok(());
    }
    eic7700_cache::sync_rect_to_device(first_row_start, pitch, row_bytes, rows)
}

pub(crate) fn map_platform_uncached_dram_alias(
    physical_range: Range<Paddr>,
) -> Result<Option<IoMem>> {
    if !eic7700_cache::has_uncached_dram_alias() {
        return Ok(None);
    }
    eic7700_cache::sync_to_device(physical_range.clone())?;
    map_eic7700_uncached_dram_alias(physical_range)
}

pub(crate) fn sync_eic7700_dram_to_device(physical_range: Range<Paddr>) -> Result<()> {
    eic7700_cache::sync_to_device(physical_range)
}

pub(crate) fn sync_eic7700_dram_rect_to_device(
    first_row_start: Paddr,
    pitch: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<()> {
    eic7700_cache::sync_rect_to_device(first_row_start, pitch, row_bytes, rows)
}

pub(crate) fn has_uncached_dram_alias() -> bool {
    eic7700_cache::has_uncached_dram_alias()
}

/// Maps an already-cleaned EIC7700 Die 0 DRAM range through the hardware
/// non-cacheable DRAM alias (`0xc0_0000_0000..0xc4_0000_0000`).
///
/// Returns `Ok(None)` on non-EIC7700 platforms. The caller must ensure that
/// any prior cacheable CPU writes to `physical_range` have already been cleaned
/// to DRAM and that the backing physical frames stay allocated for the entire
/// lifetime of the returned [`IoMem`].
pub(crate) fn map_eic7700_uncached_dram_alias(
    physical_range: Range<Paddr>,
) -> Result<Option<IoMem>> {
    if !eic7700_cache::has_uncached_dram_alias() {
        return Ok(None);
    }
    let alias_range =
        eic7700_cache::uncached_alias_range(physical_range).ok_or(Error::InvalidArgs)?;

    // SAFETY: `alias_range` is the checked EIC7700 non-cacheable system-port
    // view of a validated Die 0 DRAM range whose backing frames remain pinned
    // by the caller.
    Ok(Some(unsafe {
        IoMem::new(alias_range, PageFlags::RW, CachePolicy::Uncacheable)
    }))
}

pub(crate) const fn non_coherent_dma_cache_policy() -> CachePolicy {
    // Svpbmt distinguishes ordinary non-cacheable main memory (PBMT_NC)
    // from strongly ordered MMIO (PBMT_IO). The RISC-V page-table backend
    // uses WriteCombining as its lossless representation of PBMT_NC.
    CachePolicy::WriteCombining
}

pub(crate) fn create_uncached_dma_alias(physical_range: Range<Paddr>) -> Result<Option<IoMem>> {
    use eic7700_cache::UncachedDmaPath;

    let path = eic7700_cache::select_uncached_dma_path(
        has_extensions(IsaExtensions::SVPBMT) || is_qemu_virt_platform(),
        eic7700_cache::has_uncached_dram_alias(),
    )
    .ok_or(Error::AccessDenied)?;

    match path {
        UncachedDmaPath::PageBased => Ok(None),
        UncachedDmaPath::PlatformAlias => {
            eic7700_cache::sync_to_device(physical_range.clone())?;
            let alias_range =
                eic7700_cache::uncached_alias_range(physical_range).ok_or(Error::InvalidArgs)?;

            // SAFETY: `alias_range` is the checked EIC7700 non-cacheable
            // system-port view of the allocated Die 0 DRAM range.
            Ok(Some(unsafe {
                IoMem::new(alias_range, PageFlags::RW, CachePolicy::Uncacheable)
            }))
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PagingConsts {}

#[cfg(not(feature = "riscv_sv39_mode"))]
impl PagingConstsTrait for PagingConsts {
    const BASE_PAGE_SIZE: usize = 4096;
    const NR_LEVELS: PagingLevel = 4;
    const ADDRESS_WIDTH: usize = 48;
    const VA_SIGN_EXT: bool = true;
    const HIGHEST_TRANSLATION_LEVEL: PagingLevel = 4;
    const PTE_SIZE: usize = size_of::<PageTableEntry>();
}

#[cfg(feature = "riscv_sv39_mode")]
impl PagingConstsTrait for PagingConsts {
    const BASE_PAGE_SIZE: usize = 4096;
    const NR_LEVELS: PagingLevel = 3;
    const ADDRESS_WIDTH: usize = 39;
    const VA_SIGN_EXT: bool = true;
    const HIGHEST_TRANSLATION_LEVEL: PagingLevel = 2;
    const PTE_SIZE: usize = size_of::<PageTableEntry>();
}

bitflags::bitflags! {
    /// Possible flags for a page table entry.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct PteFlags: usize {
        /// Specifies whether the mapped frame or page table is valid.
        const VALID      = 1 << 0;
        /// Controls whether reads to the mapped frames are allowed.
        const READABLE   = 1 << 1;
        /// Controls whether writes to the mapped frames are allowed.
        const WRITABLE   = 1 << 2;
        /// Controls whether execution code in the mapped frames are allowed.
        const EXECUTABLE = 1 << 3;
        /// Controls whether accesses from userspace (i.e. U-mode) are permitted.
        const USER       = 1 << 4;
        /// Indicates that the mapping is present in all address spaces, so it isn't flushed from
        /// the TLB on an address space switch.
        const GLOBAL     = 1 << 5;
        /// Whether the memory area represented by this entry is accessed.
        const ACCESSED   = 1 << 6;
        /// Whether the memory area represented by this entry is modified.
        const DIRTY      = 1 << 7;

        /// First bit ignored by MMU.
        const RSV1       = 1 << 8;
        /// Second bit ignored by MMU.
        const RSV2       = 1 << 9;

        /// PBMT: Non-cacheable, idempotent, weakly-ordered (RVWMO), main memory.
        const PBMT_NC    = 1 << 61;
        /// PBMT: Non-cacheable, non-idempotent, strongly-ordered (I/O ordering), I/O.
        const PBMT_IO    = 1 << 62;
        /// Naturally aligned power-of-2.
        const NAPOT      = 1 << 63;
    }
}

const SHARED_ASID: usize = 0;

pub(crate) fn tlb_flush_addr(vaddr: Vaddr) {
    // Don't specify an ASID here. `vaddr` may be associated with a global entry.
    //
    // SAFETY: This invalidates the TLB, which doesn't affect the memory safety.
    unsafe { core::arch::riscv64::sfence_vma_vaddr(vaddr) };
}

pub(crate) fn tlb_flush_addr_range(range: &Range<Vaddr>) {
    for vaddr in range.clone().step_by(PAGE_SIZE) {
        tlb_flush_addr(vaddr);
    }
}

pub(crate) fn tlb_flush_all_excluding_global() {
    // SAFETY: This invalidates the TLB, which doesn't affect the memory safety.
    unsafe { core::arch::riscv64::sfence_vma_all() };
}

/// Flushes TLB entries for the currently active user ASID, preserving kernel
/// global entries and other processes' cached ASID translations.
pub(crate) fn tlb_flush_current_asid() {
    let asid = riscv::register::satp::read().asid();
    // SAFETY: Invalidating TLB entries does not affect memory safety.
    unsafe {
        if asid != 0 {
            core::arch::asm!(
                "sfence.vma zero, {}",
                in(reg) asid,
                options(nostack, preserves_flags),
            );
        } else {
            core::arch::riscv64::sfence_vma_all();
        }
    }
}

pub(crate) fn tlb_flush_all_including_global() {
    // SAFETY: This invalidates the TLB, which doesn't affect the memory safety.
    unsafe { core::arch::riscv64::sfence_vma_all() };
}

pub(crate) fn can_sync_dma() -> bool {
    has_extensions(IsaExtensions::ZICBOM)
}

/// # Safety
///
/// The caller must ensure that
///  - the virtual address range and DMA direction correspond correctly to a
///    DMA region;
///  - `can_sync_dma()` is `true`.
pub(crate) unsafe fn sync_dma_range<D: DmaDirection>(mut range: Range<Vaddr>) {
    use core::arch::asm;

    debug_assert!(can_sync_dma());

    static CMO_MANAGEMENT_BLOCK_SIZE: Once<usize> = Once::new();
    let cmo_management_block_size = *CMO_MANAGEMENT_BLOCK_SIZE.call_once(|| {
        let block_size = usable_harts()
            .next()
            .expect("Failed to find an application CPU node in device tree")
            .property("riscv,cbom-block-size")
            .expect("Failed to find `riscv,cbom-block-size` property of the CPU node")
            .as_usize()
            .expect("Failed to parse `riscv,cbom-block-size` property of the CPU node");
        assert!(block_size.is_power_of_two());
        assert!(block_size <= PAGE_SIZE);
        block_size
    });

    // Start at an aligned address, so the following loop can cover every byte in the range.
    range.start &= !(cmo_management_block_size - 1);

    for addr in range.step_by(cmo_management_block_size) {
        // SAFETY: The caller ensures that the virtual address range corresponds
        // to a DMA region. So the underlying memory is untyped and the operations
        // are safe to perform.
        unsafe {
            match (D::CAN_READ_FROM_DEVICE, D::CAN_WRITE_TO_DEVICE) {
                (false, true) => asm!("cbo.clean ({})", in(reg) addr, options(nostack)),
                (true, false) => asm!("cbo.inval ({})", in(reg) addr, options(nostack)),
                (true, true) => asm!("cbo.flush ({})", in(reg) addr, options(nostack)),
                _ => unreachable!(),
            }
        }
    }

    // SAFETY: Performing a memory fence is always safe.
    unsafe { asm!("fence rw, rw", options(nostack)) };
}

const PER_CPU_ASID_SLOTS: usize = 64;

#[derive(Clone, Copy)]
struct AsidSlot {
    vm_id: u64,
    tlb_gen: u64,
    icache_gen: u64,
}

impl AsidSlot {
    const EMPTY: Self = Self {
        vm_id: 0,
        tlb_gen: 0,
        icache_gen: 0,
    };
}

struct PerCpuAsidCache {
    slots: [AsidSlot; PER_CPU_ASID_SLOTS],
    next_evict: usize,
    probed: bool,
    hw_asid_ok: bool,
}

impl PerCpuAsidCache {
    const fn new() -> Self {
        Self {
            slots: [AsidSlot::EMPTY; PER_CPU_ASID_SLOTS],
            next_evict: 0,
            probed: false,
            hw_asid_ok: false,
        }
    }
}

crate::cpu_local! {
    static ASID_CACHE: core::cell::UnsafeCell<PerCpuAsidCache> =
        core::cell::UnsafeCell::new(PerCpuAsidCache::new());
}

crate::cpu_local_cell! {
    static ACTIVE_PT_PADDR: Paddr = 0;
}

/// Activates a user root page table using per-CPU hardware ASIDs and deferred
/// `fence.i` when supported by the hart.
///
/// # Safety
///
/// - Local IRQs must be disabled for the duration of this call.
/// - `root_paddr` must be a valid root page table for `vm_id`.
pub(crate) unsafe fn activate_page_table_with_asid(
    root_paddr: Paddr,
    vm_id: u64,
    tlb_gen: u64,
    icache_gen: u64,
) {
    assert!(root_paddr.is_multiple_of(PagingConsts::BASE_PAGE_SIZE));
    let ppn = root_paddr >> 12;

    #[cfg(not(feature = "riscv_sv39_mode"))]
    let mode = riscv::register::satp::Mode::Sv48;
    #[cfg(feature = "riscv_sv39_mode")]
    let mode = riscv::register::satp::Mode::Sv39;

    // SAFETY: Local IRQs are disabled, so this CPU has exclusive access to its
    // per-CPU `ASID_CACHE`.
    let cache = unsafe { &mut *(*ASID_CACHE.as_ptr()).get() };
    if !cache.probed {
        cache.probed = true;
        let cur = riscv::register::satp::read();
        // Probe WARL ASID field with `PER_CPU_ASID_SLOTS` (64).
        unsafe { riscv::register::satp::set(mode, PER_CPU_ASID_SLOTS, cur.ppn()) };
        cache.hw_asid_ok = riscv::register::satp::read().asid() == PER_CPU_ASID_SLOTS;
        unsafe { riscv::register::satp::set(mode, cur.asid(), cur.ppn()) };
    }

    if !cache.hw_asid_ok || vm_id == 0 {
        // Fallback when hardware ASIDLEN < 7 bits.
        unsafe { riscv::register::satp::set(mode, SHARED_ASID, ppn) };
        ACTIVE_PT_PADDR.store(root_paddr);
        unsafe { core::arch::riscv64::sfence_vma_asid(SHARED_ASID) };
        unsafe { core::arch::asm!("fence.i", options(nostack)) };
        return;
    }

    // Fast path: check if this CPU already holds an ASID for `vm_id`.
    for (idx, slot) in cache.slots.iter_mut().enumerate() {
        if slot.vm_id == vm_id {
            let asid = idx + 1;
            unsafe { riscv::register::satp::set(mode, asid, ppn) };
            ACTIVE_PT_PADDR.store(root_paddr);
            if slot.tlb_gen != tlb_gen {
                unsafe { core::arch::riscv64::sfence_vma_asid(asid) };
                slot.tlb_gen = tlb_gen;
            }
            if slot.icache_gen != icache_gen {
                unsafe { core::arch::asm!("fence.i", options(nostack)) };
                slot.icache_gen = icache_gen;
            }
            return;
        }
    }

    // Miss: allocate next victim ASID slot, flush only that single ASID.
    let idx = cache.next_evict;
    cache.next_evict = (idx + 1) % PER_CPU_ASID_SLOTS;
    let asid = idx + 1;
    unsafe { riscv::register::satp::set(mode, asid, ppn) };
    ACTIVE_PT_PADDR.store(root_paddr);
    unsafe { core::arch::riscv64::sfence_vma_asid(asid) };
    unsafe { core::arch::asm!("fence.i", options(nostack)) };
    cache.slots[idx] = AsidSlot {
        vm_id,
        tlb_gen,
        icache_gen,
    };
}

/// Activates the given root-level page table.
///
/// # Safety
///
/// Changing the root-level page table is unsafe, because it's possible to violate memory safety by
/// changing the page mapping.
pub(crate) unsafe fn activate_page_table(root_paddr: Paddr) {
    assert!(root_paddr.is_multiple_of(PagingConsts::BASE_PAGE_SIZE));
    let ppn = root_paddr >> 12;

    #[cfg(not(feature = "riscv_sv39_mode"))]
    let mode = riscv::register::satp::Mode::Sv48;
    #[cfg(feature = "riscv_sv39_mode")]
    let mode = riscv::register::satp::Mode::Sv39;

    // SAFETY: The safety is upheld by the caller.
    unsafe { riscv::register::satp::set(mode, SHARED_ASID, ppn) };
    ACTIVE_PT_PADDR.store(root_paddr);

    // We reuse `SHARED_ASID`, so we need to flush the TLB entries.
    // "[..] if an ASID is reused, it may be necessary to execute an SFENCE.VMA instruction."
    // Reference: <https://docs.riscv.org/reference/isa/v20260120/priv/supervisor.html#satp>.
    tlb_flush_all_excluding_global();
}

#[inline(always)]
pub(crate) fn current_page_table_paddr() -> Paddr {
    let cached = ACTIVE_PT_PADDR.load();
    if cached != 0 {
        return cached;
    }
    riscv::register::satp::read().ppn() << 12
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct PageTableEntry(usize);

/// Parses a bit-flag bits `val` in the representation of `from` to `to` in bits.
macro_rules! parse_flags {
    ($val:expr, $from:expr, $to:expr) => {
        (($val as usize & $from.bits() as usize) >> $from.bits().ilog2() << $to.bits().ilog2())
    };
}

impl PageTableEntry {
    const PHYS_ADDR_MASK: usize = 0x003f_ffff_ffff_fc00;

    fn new_without_flags(paddr: Paddr) -> Self {
        assert_eq!(paddr & !Self::PHYS_ADDR_MASK, 0);
        Self(paddr >> 12 << 10)
    }

    fn paddr(&self) -> Paddr {
        (self.0 & Self::PHYS_ADDR_MASK) >> 10 << 12
    }

    fn is_last(&self, level: PagingLevel) -> bool {
        let rwx = PteFlags::READABLE | PteFlags::WRITABLE | PteFlags::EXECUTABLE;
        level == 1 || (self.0 & rwx.bits()) != 0
    }

    fn prop(&self) -> PageProperty {
        let flags = parse_flags!(self.0, PteFlags::READABLE, PageFlags::R)
            | parse_flags!(self.0, PteFlags::WRITABLE, PageFlags::W)
            | parse_flags!(self.0, PteFlags::EXECUTABLE, PageFlags::X)
            | parse_flags!(self.0, PteFlags::ACCESSED, PageFlags::ACCESSED)
            | parse_flags!(self.0, PteFlags::DIRTY, PageFlags::DIRTY)
            | parse_flags!(self.0, PteFlags::RSV2, PageFlags::AVAIL2);

        let priv_flags = parse_flags!(self.0, PteFlags::USER, PrivFlags::USER)
            | parse_flags!(self.0, PteFlags::GLOBAL, PrivFlags::GLOBAL)
            | parse_flags!(self.0, PteFlags::RSV1, PrivFlags::AVAIL1);

        let cache = if self.0 & PteFlags::PBMT_IO.bits() != 0 {
            CachePolicy::Uncacheable
        } else if self.0 & PteFlags::PBMT_NC.bits() != 0 {
            // PBMT_NC is the RISC-V approximation of x86 write-combining:
            // non-cacheable, idempotent, weakly-ordered main memory. The
            // reverse mapping keeps the PTE round-trip lossless.
            CachePolicy::WriteCombining
        } else {
            CachePolicy::Writeback
        };

        PageProperty {
            flags: PageFlags::from_bits(flags as u8).unwrap(),
            cache,
            priv_flags: PrivFlags::from_bits(priv_flags as u8).unwrap(),
        }
    }

    fn pt_flags(&self) -> PageTableFlags {
        let bits = PageTableFlags::empty().bits() as usize
            | parse_flags!(self.0, PteFlags::RSV1, PageTableFlags::AVAIL1)
            | parse_flags!(self.0, PteFlags::RSV2, PageTableFlags::AVAIL2);
        PageTableFlags::from_bits(bits as u8).unwrap()
    }

    fn new_page(paddr: Paddr, _level: PagingLevel, prop: PageProperty) -> Self {
        let mut flags = PteFlags::VALID.bits()
            | parse_flags!(prop.flags.bits(), PageFlags::R, PteFlags::READABLE)
            | parse_flags!(prop.flags.bits(), PageFlags::W, PteFlags::WRITABLE)
            | parse_flags!(prop.flags.bits(), PageFlags::X, PteFlags::EXECUTABLE)
            | parse_flags!(prop.flags.bits(), PageFlags::ACCESSED, PteFlags::ACCESSED)
            | parse_flags!(prop.flags.bits(), PageFlags::DIRTY, PteFlags::DIRTY)
            | parse_flags!(prop.priv_flags.bits(), PrivFlags::USER, PteFlags::USER)
            | parse_flags!(prop.priv_flags.bits(), PrivFlags::GLOBAL, PteFlags::GLOBAL)
            | parse_flags!(prop.priv_flags.bits(), PrivFlags::AVAIL1, PteFlags::RSV1)
            | parse_flags!(prop.flags.bits(), PageFlags::AVAIL2, PteFlags::RSV2);

        // Preset A on all valid leaf PTEs and D on writable leaf PTEs:
        // RISC-V cores that implement Svade behavior without advertising
        // `svade` in legacy vendor DTBs (e.g., SiFive P550 on EIC7700X) trap
        // whenever A=0 or (on store) D=0, while read-only / COW leaves keep
        // W=0, D=0 so store faults still trigger cleanly.
        flags |= PteFlags::ACCESSED.bits();
        if prop.flags.contains(PageFlags::W) || has_extensions(IsaExtensions::SVADE) {
            flags |= PteFlags::DIRTY.bits();
        }

        match prop.cache {
            CachePolicy::Writeback => (),
            CachePolicy::Uncacheable => {
                // TODO: Currently Asterinas uses `Uncacheable` only for I/O
                // memory. Normal memory can also be `Noncacheable`, where the
                // PBMT should be set to `PBMT_NC`.
                if has_extensions(IsaExtensions::SVPBMT) {
                    flags |= PteFlags::PBMT_IO.bits()
                }
            }
            CachePolicy::WriteCombining => {
                // RISC-V has no direct write-combining memory type. PBMT_NC
                // (non-cacheable, idempotent, weakly-ordered main memory) is
                // the closest Svpbmt equivalent of x86 PAT write-combining
                // and is what the framebuffer component requests.
                if has_extensions(IsaExtensions::SVPBMT) {
                    flags |= PteFlags::PBMT_NC.bits()
                }
            }
            _ => panic!("unsupported cache policy"),
        }

        let res = Self::new_without_flags(paddr);
        Self(res.0 | flags)
    }

    fn new_pt(paddr: Paddr, flags: PageTableFlags) -> Self {
        // In RISC-V, non-leaf PTE should have RWX = 000,
        // and D, A, and U are reserved for future standard use.
        let flags = PteFlags::VALID.bits()
            | parse_flags!(flags.bits(), PageTableFlags::AVAIL1, PteFlags::RSV1)
            | parse_flags!(flags.bits(), PageTableFlags::AVAIL2, PteFlags::RSV2);

        let res = Self::new_without_flags(paddr);
        Self(res.0 | flags)
    }
}

impl PodOnce for PageTableEntry {}

// SAFETY: The implementation is safe because:
//  - `from_usize` and `into_usize` are not overridden;
//  - `from_repr` and `repr` are correctly implemented;
//  - a zeroed PTE represents an absent entry.
unsafe impl PteTrait for PageTableEntry {
    fn from_repr(repr: &PteScalar, level: PagingLevel) -> Self {
        match repr {
            PteScalar::Absent => PageTableEntry(0),
            PteScalar::PageTable(paddr, flags) => Self::new_pt(*paddr, *flags),
            PteScalar::Mapped(paddr, prop) => Self::new_page(*paddr, level, *prop),
        }
    }

    fn to_repr(&self, level: PagingLevel) -> PteScalar {
        if self.0 & PteFlags::VALID.bits() == 0 {
            return PteScalar::Absent;
        }

        if self.is_last(level) {
            PteScalar::Mapped(self.paddr(), self.prop())
        } else {
            PteScalar::PageTable(self.paddr(), self.pt_flags())
        }
    }
}

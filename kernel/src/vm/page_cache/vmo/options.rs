// SPDX-License-Identifier: MPL-2.0

//! Options for allocating root and child VMOs.

use core::{ops::Range, sync::atomic::AtomicUsize};

use align_ext::AlignExt;
use ostd::mm::{FrameAllocOptions, Paddr, Segment};
use xarray::XArray;

use super::{TmpfsPagePool, TmpfsPages, Vmo, VmoFlags, WritableMappingStatus};
use crate::{
    prelude::*,
    vm::{
        page_cache::{CachePage, CachePageMeta, PageCacheBackend},
        vmar::Rmap,
    },
};

/// Options for allocating a root VMO.
///
/// # Examples
///
/// Creating a generic VMO:
/// ```
/// use ostd::mm::PAGE_SIZE;
///
/// use crate::vm::page_cache::VmoOptions;
///
/// let vmo = VmoOptions::new(PAGE_SIZE).alloc();
/// assert!(vmo.is_ok());
/// ```
///
/// Creating an anonymous page-cache-style VMO:
/// ```
/// use ostd::mm::PAGE_SIZE;
///
/// use crate::vm::page_cache::VmoOptions;
///
/// let vmo = VmoOptions::new_anon(10 * PAGE_SIZE).alloc();
/// assert!(vmo.is_ok());
/// ```
pub struct VmoOptions {
    size: usize,
    flags: VmoFlags,
    backend: Option<Weak<dyn PageCacheBackend>>,
}

impl VmoOptions {
    /// Creates a default set of options with the specified size of the VMO
    /// (in bytes).
    ///
    /// The size of the VMO will be rounded up to align with the page size.
    ///
    /// This is the low-level builder entry point. Call [`VmoOptions::new_anon`]
    /// for resizable RAM-backed page-cache-style VMOs, or
    /// [`VmoOptions::new_page_cache`] for page-cache VMOs with a backend.
    pub fn new(size: usize) -> Self {
        Self {
            size,
            flags: VmoFlags::empty(),
            backend: None,
        }
    }

    /// Creates options for an anonymous resizable VMO.
    pub fn new_anon(size: usize) -> Self {
        Self::new(size).flags(VmoFlags::RESIZABLE)
    }

    /// Creates options for a page-cache VMO with a backend.
    pub fn new_page_cache(size: usize, backend: Weak<dyn PageCacheBackend>) -> Self {
        Self::new(size).flags(VmoFlags::RESIZABLE).backend(backend)
    }

    /// Sets the VMO flags.
    ///
    /// The default value is `VmoFlags::empty()`.
    ///
    /// For more information about the flags, see `VmoFlags`.
    pub fn flags(mut self, flags: VmoFlags) -> Self {
        self.flags = flags;
        self
    }

    /// Sets the backend for the VMO.
    fn backend(mut self, backend: Weak<dyn PageCacheBackend>) -> Self {
        self.backend = Some(backend);
        self
    }
}

impl VmoOptions {
    /// Allocates the VMO according to the specified options.
    pub fn alloc(self) -> Result<Arc<Vmo>> {
        let VmoOptions {
            size,
            flags,
            backend,
            ..
        } = self;
        let vmo = alloc_vmo(size, flags, backend, None)?;
        Ok(Arc::new(vmo))
    }

    pub(in crate::vm::page_cache) fn alloc_tmpfs(pool: Arc<TmpfsPagePool>) -> Result<Arc<Vmo>> {
        let mut vmo = alloc_vmo(0, VmoFlags::RESIZABLE, None, None)?;
        vmo.tmpfs = Some(TmpfsPages::new(pool));
        Ok(Arc::new(vmo))
    }

    /// Allocates a physically contiguous VMO wholly inside `paddr_range`.
    ///
    /// This is for devices whose DMA address registers cannot reach all RAM.
    /// The physical window is exclusive at its upper end. Resizable and backed
    /// VMOs are refused because later page growth or recommit would escape it.
    pub(crate) fn alloc_contiguous_in(self, paddr_range: Range<Paddr>) -> Result<Arc<Vmo>> {
        if self.flags.contains(VmoFlags::RESIZABLE) || self.backend.is_some() {
            return_errno_with_message!(Errno::EINVAL, "bounded VMO must be fixed and anonymous");
        }
        let vmo = alloc_vmo(
            self.size,
            self.flags | VmoFlags::CONTIGUOUS,
            self.backend,
            Some(paddr_range),
        )?;
        Ok(Arc::new(vmo))
    }
}

fn alloc_vmo(
    size: usize,
    flags: VmoFlags,
    backend: Option<Weak<dyn PageCacheBackend>>,
    paddr_range: Option<Range<Paddr>>,
) -> Result<Vmo> {
    let size = size.align_up(PAGE_SIZE);
    let pages = committed_pages_if_continuous(flags, size, paddr_range)?;
    let writable_mapping_status = WritableMappingStatus::default();
    Ok(Vmo {
        backend,
        flags,
        pages,
        size: AtomicUsize::new(size),
        resident_backend_pages: AtomicUsize::new(0),
        writable_mapping_status,
        rmap: Mutex::new(Rmap::new()),
        tmpfs: None,
    })
}

fn committed_pages_if_continuous(
    flags: VmoFlags,
    size: usize,
    paddr_range: Option<Range<Paddr>>,
) -> Result<XArray<CachePage>> {
    if flags.contains(VmoFlags::CONTIGUOUS) {
        // Contiguous VMOs commit every page now, before a device can use them.
        let frames_num = size / PAGE_SIZE;
        let allocator = FrameAllocOptions::new();
        let segment: Segment<CachePageMeta> = match paddr_range {
            Some(range) => {
                allocator.alloc_segment_with_in(frames_num, range, |_| CachePageMeta::default())?
            }
            None => allocator.alloc_segment_with(frames_num, |_| CachePageMeta::default())?,
        };
        let committed_pages = XArray::new();
        let mut locked_pages = committed_pages.lock();
        let mut cursor = locked_pages.cursor_mut(0);
        for frame in segment {
            cursor.store(frame);
            cursor.next();
        }
        drop(locked_pages);
        Ok(committed_pages)
    } else {
        // otherwise, we wait for the page is read or write
        Ok(XArray::new())
    }
}

#[cfg(ktest)]
mod test {
    use ostd::{mm::VmIo, prelude::*};

    use super::*;

    #[ktest]
    fn alloc_vmo() {
        let vmo = VmoOptions::new(PAGE_SIZE).alloc().unwrap();
        assert_eq!(vmo.size(), PAGE_SIZE);
        // the vmo is zeroed once allocated
        let mut read_buffer = [0; size_of::<usize>()];
        let mut writer = VmWriter::from(read_buffer.as_mut_slice()).to_fallible();
        vmo.read(0, &mut writer).unwrap();
        assert_eq!(usize::from_ne_bytes(read_buffer), 0);
    }

    #[ktest]
    fn alloc_continuous_vmo() {
        let vmo = VmoOptions::new(10 * PAGE_SIZE)
            .flags(VmoFlags::CONTIGUOUS)
            .alloc()
            .unwrap();
        assert_eq!(vmo.size(), 10 * PAGE_SIZE);
    }

    #[ktest]
    fn contiguous_vmo_stays_inside_requested_physical_window() {
        let limit = u32::MAX as usize + 1;
        let size = 3 * PAGE_SIZE;
        let vmo = VmoOptions::new(size).alloc_contiguous_in(0..limit).unwrap();
        let start = vmo.paddr().unwrap();
        assert!(start.checked_add(size).unwrap() <= limit);
    }

    #[ktest]
    fn contiguous_vmo_rejects_empty_physical_window() {
        assert!(
            VmoOptions::new(PAGE_SIZE)
                .alloc_contiguous_in(PAGE_SIZE..PAGE_SIZE)
                .is_err()
        );
    }

    #[ktest]
    fn bounded_contiguous_vmo_rejects_resizable_source() {
        assert!(
            VmoOptions::new_anon(PAGE_SIZE)
                .alloc_contiguous_in(0..(u32::MAX as usize + 1))
                .is_err()
        );
    }

    #[ktest]
    fn bounded_contiguous_vmo_rejects_extent_larger_than_window() {
        let limit = u32::MAX as usize + 1;
        assert!(
            VmoOptions::new(2 * PAGE_SIZE)
                .alloc_contiguous_in(limit - PAGE_SIZE..limit)
                .is_err()
        );
    }

    #[ktest]
    fn write_and_read() {
        let vmo = VmoOptions::new(PAGE_SIZE).alloc().unwrap();
        let val = 42u8;
        // write val
        let mut reader = VmReader::from(core::slice::from_ref(&val)).to_fallible();
        vmo.write(111, &mut reader).unwrap();

        let mut read_buffer = [0];
        let mut writer = VmWriter::from(read_buffer.as_mut_slice()).to_fallible();
        vmo.read(111, &mut writer).unwrap();
        let read_val = read_buffer[0];
        assert_eq!(val, read_val);
        // bit endian
        let mut reader = VmReader::from(&[0x12, 0x34, 0x56, 0x78][..]).to_fallible();
        vmo.write(222, &mut reader).unwrap();

        let mut read_buffer = [0; size_of::<u32>()];
        let mut writer = VmWriter::from(read_buffer.as_mut_slice()).to_fallible();
        vmo.read(222, &mut writer).unwrap();
        let read_val = u32::from_ne_bytes(read_buffer);
        assert_eq!(read_val, 0x78563412)
    }

    #[ktest]
    fn resize() {
        use crate::vm::page_cache::PageCache;

        let vmo = PageCache::new_anon(PAGE_SIZE).unwrap();
        vmo.write_val(10, &42u8).unwrap();
        vmo.resize(2 * PAGE_SIZE, vmo.size()).unwrap();
        assert_eq!(vmo.size(), 2 * PAGE_SIZE);
        assert_eq!(vmo.read_val::<u8>(10).unwrap(), 42);
        vmo.write_val(PAGE_SIZE + 20, &123u8).unwrap();
        vmo.resize(PAGE_SIZE, vmo.size()).unwrap();
        assert_eq!(vmo.read_val::<u8>(10).unwrap(), 42);
    }
}

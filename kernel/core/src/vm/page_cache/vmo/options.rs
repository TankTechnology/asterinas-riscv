// SPDX-License-Identifier: MPL-2.0

//! Options for allocating root and child VMOs.

use core::{ops::Range, sync::atomic::AtomicUsize};

use align_ext::AlignExt;
use ostd::mm::{FrameAllocOptions, Paddr, USegment, frame::linked_list::Link};
use spin::Once;
use xarray::XArray;

use super::{TmpfsPagePool, TmpfsPages, Vmo, VmoFlags, VmoHandle, WritableMappingStatus};
use crate::{
    prelude::*,
    vm::{
        page_cache::{CachePageExt, CachePageMeta, PageCacheBackend, cache_page::PageFlags},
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
pub(crate) struct VmoOptions {
    size: usize,
    flags: VmoFlags,
    backend: Option<Weak<dyn PageCacheBackend>>,
}

impl VmoOptions {
    pub(in crate::vm::page_cache) fn alloc_tmpfs(pool: Arc<TmpfsPagePool>) -> Result<VmoHandle> {
        Ok(VmoHandle::new(Arc::new(Vmo {
            backend: None,
            flags: VmoFlags::RESIZABLE,
            pages: XArray::new(),
            size: AtomicUsize::new(0),
            writable_mapping_status: WritableMappingStatus::default(),
            rmap: Mutex::new(Rmap::new()),
            tmpfs: Some(TmpfsPages::new(pool)),
            contiguous_segment: Once::new(),
            num_handles: AtomicUsize::new(1),
        })))
    }

    /// Creates a default set of options with the specified size of the VMO
    /// (in bytes).
    ///
    /// The size of the VMO will be rounded up to align with the page size.
    ///
    /// This is the low-level builder entry point. Call [`VmoOptions::new_anon`]
    /// for resizable RAM-backed page-cache-style VMOs, or
    /// [`VmoOptions::new_page_cache`] for page-cache VMOs with a backend.
    pub(crate) fn new(size: usize) -> Self {
        Self {
            size,
            flags: VmoFlags::empty(),
            backend: None,
        }
    }

    /// Creates options for an anonymous resizable VMO.
    pub(crate) fn new_anon(size: usize) -> Self {
        Self::new(size).flags(VmoFlags::RESIZABLE)
    }

    /// Creates options for a page-cache VMO with a backend.
    pub(crate) fn new_page_cache(size: usize, backend: Weak<dyn PageCacheBackend>) -> Self {
        Self::new(size).flags(VmoFlags::RESIZABLE).backend(backend)
    }

    /// Sets the VMO flags.
    ///
    /// The default value is `VmoFlags::empty()`.
    ///
    /// For more information about the flags, see `VmoFlags`.
    pub(crate) fn flags(mut self, flags: VmoFlags) -> Self {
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
    pub(crate) fn alloc(self) -> Result<VmoHandle> {
        let VmoOptions {
            size,
            flags,
            backend,
            ..
        } = self;
        let size = size.align_up(PAGE_SIZE);
        let vmo = VmoHandle::new(Arc::new(Vmo {
            backend,
            flags,
            pages: XArray::new(),
            size: AtomicUsize::new(size),
            writable_mapping_status: WritableMappingStatus::default(),
            rmap: Mutex::new(Rmap::new()),
            tmpfs: None,
            contiguous_segment: Once::new(),
            num_handles: AtomicUsize::new(1),
        }));
        if flags.contains(VmoFlags::CONTIGUOUS) {
            commit_contiguous_pages(&vmo, size, None)?;
        }
        Ok(vmo)
    }

    /// Allocates a physically contiguous VMO wholly inside `paddr_range`.
    pub(crate) fn alloc_contiguous_in(self, paddr_range: Range<Paddr>) -> Result<VmoHandle> {
        if self.flags.contains(VmoFlags::RESIZABLE) || self.backend.is_some() {
            return Err(errno!(EINVAL, "bounded VMO must be fixed and anonymous"));
        }
        let size = self.size.align_up(PAGE_SIZE);
        let vmo = VmoHandle::new(Arc::new(Vmo {
            backend: None,
            flags: self.flags | VmoFlags::CONTIGUOUS,
            pages: XArray::new(),
            size: AtomicUsize::new(size),
            writable_mapping_status: WritableMappingStatus::default(),
            rmap: Mutex::new(Rmap::new()),
            tmpfs: None,
            contiguous_segment: Once::new(),
            num_handles: AtomicUsize::new(1),
        }));
        commit_contiguous_pages(&vmo, size, Some(paddr_range))?;
        Ok(vmo)
    }
}

fn commit_contiguous_pages(
    vmo: &VmoHandle,
    size: usize,
    paddr_range: Option<Range<Paddr>>,
) -> Result<()> {
    let mut index = 0;
    let frames_num = size / PAGE_SIZE;
    let segment = match paddr_range {
        Some(range) => FrameAllocOptions::new().alloc_segment_with_in(frames_num, range, |_| {
            let meta = CachePageMeta::new(vmo.clone_weak(), index, PageFlags::empty());
            index += 1;
            Link::new(meta)
        })?,
        None => FrameAllocOptions::new().alloc_segment_with(frames_num, |_| {
            let meta = CachePageMeta::new(vmo.clone_weak(), index, PageFlags::empty());
            index += 1;
            Link::new(meta)
        })?,
    };
    let segment_cap: USegment = segment.clone().into();
    vmo.contiguous_segment.call_once(|| segment_cap);
    let mut locked_pages = vmo.pages.lock();
    let mut cursor = locked_pages.cursor_mut(0);
    for frame in segment {
        if !vmo.has_backend() {
            frame.try_lock_guard().unwrap().set_initialized();
        }
        cursor.store(frame);
        cursor.next();
    }
    Ok(())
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
        vmo.read(0, &mut writer, None).unwrap();
        assert_eq!(usize::from_ne_bytes(read_buffer), 0);
    }

    #[ktest]
    fn alloc_continuous_vmo() {
        use crate::vm::page_cache::VmoMapMode;

        let vmo = VmoOptions::new(10 * PAGE_SIZE)
            .flags(VmoFlags::CONTIGUOUS)
            .alloc()
            .unwrap();
        assert_eq!(vmo.size(), 10 * PAGE_SIZE);
        let (_, mode) = vmo.try_commit_page(0, VmoMapMode::SharedWrite).unwrap();
        assert_eq!(mode, VmoMapMode::SharedWrite);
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
        vmo.read(111, &mut writer, None).unwrap();
        let read_val = read_buffer[0];
        assert_eq!(val, read_val);
        // bit endian
        let mut reader = VmReader::from(&[0x12, 0x34, 0x56, 0x78][..]).to_fallible();
        vmo.write(222, &mut reader).unwrap();

        let mut read_buffer = [0; size_of::<u32>()];
        let mut writer = VmWriter::from(read_buffer.as_mut_slice()).to_fallible();
        vmo.read(222, &mut writer, None).unwrap();
        let read_val = u32::from_ne_bytes(read_buffer);
        assert_eq!(read_val, 0x78563412)
    }

    #[ktest]
    fn resize() {
        use crate::vm::page_cache::PageCache;

        let mut page_cache = PageCache::new_anon(PAGE_SIZE).unwrap();
        page_cache.write_val(10, &42u8).unwrap();
        page_cache.resize(2 * PAGE_SIZE, page_cache.size()).unwrap();
        assert_eq!(page_cache.size(), 2 * PAGE_SIZE);
        assert_eq!(page_cache.read_val::<u8>(10).unwrap(), 42);
        page_cache.write_val(PAGE_SIZE + 20, &123u8).unwrap();
        page_cache.resize(PAGE_SIZE, page_cache.size()).unwrap();
        assert_eq!(page_cache.read_val::<u8>(10).unwrap(), 42);
    }
}

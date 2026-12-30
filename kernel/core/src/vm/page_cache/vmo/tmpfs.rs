// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicUsize, Ordering};

use align_ext::AlignExt;
use ostd::{
    mm::{HasPaddr, io::util::HasVmReaderWriter},
    task::disable_preempt,
};

use super::{CachePage, CachePageExt, Vmo, get_page_idx_range};
use crate::prelude::*;

/// The shared data-page limit of a mounted tmpfs instance.
pub(crate) struct TmpfsPagePool {
    limit: usize,
    used: AtomicUsize,
}

impl TmpfsPagePool {
    /// A limit of zero means that the mount has no explicit block limit.
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
        })
    }

    pub(crate) fn free_pages(&self) -> usize {
        self.limit.saturating_sub(self.used.load(Ordering::Relaxed))
    }

    fn reserve_page(&self) -> Result<()> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                if self.limit == 0 || used < self.limit {
                    used.checked_add(1)
                } else {
                    None
                }
            })
            .map_err(|_| errno!(ENOSPC, "the tmpfs page limit is reached"))?;
        Ok(())
    }

    fn release_pages(&self, count: usize) {
        let previous = self.used.fetch_sub(count, Ordering::Relaxed);
        debug_assert!(previous >= count);
    }
}

/// Counts the pages owned by a single VMO, including pages reserved past EOF.
pub(super) struct TmpfsPages {
    pool: Arc<TmpfsPagePool>,
    count: AtomicUsize,
    allocation: Mutex<()>,
}

impl TmpfsPages {
    pub(super) fn new(pool: Arc<TmpfsPagePool>) -> Self {
        Self {
            pool,
            count: AtomicUsize::new(0),
            allocation: Mutex::new(()),
        }
    }

    pub(super) fn count(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    pub(super) fn lock_allocation(&self) -> MutexGuard<'_, ()> {
        self.allocation.lock()
    }

    pub(super) fn allocate(&self) -> Result<CachePage> {
        let mut reservation = Reservation::new(&self.pool);
        let page = reservation.allocate(false)?;
        reservation.commit_page(self);
        Ok(page)
    }

    pub(super) fn release(&self, pages: usize) {
        let previous = self.count.fetch_sub(pages, Ordering::Relaxed);
        debug_assert!(previous >= pages);
        self.pool.release_pages(pages);
    }
}

impl Drop for TmpfsPages {
    fn drop(&mut self) {
        self.pool.release_pages(*self.count.get_mut());
    }
}

/// Quota charged before allocating pages that are not yet in the VMO.
struct Reservation<'a> {
    pool: &'a TmpfsPagePool,
    pages: usize,
}

impl<'a> Reservation<'a> {
    fn new(pool: &'a TmpfsPagePool) -> Self {
        Self { pool, pages: 0 }
    }

    fn allocate(&mut self, reserved: bool) -> Result<CachePage> {
        self.pool.reserve_page()?;
        self.pages += 1;
        if reserved {
            CachePage::alloc_tmpfs_reservation()
        } else {
            CachePage::alloc_zero()
        }
    }

    fn commit_page(&mut self, owner: &TmpfsPages) {
        self.pages -= 1;
        owner.count.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.pool.release_pages(self.pages);
    }
}

impl Vmo {
    pub(crate) fn is_mounted_tmpfs(&self) -> bool {
        self.tmpfs.is_some()
    }

    pub(crate) fn tmpfs_page_count(&self) -> Option<usize> {
        self.tmpfs.as_ref().map(TmpfsPages::count)
    }

    fn cached_tmpfs_page(&self, index: usize) -> Option<CachePage> {
        let guard = disable_preempt();
        let mut cursor = self.pages.cursor(&guard, index as u64);
        cursor.load().map(|page| page.clone())
    }

    pub(super) fn read_tmpfs(
        &self,
        offset: usize,
        len: usize,
        writer: &mut VmWriter,
    ) -> Result<()> {
        static ZERO_PAGE: [u8; PAGE_SIZE] = [0; PAGE_SIZE];
        const BATCH: usize = 16;

        let mut offset = offset;
        let end = offset + len;
        while offset < end {
            let start_idx = offset / PAGE_SIZE;
            let end_idx = (end - 1) / PAGE_SIZE + 1;
            let batch_len = (end_idx - start_idx).min(BATCH);
            let mut batch: [Option<CachePage>; BATCH] = Default::default();
            {
                let guard = disable_preempt();
                let mut cursor = self.pages.cursor(&guard, start_idx as u64);
                for slot in batch.iter_mut().take(batch_len) {
                    *slot = cursor.load().map(|page| page.clone());
                    cursor.next();
                }
            }
            for page_opt in batch.iter().take(batch_len) {
                let in_page = offset % PAGE_SIZE;
                let step = (PAGE_SIZE - in_page).min(end - offset);
                if let Some(page) = page_opt {
                    page.reader()
                        .skip(in_page)
                        .limit(step)
                        .read_fallible(writer)?;
                } else {
                    VmReader::from(&ZERO_PAGE[..step])
                        .to_fallible()
                        .read_fallible(writer)?;
                }
                offset += step;
            }
        }
        Ok(())
    }

    /// Writes one page at a time so a full mount can still report a short write.
    /// The caller holds the inode's page-cache lock and publishes the new EOF.
    pub(in crate::vm::page_cache) fn write_tmpfs(
        &self,
        offset: usize,
        reader: &mut VmReader,
    ) -> Result<usize> {
        let requested = reader.remain();
        let mut offset = offset;
        while reader.remain() != 0 {
            match self.write_tmpfs_page(offset, reader) {
                Ok(copied) => offset += copied,
                Err((error, _)) if reader.remain() == requested => return Err(error),
                Err(_) => break,
            }
        }
        Ok(requested - reader.remain())
    }

    fn write_tmpfs_page(
        &self,
        offset: usize,
        reader: &mut VmReader,
    ) -> Result<usize, (Error, usize)> {
        let index = offset / PAGE_SIZE;
        let in_page = offset % PAGE_SIZE;
        let mut write = |page: &CachePage| {
            let result = page.writer().skip(in_page).write_fallible(reader);
            if written_bytes(&result) != 0 {
                page.materialize_tmpfs_reservation();
            }
            result.map_err(|(error, count)| (Error::from(error), count))
        };
        if let Some(page) = self.cached_tmpfs_page(index) {
            return write(&page);
        }

        let tmpfs = self.tmpfs.as_ref().unwrap();
        // A user copy can fault on this same VMO. Charge and publish the
        // temporary page after the copy, while holding the allocation lock.
        let staged = CachePage::alloc_zero().map_err(|error| (error, 0))?;
        let result = staged
            .writer()
            .skip(in_page)
            .write_fallible(&mut reader.clone())
            .map_err(|(error, count)| (Error::from(error), count));
        let copied = written_bytes(&result);
        if copied == 0 {
            return result;
        }

        let _allocation = tmpfs.lock_allocation();
        let mut pages = self.pages.lock();
        let mut cursor = pages.cursor_mut(index as u64);
        if let Some(existing) = cursor.load() {
            // A concurrent fault may already have installed the page.
            staged
                .reader()
                .skip(in_page)
                .limit(copied)
                .read(&mut existing.writer().skip(in_page));
            existing.materialize_tmpfs_reservation();
        } else {
            tmpfs.pool.reserve_page().map_err(|error| (error, 0))?;
            tmpfs.count.fetch_add(1, Ordering::Relaxed);
            cursor.store(staged);
        }
        reader.skip(copied);
        result
    }

    /// Reserves actual data pages without growing the mapped range. A failed
    /// allocation drops all pages staged by this invocation.
    pub(in crate::vm::page_cache) fn reserve_tmpfs(
        &self,
        range: core::ops::Range<usize>,
    ) -> Result<()> {
        let tmpfs = self.tmpfs.as_ref().unwrap();
        let _allocation = tmpfs.lock_allocation();
        let indices = get_page_idx_range(&range);
        if tmpfs.pool.limit != 0 && indices.len() > tmpfs.pool.limit {
            return Err(errno!(ENOSPC, "the range exceeds the tmpfs page limit"));
        }
        let mut reservation = Reservation::new(&tmpfs.pool);
        let mut staged = Vec::new();
        for index in indices {
            if self.cached_tmpfs_page(index).is_some() {
                continue;
            }
            staged.try_reserve(1).map_err(|_| errno!(ENOMEM))?;
            staged.push((index, reservation.allocate(true)?));
        }
        for (index, page) in staged {
            let mut pages = self.pages.lock();
            let mut cursor = pages.cursor_mut(index as u64);
            cursor.store(page);
            reservation.commit_page(tmpfs);
        }
        Ok(())
    }

    pub(in crate::vm::page_cache) fn seek_tmpfs(
        &self,
        mut offset: usize,
        eof: usize,
        data: bool,
    ) -> Result<usize> {
        if offset >= eof {
            return Err(errno!(ENXIO, "the offset is at or beyond EOF"));
        }
        while offset < eof {
            let index = offset / PAGE_SIZE;
            let next = {
                let guard = disable_preempt();
                let mut cursor = self.pages.cursor(&guard, index as u64);
                let present = cursor
                    .load()
                    .is_some_and(|page| !page.is_tmpfs_reservation());
                if present == data {
                    return Ok(offset);
                }
                if data {
                    cursor.next_present().map(|next| next as usize)
                } else {
                    Some(index + 1)
                }
            };
            let Some(next) = next else { break };
            offset = next * PAGE_SIZE;
        }
        if data {
            return Err(errno!(ENXIO, "there is no more data before EOF"));
        }
        Ok(eof)
    }

    /// Discards whole pages and zeroes only the resident partial pages.
    pub(in crate::vm::page_cache) fn punch_tmpfs(&self, range: core::ops::Range<usize>) {
        let _allocation = self.tmpfs.as_ref().unwrap().lock_allocation();
        if range.is_empty() {
            return;
        }
        let mut start = range.start;
        let end = range.end;
        if !start.is_multiple_of(PAGE_SIZE) {
            let head_end = end.min(start.align_up(PAGE_SIZE));
            self.zero_tmpfs_partial(start, head_end);
            start = head_end;
        }
        let full_end = end.align_down(PAGE_SIZE);
        if start < full_end {
            self.punch_tmpfs_pages(start / PAGE_SIZE, full_end / PAGE_SIZE);
        }
        if full_end.max(start) < end {
            self.zero_tmpfs_partial(full_end.max(start), end);
        }
    }

    fn punch_tmpfs_pages(&self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        const BATCH_SIZE: usize = 64;
        let mut retained = [const { None }; BATCH_SIZE];
        let mut offsets_and_frames = [(0, 0); BATCH_SIZE];
        let mut rmap = self.rmap.lock();
        let mut next = Some(start as u64);

        while let Some(index) = next {
            let count = {
                let mut pages = self.pages.lock();
                let mut cursor = pages.cursor_mut(index);
                let mut count = 0;
                loop {
                    if let Some(page) = cursor.remove() {
                        let offset = cursor.index() as usize * PAGE_SIZE;
                        offsets_and_frames[count] = (offset, page.paddr());
                        retained[count] = Some(page.clone());
                        count += 1;
                    }
                    next = cursor.next_present().filter(|&index| index < end as u64);
                    if count == BATCH_SIZE || next.is_none() {
                        break;
                    }
                }
                count
            };
            // Only the removed file frames are invalidated. Private COW
            // pages remain mapped, and removed frames live through the TLB flush.
            rmap.unmap_evicted_pages(&offsets_and_frames[..count]);
            for page in &mut retained[..count] {
                *page = None;
            }
            self.tmpfs.as_ref().unwrap().release(count);
        }
    }

    fn zero_tmpfs_partial(&self, start: usize, end: usize) {
        if let Some(page) = self.cached_tmpfs_page(start / PAGE_SIZE) {
            page.writer()
                .skip(start % PAGE_SIZE)
                .fill_zeros(end - start);
        }
    }

    pub(in crate::vm::page_cache) fn resize_tmpfs(
        &self,
        new_size: usize,
        old_size: usize,
    ) -> Result<()> {
        let _allocation = self.tmpfs.as_ref().unwrap().lock_allocation();
        let capacity = new_size.align_up(PAGE_SIZE);
        if new_size <= old_size {
            if new_size < capacity {
                self.zero_tmpfs_partial(new_size, capacity);
            }
            {
                let _pages = self.pages.lock();
                self.size.store(capacity, Ordering::Release);
            }
            // Truncate also removes private copies beyond the new EOF.
            if capacity < old_size {
                self.rmap
                    .lock()
                    .unmap_shared(capacity..old_size.align_up(PAGE_SIZE));
            }
            // KEEP_SIZE reservations may extend beyond the old EOF.
            self.punch_tmpfs_pages(capacity / PAGE_SIZE, (isize::MAX as usize + 1) / PAGE_SIZE);
            return Ok(());
        }
        let _pages = self.pages.lock();
        self.size.store(capacity, Ordering::Release);
        Ok(())
    }
}

fn written_bytes<E>(result: &Result<usize, (E, usize)>) -> usize {
    match result {
        Ok(count) | Err((_, count)) => *count,
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn reservation_error_releases_only_staged_charges() {
        let pool = TmpfsPagePool::new(2);
        let owner = TmpfsPages::new(pool.clone());
        let held = owner.allocate().unwrap();
        {
            let mut reservation = Reservation::new(&pool);
            let page = reservation.allocate(true).unwrap();
            assert!(page.is_tmpfs_reservation());
            assert_eq!(pool.free_pages(), 0);
            assert!(matches!(reservation.allocate(true), Err(e) if e.error() == Errno::ENOSPC));
        }
        assert_eq!(owner.count(), 1);
        assert_eq!(pool.free_pages(), 1);
        drop(held);
        drop(owner);
        assert_eq!(pool.free_pages(), 2);
    }
}

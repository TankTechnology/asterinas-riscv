// SPDX-License-Identifier: MPL-2.0

//! Bounded LRU cache of [`DomainMapping`] entries for high-frequency
//! heterogeneous pipelines (such as Vision DSP SMMUv3 or VPU/GPU imports).

use alloc::{sync::Arc, vec::Vec};

use aster_dmabuf::{DmaAccess, DmaBuf};
use ostd::sync::Mutex;

use crate::{DmaDomain, DmaDomainError, DomainMapping};

/// Telemetry snapshot for [`DomainMappingCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheStats {
    pub entries: usize,
    pub capacity: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

struct CacheEntry {
    buf_id: u64,
    access: DmaAccess,
    mapping: Arc<DomainMapping>,
}

struct CacheInner {
    entries: Vec<CacheEntry>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

/// Bounded LRU cache mapping `(buf_id, DmaAccess)` to pinned [`Arc<DomainMapping>`].
///
/// Evicted mappings drop outside the internal lock so [`DomainMapping::drop`]
/// can safely wait on fences and issue hardware IOTLB invalidations without
/// risking lock-order inversions.
pub struct DomainMappingCache {
    domain: Arc<dyn DmaDomain>,
    capacity: usize,
    inner: Mutex<CacheInner>,
}

impl DomainMappingCache {
    /// Creates a new mapping cache for `domain` with at most `capacity` entries.
    pub fn new(domain: Arc<dyn DmaDomain>, capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            domain,
            capacity: cap,
            inner: Mutex::new(CacheInner {
                entries: Vec::with_capacity(cap),
                hits: 0,
                misses: 0,
                evictions: 0,
            }),
        }
    }

    /// Returns a cached [`Arc<DomainMapping>`] or attaches `buf` into the domain.
    ///
    /// On a cache hit, still invokes [`DomainMapping::prepare_submit`] so any
    /// intervening CPU writes are cleaned according to the coherency state machine.
    pub fn get_or_attach(
        &self,
        buf: &Arc<DmaBuf>,
        access: DmaAccess,
    ) -> Result<Arc<DomainMapping>, DmaDomainError> {
        let buf_id = buf.id();
        {
            let mut inner = self.inner.lock();
            if let Some(pos) = inner
                .entries
                .iter()
                .position(|e| e.buf_id == buf_id && e.access == access)
            {
                let entry = inner.entries.remove(pos);
                let mapping = Arc::clone(&entry.mapping);
                inner.entries.push(entry);
                inner.hits = inner.hits.saturating_add(1);
                drop(inner);
                mapping.prepare_submit(access);
                return Ok(mapping);
            }
        }

        // Attach outside the cache lock so backend map/cache operations don't stall hits.
        let mapping = Arc::new(DomainMapping::attach(
            Arc::clone(&self.domain),
            Arc::clone(buf),
            access,
        )?);

        let evicted = {
            let mut inner = self.inner.lock();
            inner.misses = inner.misses.saturating_add(1);
            // Re-check in case another thread raced to insert the same key.
            if let Some(pos) = inner
                .entries
                .iter()
                .position(|e| e.buf_id == buf_id && e.access == access)
            {
                let entry = inner.entries.remove(pos);
                let existing = Arc::clone(&entry.mapping);
                inner.entries.push(entry);
                drop(inner);
                drop(mapping);
                return Ok(existing);
            }
            let evicted = if inner.entries.len() >= self.capacity {
                inner.evictions = inner.evictions.saturating_add(1);
                Some(inner.entries.remove(0).mapping)
            } else {
                None
            };
            inner.entries.push(CacheEntry {
                buf_id,
                access,
                mapping: Arc::clone(&mapping),
            });
            evicted
        };
        drop(evicted);
        Ok(mapping)
    }

    /// Removes all cached mappings for `buf_id`, running teardown outside the lock.
    pub fn invalidate_buf(&self, buf_id: u64) {
        let removed: Vec<Arc<DomainMapping>> = {
            let mut inner = self.inner.lock();
            let mut out = Vec::new();
            let mut i = 0;
            while i < inner.entries.len() {
                if inner.entries[i].buf_id == buf_id {
                    out.push(inner.entries.remove(i).mapping);
                } else {
                    i += 1;
                }
            }
            out
        };
        drop(removed);
    }

    /// Clears every entry in the cache, releasing mappings outside the lock.
    pub fn clear(&self) {
        let removed: Vec<Arc<DomainMapping>> = {
            let mut inner = self.inner.lock();
            inner.entries.drain(..).map(|e| e.mapping).collect()
        };
        drop(removed);
    }

    /// Returns a snapshot of cache hit/miss/eviction statistics.
    pub fn stats(&self) -> CacheStats {
        let inner = self.inner.lock();
        CacheStats {
            entries: inner.entries.len(),
            capacity: self.capacity,
            hits: inner.hits,
            misses: inner.misses,
            evictions: inner.evictions,
        }
    }
}

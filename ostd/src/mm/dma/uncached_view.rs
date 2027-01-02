// SPDX-License-Identifier: MPL-2.0

//! Frame-capability-bound DMA cache maintenance and uncached CPU views.
//!
//! Unlike raw physical-address helpers, every API in this module requires an
//! owned [`USegment`] or [`UFrame`] slice as proof of memory ownership,
//! validates all byte offsets against the owned frame bounds, and pins the
//! backing frames for the full lifetime of any returned [`UncachedView`].

use alloc::{sync::Arc, vec::Vec};
use core::ops::Range;

use crate::{
    Error,
    io::IoMem,
    mm::{HasPaddr, HasSize, PAGE_SIZE, Paddr, UFrame, USegment, VmIo},
};

#[derive(Clone, Debug)]
enum UncachedBacking {
    Segment { _segment: USegment },
    Frame { _frame: UFrame },
    Frames { _frames: Arc<[UFrame]> },
}

/// An uncached CPU [`IoMem`] view pinned to the lifetime of its backing frames.
///
/// Field declaration order guarantees that `io_mem` is dropped before
/// `_backing`, preventing dangling uncached-alias mappings to reclaimed frames.
#[derive(Clone, Debug)]
pub struct UncachedView {
    io_mem: IoMem,
    _backing: UncachedBacking,
}

impl UncachedView {
    /// Creates a platform uncached alias view covering `byte_range` within `segment`.
    ///
    /// Prior cacheable writes in `byte_range` are cleaned to DRAM before the
    /// alias is returned. Returns `Ok(None)` on platforms that do not expose a
    /// hardware uncached DRAM alias (for example `x86_64` or QEMU `virt`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgs`] if `byte_range` is empty, reversed, or
    /// exceeds `segment.size()`.
    pub fn try_from_segment(
        segment: &USegment,
        byte_range: Range<usize>,
    ) -> Result<Option<Self>, Error> {
        let paddr_range = checked_segment_paddr_range(segment, byte_range)?;
        let Some(io_mem) = crate::arch::mm::map_platform_uncached_dram_alias(paddr_range)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            io_mem,
            _backing: UncachedBacking::Segment {
                _segment: segment.clone(),
            },
        }))
    }

    /// Creates a platform uncached alias view covering one owned [`UFrame`].
    ///
    /// Returns `Ok(None)` on platforms without a hardware uncached DRAM alias.
    pub fn try_from_frame(frame: &UFrame) -> Result<Option<Self>, Error> {
        let start = frame.paddr();
        let end = start.checked_add(PAGE_SIZE).ok_or(Error::InvalidArgs)?;
        let Some(io_mem) = crate::arch::mm::map_platform_uncached_dram_alias(start..end)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            io_mem,
            _backing: UncachedBacking::Frame {
                _frame: frame.clone(),
            },
        }))
    }

    /// Coalesces `frames` into maximal physically contiguous runs and maps each
    /// run through the platform uncached DRAM alias.
    ///
    /// Returns `(byte_offset_in_slice, UncachedView)` pairs, or `Ok(None)` when
    /// the platform does not expose a hardware uncached DRAM alias for any run.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgs`] if `frames` is empty.
    pub fn try_from_frames(frames: &[UFrame]) -> Result<Option<Vec<(usize, Self)>>, Error> {
        if frames.is_empty() {
            return Err(Error::InvalidArgs);
        }
        let mut views = Vec::new();
        let mut i = 0;
        while i < frames.len() {
            let run_start_idx = i;
            let run_start = frames[i].paddr();
            let mut run_end = run_start.checked_add(PAGE_SIZE).ok_or(Error::InvalidArgs)?;
            i += 1;
            while i < frames.len() && frames[i].paddr() == run_end {
                run_end = run_end.checked_add(PAGE_SIZE).ok_or(Error::InvalidArgs)?;
                i += 1;
            }
            let Some(io_mem) =
                crate::arch::mm::map_platform_uncached_dram_alias(run_start..run_end)?
            else {
                return Ok(None);
            };
            let run_frames: Arc<[UFrame]> = frames[run_start_idx..i].iter().cloned().collect();
            views.push((
                run_start_idx * PAGE_SIZE,
                Self {
                    io_mem,
                    _backing: UncachedBacking::Frames {
                        _frames: run_frames,
                    },
                },
            ));
        }
        Ok(Some(views))
    }

    /// Borrows the underlying uncached [`IoMem`] aperture.
    pub fn io_mem(&self) -> &IoMem {
        &self.io_mem
    }

    /// Returns the hardware alias physical base address.
    pub fn alias_paddr(&self) -> Paddr {
        self.io_mem.paddr()
    }

    /// Returns the size of this view in bytes.
    pub fn size(&self) -> usize {
        self.io_mem.size()
    }

    /// Creates a sub-view covering `range` while keeping the backing frames pinned.
    pub fn slice(&self, range: Range<usize>) -> Result<Self, Error> {
        if range.start >= range.end || range.end > self.io_mem.size() {
            return Err(Error::InvalidArgs);
        }
        Ok(Self {
            io_mem: self.io_mem.slice(range),
            _backing: self._backing.clone(),
        })
    }

    /// Reads bytes from the uncached alias at `offset`.
    pub fn read_bytes(&self, offset: usize, dst: &mut [u8]) -> Result<(), Error> {
        self.io_mem.read_bytes(offset, dst)
    }

    /// Writes bytes to the uncached alias at `offset`.
    pub fn write_bytes(&self, offset: usize, src: &[u8]) -> Result<(), Error> {
        self.io_mem.write_bytes(offset, src)
    }
}

/// Cleans a validated `byte_range` of an owned [`USegment`] so non-coherent
/// devices observe prior cacheable CPU writes.
///
/// This is a validated no-op on cache-coherent platforms (such as `x86_64`) and
/// on platforms without an explicit DRAM cache controller.
///
/// # Errors
///
/// Returns [`Error::InvalidArgs`] if `byte_range` is reversed or exceeds
/// `segment.size()`.
pub fn sync_segment_to_device(segment: &USegment, byte_range: Range<usize>) -> Result<(), Error> {
    if byte_range.start == byte_range.end && byte_range.end <= segment.size() {
        return Ok(());
    }
    let paddr_range = checked_segment_paddr_range(segment, byte_range)?;
    crate::arch::mm::sync_platform_dram_to_device(paddr_range)
}

/// Cleans a validated 2D strided rectangle inside an owned [`USegment`] in one
/// batched cache-maintenance pass.
///
/// # Errors
///
/// Returns [`Error::InvalidArgs`] if `rows == 0`, `row_bytes == 0`,
/// `row_bytes > pitch`, or the strided span overflows or exceeds `segment.size()`.
pub fn sync_segment_rect_to_device(
    segment: &USegment,
    start_offset: usize,
    pitch: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<(), Error> {
    if rows == 0 || row_bytes == 0 || row_bytes > pitch {
        return Err(Error::InvalidArgs);
    }
    let last_row_rel = rows
        .checked_sub(1)
        .and_then(|r| r.checked_mul(pitch))
        .ok_or(Error::InvalidArgs)?;
    let last_row_end = start_offset
        .checked_add(last_row_rel)
        .and_then(|off| off.checked_add(row_bytes))
        .ok_or(Error::InvalidArgs)?;
    if last_row_end > segment.size() {
        return Err(Error::InvalidArgs);
    }
    let first_row_paddr = segment
        .paddr()
        .checked_add(start_offset)
        .ok_or(Error::InvalidArgs)?;
    crate::arch::mm::sync_platform_dram_rect_to_device(first_row_paddr, pitch, row_bytes, rows)
}

/// Cleans all pages in `frames`, coalescing maximal physically contiguous runs.
pub fn sync_frames_to_device(frames: &[UFrame]) -> Result<(), Error> {
    let mut i = 0;
    while i < frames.len() {
        let run_start = frames[i].paddr();
        let mut run_end = run_start.checked_add(PAGE_SIZE).ok_or(Error::InvalidArgs)?;
        i += 1;
        while i < frames.len() && frames[i].paddr() == run_end {
            run_end = run_end.checked_add(PAGE_SIZE).ok_or(Error::InvalidArgs)?;
            i += 1;
        }
        crate::arch::mm::sync_platform_dram_to_device(run_start..run_end)?;
    }
    Ok(())
}

/// Cleans the pages covering `byte_range` within `frames`, coalescing maximal
/// physically contiguous runs.
///
/// # Errors
///
/// Returns [`Error::InvalidArgs`] if `byte_range` is reversed or exceeds
/// `frames.len() * PAGE_SIZE`.
pub fn sync_frame_slice_to_device(
    frames: &[UFrame],
    byte_range: Range<usize>,
) -> Result<(), Error> {
    let total_size = frames
        .len()
        .checked_mul(PAGE_SIZE)
        .ok_or(Error::InvalidArgs)?;
    if byte_range.start > byte_range.end || byte_range.end > total_size {
        return Err(Error::InvalidArgs);
    }
    if byte_range.start == byte_range.end {
        return Ok(());
    }
    let start_page = byte_range.start / PAGE_SIZE;
    let end_page = byte_range.end.div_ceil(PAGE_SIZE);
    sync_frames_to_device(&frames[start_page..end_page])
}

fn checked_segment_paddr_range(
    segment: &USegment,
    byte_range: Range<usize>,
) -> Result<Range<Paddr>, Error> {
    if byte_range.start >= byte_range.end || byte_range.end > segment.size() {
        return Err(Error::InvalidArgs);
    }
    let base = segment.paddr();
    let start = base
        .checked_add(byte_range.start)
        .ok_or(Error::InvalidArgs)?;
    let end = base.checked_add(byte_range.end).ok_or(Error::InvalidArgs)?;
    Ok(start..end)
}

// SPDX-License-Identifier: MPL-2.0

//! Fallible TCP copies under the stream, interface and socket spin locks.

use ostd::{Error as OstdError, mm::Infallible, task::Task};

use crate::{
    prelude::*,
    util::{MultiRead, MultiWrite},
    vm::{perms::VmPerms, vmar::PageFaultInfo},
};

/// Tracks speculative progress across both ring slices. Only the byte count
/// committed by the transport advances the caller's I/O vector.
#[derive(Default)]
pub(super) struct CopyCursor {
    index: usize,
    offset: usize,
    fault: Option<(Vaddr, usize, VmPerms)>,
}

impl CopyCursor {
    pub(super) fn recv(
        &mut self,
        writer: &mut dyn MultiWrite,
        data: &[u8],
    ) -> Result<usize, (OstdError, usize)> {
        let mut src = VmReader::from(data);
        self.recv_reader(writer, &mut src)
    }

    pub(super) fn recv_reader(
        &mut self,
        writer: &mut dyn MultiWrite,
        src: &mut VmReader<'_, Infallible>,
    ) -> Result<usize, (OstdError, usize)> {
        let total = src.remain();
        while src.has_remain() {
            let Some(mut dst) = writer.writer_at(self.index) else {
                break;
            };
            dst.skip(self.offset);
            let before = dst.avail();
            if let Err((err, _)) = dst.write_fallible(src) {
                self.fault = Some((
                    dst.cursor() as Vaddr,
                    dst.avail().min(src.remain()),
                    VmPerms::WRITE,
                ));
                return Err((err, total - src.remain()));
            }
            self.advance(dst.has_avail(), before - dst.avail());
        }
        Ok(total - src.remain())
    }

    pub(super) fn send(
        &mut self,
        reader: &dyn MultiRead,
        data: &mut [u8],
    ) -> Result<usize, (OstdError, usize)> {
        let len = data.len();
        let mut dst = VmWriter::from(data);
        while dst.has_avail() {
            let Some(mut src) = reader.reader_at(self.index) else {
                break;
            };
            src.skip(self.offset);
            let before = src.remain();
            if let Err((err, _)) = src.read_fallible(&mut dst) {
                self.fault = Some((
                    src.cursor() as Vaddr,
                    src.remain().min(dst.avail()),
                    VmPerms::READ,
                ));
                return Err((err, len - dst.avail()));
            }
            self.advance(src.has_remain(), before - src.remain());
        }
        Ok(len - dst.avail())
    }

    fn advance(&mut self, partial: bool, count: usize) {
        if partial {
            self.offset += count;
        } else {
            self.index += 1;
            self.offset = 0;
        }
    }
}

/// A failed receive consumes neither ring slice. A send that committed its
/// first slice already returns a short success and must never be replayed.
pub(super) fn retry<T>(mut attempt: impl FnMut(&mut CopyCursor) -> Result<T>) -> Result<T> {
    let task = Task::current().unwrap();
    let Some(local) = task.as_thread_local() else {
        return attempt(&mut CopyCursor::default());
    };
    let mut last = None;
    loop {
        let mut cursor = CopyCursor::default();
        if let Some(result) = local.with_page_fault_disabled(|| attempt(&mut cursor)) {
            return result;
        }
        let (address, len, perms) = cursor.fault.ok_or_else(|| errno!(EFAULT))?;
        // Concurrent unmap or permission changes must not cause a retry loop.
        let position = (cursor.index, address);
        if local.is_page_fault_disabled() || last.is_some_and(|prev| prev >= position) {
            return Err(errno!(EFAULT));
        }
        last = Some(position);
        // Restrict faulting to the failed segment and the actual ring slice.
        // Resolve subsequent pages together to avoid copying a growing prefix
        // once per page on a large, untouched buffer.
        let end = address.checked_add(len).ok_or_else(|| errno!(EFAULT))?;
        let space = CurrentUserSpace::new(local);
        let mut addr = address;
        while addr < end {
            space
                .vmar()
                .handle_page_fault(&PageFaultInfo::new(addr, perms))
                .map_err(|_| errno!(EFAULT))?;
            addr = (addr & !(PAGE_SIZE - 1)).saturating_add(PAGE_SIZE);
        }
    }
}

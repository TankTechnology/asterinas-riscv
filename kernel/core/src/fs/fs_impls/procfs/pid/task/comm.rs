// SPDX-License-Identifier: MPL-2.0

use super::TidDirOps;
use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
    process::posix_thread::{AsPosixThread, ThreadName},
    thread::Thread,
};

/// Represents the inode at `/proc/[pid]/task/[tid]/comm` (and also `/proc/[pid]/comm`).
pub(super) struct CommFileOps(TidDirOps);

impl CommFileOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        // Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/fs/proc/base.c#L3336>
        ProcFile::new(Self(dir.clone()), parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOps for CommFileOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let Some(thread) = self.0.thread() else {
            return Err(errno!(ESRCH, "the thread does not exist"));
        };

        let posix_thread = thread.as_posix_thread().unwrap();
        let mut comm = posix_thread.thread_name().lock().as_bytes().to_vec();
        comm.push(b'\n');

        let mut vm_reader = VmReader::from(&comm[offset.min(comm.len())..]);
        let bytes_read = writer.write_fallible(&mut vm_reader)?;

        Ok(bytes_read)
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let Some(thread) = self.0.thread() else {
            return Err(errno!(ESRCH, "the thread does not exist"));
        };

        let total = reader.remain();
        let mut buf = [0u8; ThreadName::MAX_BYTES];
        let to_read = total.min(ThreadName::MAX_BYTES - 1);
        if to_read > 0 {
            let mut writer = VmWriter::from(&mut buf[..to_read]).to_fallible();
            reader.read_fallible(&mut writer)?;
        }
        // Drain any remaining bytes beyond MAX_BYTES - 1 to match Linux `comm_write`.
        if total > to_read {
            reader.skip(total - to_read);
        }

        // Stop at the first NUL or trailing newline.
        let end = buf[..to_read]
            .iter()
            .position(|&b| b == 0 || b == b'\n')
            .unwrap_or(to_read);
        buf[end] = 0;

        let cstr = CStr::from_bytes_until_nul(&buf[..=end])
            .map_err(|_| errno!(EINVAL, "invalid thread name"))?;
        let posix_thread = thread.as_posix_thread().unwrap();
        *posix_thread.thread_name().lock() = ThreadName::from_cstr_truncated(cstr);

        Ok(total)
    }
}

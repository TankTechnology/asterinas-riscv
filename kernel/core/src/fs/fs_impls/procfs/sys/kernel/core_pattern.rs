// SPDX-License-Identifier: MPL-2.0

use alloc::borrow::ToOwned;

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
    process::{
        UserNamespace, credentials::capabilities::CapSet, posix_thread::AsPosixThread,
        signal::core_dump::CORE_PATTERN,
    },
    security::lsm::hooks as lsm_hooks,
};

pub(super) struct CorePatternFileOps;

impl CorePatternFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOps for CorePatternFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let pattern = CORE_PATTERN.lock().clone();
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(
            printer,
            "{}",
            if pattern.is_empty() {
                "core.%p"
            } else {
                &pattern
            }
        )?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader) -> Result<usize> {
        if offset != 0 {
            return Err(Error::new(Errno::EINVAL));
        }
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            current_thread!().as_posix_thread().unwrap(),
            CapSet::SYS_ADMIN,
        ))?;
        let count = reader.remain();
        if count == 0 || count > 128 {
            return Err(Error::new(Errno::EINVAL));
        }
        let mut buf = [0; 128];
        reader
            .read_fallible(&mut VmWriter::from(&mut buf[..count]))
            .map_err(|(e, _)| e)?;

        let value = core::str::from_utf8(&buf[..count])
            .map_err(|_| Error::new(Errno::EINVAL))?
            .trim_end_matches('\n');
        if value.is_empty()
            || matches!(value, "." | "..")
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".%_-".contains(&b))
            || value.replace("%p", "").contains('%')
        {
            return Err(Error::new(Errno::EINVAL));
        }
        *CORE_PATTERN.lock() = value.to_owned();
        Ok(count)
    }
}

// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::mkmod,
        pipe::{pipe_max_size, set_pipe_max_size},
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
};

/// Represents the inode at `/proc/sys/fs/pipe-max-size`.
pub(super) struct PipeMaxSizeFileOps;

impl PipeMaxSizeFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        // Reference:
        // <https://elixir.bootlin.com/linux/v6.16.5/source/fs/pipe.c#L1366>
        ProcFile::new(Self, parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOps for PipeMaxSizeFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);

        writeln!(printer, "{}", pipe_max_size())?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let mut buf = [0u8; 32];
        let len = reader.remain();
        if len == 0 {
            return Ok(0);
        }
        if len > buf.len() {
            return Err(errno!(EINVAL, "the pipe capacity value is too long"));
        }
        let mut writer = VmWriter::from(&mut buf[..len]).to_fallible();
        reader.read_fallible(&mut writer).map_err(|(err, _)| err)?;
        let value = core::str::from_utf8(&buf[..len])
            .ok()
            .and_then(|text| text.trim().parse::<usize>().ok())
            .ok_or_else(|| errno!(EINVAL, "invalid pipe capacity"))?;
        set_pipe_max_size(value)?;
        Ok(len)
    }
}

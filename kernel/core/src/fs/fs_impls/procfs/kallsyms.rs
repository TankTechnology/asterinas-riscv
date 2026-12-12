// SPDX-License-Identifier: MPL-2.0

//! Root-readable kernel symbols for standard perf kernel map synthesis.

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
};

pub(super) struct KallsymsFileOps;

impl KallsymsFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(u+r))
    }
}

impl ProcFileOps for KallsymsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        crate::trace::kallsyms::render_from(offset, writer)
    }
}

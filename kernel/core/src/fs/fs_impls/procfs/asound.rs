// SPDX-License-Identifier: MPL-2.0

//! ALSA soundcard discovery entries under `/proc/asound`.

use aster_util::printer::VmPrinter;

use crate::{
    device::misc::sound::{has_capture_stream, has_sound_card, sound_card_name},
    fs::{
        file::{InodeType, mkmod},
        procfs::{
            StaticEntry,
            template::{
                ProcDir, ProcDirOps, ProcFile, ProcFileOps, ReaddirEntry,
                listed_entries_from_table, lookup_child_from_table, visit_listed_entries,
            },
        },
        vfs::inode::Inode,
    },
    prelude::*,
};

pub(super) struct AsoundDirOps;

impl AsoundDirOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(Self, parent, mkmod!(a+rx))
    }

    const ENTRIES: &'static [StaticEntry] = &[
        ("cards", InodeType::File, |parent| {
            ProcFile::new(CardsFileOps, parent, mkmod!(a+r))
        }),
        ("pcm", InodeType::File, |parent| {
            ProcFile::new(PcmFileOps, parent, mkmod!(a+r))
        }),
    ];
}

impl ProcDirOps for AsoundDirOps {
    fn lookup_child(&self, dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        lookup_child_from_table(name, Self::ENTRIES, |f| f(dir.this_weak().clone()))
            .ok_or_else(|| errno!(ENOENT, "asound proc entry does not exist"))
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        visit_listed_entries(offset, listed_entries_from_table(Self::ENTRIES), visit)
    }
}

struct CardsFileOps;

impl ProcFileOps for CardsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        if has_sound_card() {
            let name = sound_card_name();
            writeln!(
                printer,
                " 0 [{:<15}]: {} - Asterinas {}",
                name, name, name
            )?;
            writeln!(printer, "                      Asterinas {}", name)?;
        } else {
            writeln!(printer, "--- no soundcards ---")?;
        }
        Ok(printer.bytes_written())
    }
}

struct PcmFileOps;

impl ProcFileOps for PcmFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        if has_sound_card() {
            if has_capture_stream() {
                writeln!(
                    printer,
                    "00-00: virtio-sound : Asterinas Virtio Sound : playback 1 : capture 1"
                )?;
            } else {
                writeln!(
                    printer,
                    "00-00: virtio-sound : Asterinas Virtio Sound : playback 1"
                )?;
            }
        }
        Ok(printer.bytes_written())
    }
}

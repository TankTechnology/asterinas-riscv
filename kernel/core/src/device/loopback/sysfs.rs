// SPDX-License-Identifier: MPL-2.0

use super::*;

/// The `/sys/block/loopN/loop` node exposing the loop-specific attributes
/// (`backing_file`, `partscan`, `autoclear`, `sizelimit`).

pub(super) struct LoopInfoSysNode {
    fields: NormalNodeFields<Self>,
    device: Arc<Mutex<State>>,
}

impl Debug for LoopInfoSysNode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("loop")
    }
}
impl LoopInfoSysNode {
    pub(super) fn new(device: Arc<Mutex<State>>) -> Arc<Self> {
        let mut builder = SysAttrSetBuilder::new();
        for name in ["dio", "partscan", "autoclear", "backing_file", "sizelimit"] {
            builder.add(SysStr::from(name), SysPerms::DEFAULT_RO_ATTR_PERMS);
        }
        let attrs = builder
            .build()
            .expect("failed to build the loop info attribute set");

        Arc::new_cyclic(|weak_self| Self {
            fields: NormalNodeFields::new(SysStr::from("loop"), attrs, weak_self.clone()),
            device,
        })
    }
}

inherit_sys_leaf_node!(LoopInfoSysNode, fields, {
    fn read_attr_at(
        &self,
        name: &str,
        offset: usize,
        writer: &mut VmWriter,
    ) -> SysTreeResult<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        let binding = self.device.lock().binding.clone();
        let flags = binding.as_ref().map_or(0, |b| b.flags);
        match name {
            "dio" => writeln!(printer, "{}", u8::from(flags & LO_FLAGS_DIRECT_IO != 0))?,
            "partscan" => writeln!(printer, "{}", (flags & LO_FLAGS_PARTSCAN != 0) as u32)?,
            "autoclear" => writeln!(printer, "{}", (flags & LO_FLAGS_AUTOCLEAR != 0) as u32)?,
            "sizelimit" => writeln!(printer, "{}", binding.as_ref().map_or(0, |b| b.limit))?,
            "backing_file" => {
                if let Some(path) = binding.as_ref().map(|b| &b.path) {
                    writeln!(printer, "{}", path)?;
                } else {
                    writeln!(printer)?;
                }
            }
            _ => return Err(SysTreeError::AttributeError),
        }
        Ok(printer.bytes_written())
    }

    fn perms(&self) -> SysPerms {
        SysPerms::DEFAULT_RO_PERMS
    }
});

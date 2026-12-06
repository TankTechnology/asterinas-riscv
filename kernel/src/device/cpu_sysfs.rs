// SPDX-License-Identifier: MPL-2.0

//! The boot CPU set exported through sysfs.

use alloc::string::String;

use aster_systree::{
    BranchNodeFields, NormalNodeFields, Result as SysTreeResult, SysAttrSetBuilder, SysObj,
    SysPerms, SysStr, inherit_sys_branch_node, inherit_sys_leaf_node,
};
use aster_util::printer::VmPrinter;
use inherit_methods_macro::inherit_methods;
use ostd::cpu::{all_cpus, num_cpus};

use crate::prelude::*;

pub(super) fn build() -> SysTreeResult<Arc<dyn SysObj>> {
    let cpu = CpuRootSysNode::new();
    let publish_topology = has_single_package_topology();
    for cpu_id in all_cpus() {
        cpu.add_child(CpuSysNode::new(
            u32::from(cpu_id) as usize,
            publish_topology,
        )?)?;
    }
    Ok(cpu)
}

#[cfg(target_arch = "riscv64")]
fn has_single_package_topology() -> bool {
    let Some(tree) = ostd::arch::boot::DEVICE_TREE.get() else {
        return false;
    };
    let known_board = tree
        .root()
        .compatible()
        .all()
        .any(|name| name == "eswin,eic7700");
    if known_board {
        return true;
    }

    let Some(map) = tree.find_node("/cpus/cpu-map") else {
        return false;
    };
    let mut groups = map.children();
    let Some(group) = groups.next() else {
        return false;
    };
    groups.next().is_none()
        && group.name.starts_with("cluster")
        && group.children().count() == num_cpus()
        && group
            .children()
            .all(|core| core.name.starts_with("core") && core.property("cpu").is_some())
}

#[cfg(not(target_arch = "riscv64"))]
fn has_single_package_topology() -> bool {
    false
}

/// `/sys/devices/system/cpu`.
#[derive(Debug)]
struct CpuRootSysNode {
    fields: BranchNodeFields<dyn SysObj, Self>,
}

#[inherit_methods(from = "self.fields")]
impl CpuRootSysNode {
    fn new() -> Arc<Self> {
        let mut builder = SysAttrSetBuilder::new();
        for name in ["possible", "present", "online", "offline", "kernel_max"] {
            builder.add(SysStr::from(name), SysPerms::DEFAULT_RO_ATTR_PERMS);
        }
        let attrs = builder
            .build()
            .expect("failed to build the /sys/devices/system/cpu attribute set");
        Arc::new_cyclic(|weak_self| Self {
            fields: BranchNodeFields::new(SysStr::from("cpu"), attrs, weak_self.clone()),
        })
    }

    fn add_child(&self, new_child: Arc<dyn SysObj>) -> SysTreeResult<()>;
}

inherit_sys_branch_node!(CpuRootSysNode, fields, {
    fn read_attr_at(
        &self,
        name: &str,
        offset: usize,
        writer: &mut VmWriter,
    ) -> SysTreeResult<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        match name {
            // Every core this kernel describes is online for the whole boot.
            "possible" | "present" | "online" => writeln!(printer, "{}", cpu_list(0, num_cpus()))?,
            // An empty list, which is what Linux prints when none is offline.
            "offline" => writeln!(printer)?,
            "kernel_max" => writeln!(printer, "{}", num_cpus() - 1)?,
            _ => return Err(aster_systree::Error::AttributeError),
        }
        Ok(printer.bytes_written())
    }

    fn perms(&self) -> SysPerms {
        SysPerms::DEFAULT_RO_PERMS
    }
});

/// `/sys/devices/system/cpu/cpuN`.
#[derive(Debug)]
struct CpuSysNode {
    fields: BranchNodeFields<dyn SysObj, Self>,
}

#[inherit_methods(from = "self.fields")]
impl CpuSysNode {
    fn new(cpu_id: usize, publish_topology: bool) -> SysTreeResult<Arc<Self>> {
        let mut builder = SysAttrSetBuilder::new();
        builder.add(SysStr::from("online"), SysPerms::DEFAULT_RO_ATTR_PERMS);
        let attrs = builder
            .build()
            .expect("failed to build the per-cpu attribute set");
        let node = Arc::new_cyclic(|weak_self| Self {
            fields: BranchNodeFields::new(
                SysStr::from(alloc::format!("cpu{cpu_id}")),
                attrs,
                weak_self.clone(),
            ),
        });
        if publish_topology {
            node.add_child(TopologySysNode::new(cpu_id))?;
        }
        Ok(node)
    }

    fn add_child(&self, new_child: Arc<dyn SysObj>) -> SysTreeResult<()>;
}

inherit_sys_branch_node!(CpuSysNode, fields, {
    fn read_attr_at(
        &self,
        name: &str,
        offset: usize,
        writer: &mut VmWriter,
    ) -> SysTreeResult<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        match name {
            "online" => writeln!(printer, "1")?,
            _ => return Err(aster_systree::Error::AttributeError),
        }
        Ok(printer.bytes_written())
    }

    fn perms(&self) -> SysPerms {
        SysPerms::DEFAULT_RO_PERMS
    }
});

/// `/sys/devices/system/cpu/cpuN/topology`.
#[derive(Debug)]
struct TopologySysNode {
    fields: NormalNodeFields<Self>,
    cpu_id: usize,
}

impl TopologySysNode {
    fn new(cpu_id: usize) -> Arc<Self> {
        let mut builder = SysAttrSetBuilder::new();
        for name in [
            "core_id",
            "physical_package_id",
            "thread_siblings",
            "thread_siblings_list",
            "core_siblings",
            "core_siblings_list",
        ] {
            builder.add(SysStr::from(name), SysPerms::DEFAULT_RO_ATTR_PERMS);
        }
        let attrs = builder
            .build()
            .expect("failed to build the topology attribute set");
        Arc::new_cyclic(|weak_self| Self {
            fields: NormalNodeFields::new(SysStr::from("topology"), attrs, weak_self.clone()),
            cpu_id,
        })
    }
}

inherit_sys_leaf_node!(TopologySysNode, fields, {
    fn read_attr_at(
        &self,
        name: &str,
        offset: usize,
        writer: &mut VmWriter,
    ) -> SysTreeResult<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        match name {
            // One thread per core, one package: the core is its own thread
            // sibling and the whole machine is its core sibling.
            "core_id" => writeln!(printer, "{}", self.cpu_id)?,
            "physical_package_id" => writeln!(printer, "0")?,
            "thread_siblings_list" => writeln!(printer, "{}", cpu_list(self.cpu_id, 1))?,
            "core_siblings_list" => writeln!(printer, "{}", cpu_list(0, num_cpus()))?,
            "thread_siblings" => writeln!(printer, "{}", cpumask(self.cpu_id))?,
            "core_siblings" => writeln!(printer, "{}", cpumask_range(0, num_cpus()))?,
            _ => return Err(aster_systree::Error::AttributeError),
        }
        Ok(printer.bytes_written())
    }

    fn perms(&self) -> SysPerms {
        SysPerms::DEFAULT_RO_PERMS
    }
});

/// A CPU list in the form Linux uses: `0-3`, `0,2-3`, `1`.
fn cpu_list(first: usize, count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    if count == 1 {
        return alloc::format!("{}", first);
    }
    alloc::format!("{}-{}", first, first + count - 1)
}

/// A cpumask with a single CPU set, as one 32-bit hex word.
fn cpumask(cpu_id: usize) -> String {
    cpumask_range(cpu_id, 1)
}

/// A cpumask covering `[first, first + count)`, highest 32-bit word first.
fn cpumask_range(first: usize, count: usize) -> String {
    let end = first.saturating_add(count);
    let words = end.div_ceil(32).max(1);
    let mut text = String::new();
    for word in (0..words).rev() {
        let mut value: u32 = 0;
        for bit in 0..32 {
            let cpu = word * 32 + bit;
            if cpu >= first && cpu < end {
                value |= 1 << bit;
            }
        }
        if !text.is_empty() {
            text.push(',');
        }
        text.push_str(&alloc::format!("{:08x}", value));
    }
    text
}

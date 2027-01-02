// SPDX-License-Identifier: MPL-2.0

//! The boot CPU set exported through sysfs (`/sys/devices/system/cpu`).

use aster_systree::{
    AttrLessBranchNodeFields, BranchNodeFields, NormalNodeFields, Result as SysTreeResult,
    SysAttrSetBuilder, SysObj, SysPerms, SysStr, inherit_sys_branch_node, inherit_sys_leaf_node,
};
use aster_thermal::OppController;
use aster_util::printer::VmPrinter;
use inherit_methods_macro::inherit_methods;
use ostd::{
    cpu::{all_cpus, num_cpus},
    util::id_set::Id,
};
use spin::Once;

use crate::prelude::*;

static CPU_ROOT_NODE: Once<Arc<CpuRootSysNode>> = Once::new();
static CPUFREQ_ROOT_NODE: Once<Arc<CpufreqRootSysNode>> = Once::new();

pub(super) fn init_in_first_kthread() {
    let system_node = SystemSysNode::new();
    let cpu_node = build().expect("failed to build /sys/devices/system/cpu");
    CPU_ROOT_NODE.call_once(|| Arc::clone(&cpu_node));
    system_node
        .add_child(cpu_node)
        .expect("failed to attach cpu node under /sys/devices/system");
    aster_device::register_legacy_devices_node(system_node)
        .expect("failed to register /sys/devices/system");
}

/// Publishes an [`OppController`] as `/sys/devices/system/cpu/cpufreq/policy{id}`.
pub(super) fn attach_cpufreq_policy(id: usize, opp: Arc<dyn OppController>) {
    let Some(cpu_root) = CPU_ROOT_NODE.get() else {
        return;
    };
    let cpufreq_root = CPUFREQ_ROOT_NODE.call_once(|| {
        let node = CpufreqRootSysNode::new();
        if let Err(err) = cpu_root.add_child(Arc::clone(&node) as Arc<dyn SysObj>) {
            warn!(
                "cpufreq: failed to attach /sys/devices/system/cpu/cpufreq: {:?}",
                err
            );
        }
        node
    });
    let policy = CpufreqPolicySysNode::new(id, opp);
    if let Err(err) = cpufreq_root.add_child(policy) {
        warn!(
            "cpufreq: failed to attach /sys/devices/system/cpu/cpufreq/policy{}: {:?}",
            id, err
        );
    }
}

fn build() -> SysTreeResult<Arc<CpuRootSysNode>> {
    let cpu = CpuRootSysNode::new();
    let publish_topology = has_single_package_topology();
    for cpu_id in all_cpus() {
        cpu.add_child(CpuSysNode::new(cpu_id.as_usize(), publish_topology)?)?;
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

#[derive(Debug)]
struct SystemSysNode {
    fields: AttrLessBranchNodeFields<dyn SysObj, Self>,
}

#[inherit_methods(from = "self.fields")]
impl SystemSysNode {
    fn new() -> Arc<Self> {
        Arc::new_cyclic(|weak_self| Self {
            fields: AttrLessBranchNodeFields::new(SysStr::from("system"), weak_self.clone()),
        })
    }

    fn add_child(&self, new_child: Arc<dyn SysObj>) -> SysTreeResult<()>;
}

inherit_sys_branch_node!(SystemSysNode, fields, {
    fn perms(&self) -> SysPerms {
        SysPerms::DEFAULT_RO_PERMS
    }
});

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
            "possible" | "present" | "online" => writeln!(printer, "{}", cpu_list(0, num_cpus()))?,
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

fn cpu_list(first: usize, count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    if count == 1 {
        return alloc::format!("{}", first);
    }
    alloc::format!("{}-{}", first, first + count - 1)
}

fn cpumask(cpu_id: usize) -> String {
    cpumask_range(cpu_id, 1)
}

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

/// `/sys/devices/system/cpu/cpufreq`.
#[derive(Debug)]
struct CpufreqRootSysNode {
    fields: AttrLessBranchNodeFields<dyn SysObj, Self>,
}

#[inherit_methods(from = "self.fields")]
impl CpufreqRootSysNode {
    fn new() -> Arc<Self> {
        Arc::new_cyclic(|weak_self| Self {
            fields: AttrLessBranchNodeFields::new(SysStr::from("cpufreq"), weak_self.clone()),
        })
    }

    fn add_child(&self, new_child: Arc<dyn SysObj>) -> SysTreeResult<()>;
}

inherit_sys_branch_node!(CpufreqRootSysNode, fields, {
    fn perms(&self) -> SysPerms {
        SysPerms::DEFAULT_RO_PERMS
    }
});

/// `/sys/devices/system/cpu/cpufreq/policyN`.
#[derive(Debug)]
struct CpufreqPolicySysNode {
    fields: NormalNodeFields<Self>,
    opp: Arc<dyn OppController>,
}

impl CpufreqPolicySysNode {
    fn new(id: usize, opp: Arc<dyn OppController>) -> Arc<Self> {
        let mut builder = SysAttrSetBuilder::new();
        for name in [
            "scaling_cur_freq",
            "scaling_available_frequencies",
            "scaling_min_freq",
            "scaling_max_freq",
            "scaling_governor",
            "affected_cpus",
        ] {
            builder.add(SysStr::from(name), SysPerms::DEFAULT_RO_ATTR_PERMS);
        }
        let setspeed_perms = if opp.supports_set_freq() {
            SysPerms::DEFAULT_RW_ATTR_PERMS
        } else {
            SysPerms::DEFAULT_RO_ATTR_PERMS
        };
        builder.add(SysStr::from("scaling_setspeed"), setspeed_perms);
        let attrs = builder
            .build()
            .expect("failed to build the cpufreq policy attribute set");
        Arc::new_cyclic(|weak_self| Self {
            fields: NormalNodeFields::new(
                SysStr::from(alloc::format!("policy{id}")),
                attrs,
                weak_self.clone(),
            ),
            opp,
        })
    }
}

inherit_sys_leaf_node!(CpufreqPolicySysNode, fields, {
    fn read_attr_at(
        &self,
        name: &str,
        offset: usize,
        writer: &mut VmWriter,
    ) -> SysTreeResult<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        let freqs = self.opp.available_freqs_khz();
        match name {
            "scaling_cur_freq" | "scaling_setspeed" => {
                let khz = self
                    .opp
                    .cur_freq_khz()
                    .ok_or(aster_systree::Error::AttributeError)?;
                writeln!(printer, "{khz}")?;
            }
            "scaling_available_frequencies" => {
                for (i, khz) in freqs.iter().enumerate() {
                    if i > 0 {
                        write!(printer, " ")?;
                    }
                    write!(printer, "{khz}")?;
                }
                writeln!(printer)?;
            }
            "scaling_min_freq" => {
                let min_khz = freqs
                    .first()
                    .copied()
                    .ok_or(aster_systree::Error::AttributeError)?;
                writeln!(printer, "{min_khz}")?;
            }
            "scaling_max_freq" => {
                let max_khz = freqs
                    .last()
                    .copied()
                    .ok_or(aster_systree::Error::AttributeError)?;
                writeln!(printer, "{max_khz}")?;
            }
            "scaling_governor" => {
                if self.opp.supports_set_freq() {
                    writeln!(printer, "userspace")?;
                } else {
                    writeln!(printer, "performance")?;
                }
            }
            "affected_cpus" => {
                for cpu_id in all_cpus() {
                    if cpu_id.as_usize() > 0 {
                        write!(printer, " ")?;
                    }
                    write!(printer, "{}", cpu_id.as_usize())?;
                }
                writeln!(printer)?;
            }
            _ => return Err(aster_systree::Error::AttributeError),
        }
        Ok(printer.bytes_written())
    }

    fn write_attr(&self, name: &str, reader: &mut VmReader) -> SysTreeResult<usize> {
        if name != "scaling_setspeed" {
            return Err(aster_systree::Error::PermissionDenied);
        }
        if !self.opp.supports_set_freq() {
            return Err(aster_systree::Error::PermissionDenied);
        }
        let mut buf = [0u8; 64];
        let mut writer = VmWriter::from(buf.as_mut_slice());
        let len = reader
            .read_fallible(&mut writer)
            .map_err(|_| aster_systree::Error::PageFault)?;
        let text = core::str::from_utf8(&buf[..len])
            .map_err(|_| aster_systree::Error::InvalidOperation)?;
        let freq_khz = text
            .trim()
            .parse::<u32>()
            .map_err(|_| aster_systree::Error::InvalidOperation)?;
        self.opp
            .set_freq_khz(freq_khz)
            .map_err(|_| aster_systree::Error::InvalidOperation)?;
        Ok(len)
    }

    fn perms(&self) -> SysPerms {
        SysPerms::DEFAULT_RO_PERMS
    }
});

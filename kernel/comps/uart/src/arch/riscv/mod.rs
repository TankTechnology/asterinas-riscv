// SPDX-License-Identifier: MPL-2.0

use fdt::node::FdtNode;
use ostd::arch::{boot::DEVICE_TREE, irq::InterruptSourceInFdt};

mod dw_apb;
mod ns16550a;
mod sifive;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UartKind {
    DwApb,
    SiFive,
    Ns16550a,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ExplicitInterruptSourceError {
    MissingInterrupts,
    InvalidInterrupts,
    MissingInterruptParent,
    InvalidInterruptParent,
}

pub(super) fn init() {
    let device_tree = DEVICE_TREE.get().unwrap();

    if let Some(stdout_path) = device_tree
        .chosen()
        .stdout()
        .or_else(|| resolve_stdout_node(device_tree))
    {
        if let Some(kind) = classify_node(stdout_path) {
            init_node(kind, stdout_path);
            return;
        }
    }

    if let Some(dw_node) = device_tree.find_compatible(&dw_apb::FDT_COMPATIBLES) {
        dw_apb::init(dw_node);
        return;
    }

    if let Some(ns16550a_node) = device_tree.find_compatible(&ns16550a::FDT_COMPATIBLES) {
        ns16550a::init(ns16550a_node);
        return;
    }

    if let Some(sifive_node) = device_tree.find_compatible(&sifive::FDT_COMPATIBLES) {
        sifive::init(sifive_node);
    }
}

fn resolve_stdout_node<'a>(device_tree: &'a fdt::Fdt<'a>) -> Option<FdtNode<'a, 'a>> {
    let chosen = device_tree.find_node("/chosen")?;
    let raw = chosen
        .property("stdout-path")
        .or_else(|| chosen.property("linux,stdout-path"))?
        .as_str()?;
    let selector = raw.split_once(':').map_or(raw, |(path, _)| path);
    if selector.is_empty() {
        return None;
    }
    if selector.starts_with('/') {
        return device_tree.find_node(selector);
    }
    let alias_path = device_tree
        .find_node("/aliases")?
        .property(selector)?
        .as_str()?;
    device_tree.find_node(alias_path)
}

fn classify_node(node: FdtNode<'_, '_>) -> Option<UartKind> {
    if let Some(status) = node.property("status").and_then(|prop| prop.as_str())
        && !matches!(status, "ok" | "okay")
    {
        return None;
    }
    let compatibles = node.compatible()?;
    let mut has_ns16550a = false;
    for compat in compatibles.all() {
        if compat == "snps,dw-apb-uart" {
            return Some(UartKind::DwApb);
        }
        if compat == "sifive,uart0" {
            return Some(UartKind::SiFive);
        }
        has_ns16550a |= compat == "ns16550a";
    }
    has_ns16550a.then_some(UartKind::Ns16550a)
}

fn init_node(kind: UartKind, node: FdtNode<'_, '_>) {
    match kind {
        UartKind::DwApb => dw_apb::init(node),
        UartKind::SiFive => sifive::init(node),
        UartKind::Ns16550a => ns16550a::init(node),
    }
}

pub(super) fn parse_explicit_interrupt_source(
    fdt_node: FdtNode<'_, '_>,
) -> Result<InterruptSourceInFdt, ExplicitInterruptSourceError> {
    let interrupts = fdt_node
        .property("interrupts")
        .ok_or(ExplicitInterruptSourceError::MissingInterrupts)?;
    if interrupts.value.len() < size_of::<u32>() || !interrupts.value.len().is_multiple_of(4) {
        return Err(ExplicitInterruptSourceError::InvalidInterrupts);
    }
    let interrupt = u32::from_be_bytes(interrupts.value[..4].try_into().unwrap());

    let device_tree = DEVICE_TREE.get().unwrap();
    let interrupt_parent_prop = fdt_node
        .property("interrupt-parent")
        .or_else(|| {
            device_tree
                .find_node("/soc")
                .and_then(|soc| soc.property("interrupt-parent"))
        })
        .or_else(|| {
            device_tree
                .find_node("/")
                .and_then(|root| root.property("interrupt-parent"))
        })
        .ok_or(ExplicitInterruptSourceError::MissingInterruptParent)?;
    let interrupt_parent = interrupt_parent_prop
        .as_usize()
        .and_then(|val| u32::try_from(val).ok())
        .ok_or(ExplicitInterruptSourceError::InvalidInterruptParent)?;

    Ok(InterruptSourceInFdt {
        interrupt_parent,
        arguments: [interrupt],
    })
}

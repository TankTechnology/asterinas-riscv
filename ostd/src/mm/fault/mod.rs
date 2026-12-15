// SPDX-License-Identifier: MPL-2.0

//! Page fault handling.
//!
//! This module manages a handler that can address page faults occurring in the kernel due to
//! user-space addresses. For example, this occurs during [`FallibleVmRead::read_fallible`] and
//! [`FallibleVmWrite::write_fallible`].
//!
//! If the page fault is handled successfully, the read/write process continues and the fault
//! address is retried. Otherwise, those methods will return an error to indicate that the
//! read/write process cannot be completed.
//!
//! [`FallibleVmRead::read_fallible`]: super::FallibleVmRead::read_fallible
//! [`FallibleVmWrite::write_fallible`]: super::FallibleVmWrite::write_fallible

mod ex_table;

use spin::Once;

use crate::{
    arch::{cpu::context::CpuException, trap::TrapFrame},
    mm::{MAX_USERSPACE_VADDR, Vaddr, fault::ex_table::ExTable},
};

/// A handler that handles page faults caused by user-space addresses.
///
/// The page fault is described in [`CpuException`]. If it can be resolved successfully,
/// this method will return `Ok(())`. Otherwise, it should return `Err(())`.
pub type UserPageFaultHandler = fn(&CpuException) -> Result<(), ()>;

static USER_PAGE_FAULT_HANDLER: Once<UserPageFaultHandler> = Once::new();

/// Injects a custom handler for page faults that occur in the kernel and
/// are caused by user-space addresses.
///
/// The function may be called only once; subsequent calls take no effect.
pub fn inject_user_page_fault_handler(handler: UserPageFaultHandler) {
    USER_PAGE_FAULT_HANDLER.call_once(|| handler);
}

/// The common interface that every CPU architecture-specific [`TrapFrame`] implements.
pub(crate) trait TrapFrameApi {
    /// Sets the instruction pointer.
    fn set_instruction_pointer(&mut self, ip: usize);

    /// Gets the instruction pointer.
    fn instruction_pointer(&self) -> usize;
}

/// Handles page fault from user space.
pub(crate) fn handle_user_page_fault(
    f: &mut TrapFrame,
    exception: &CpuException,
    fault_addr: Vaddr,
) {
    // The actual user space implementation should be responsible
    // for providing mechanism to treat the 0 virtual address.
    if !(0..MAX_USERSPACE_VADDR).contains(&fault_addr) {
        panic!(
            "Cannot handle kernel page fault: {:#x?}; trapframe: {:#x?}",
            exception, f
        );
    }

    let handler = USER_PAGE_FAULT_HANDLER
        .get()
        .expect("a page fault handler is missing");

    // Resolving even a resident page can block on the VMAR lock. In
    // atomic mode, a fallible kernel access must take its exception-table
    // fixup instead. Faults without a registered fixup remain fatal.
    #[cfg(target_arch = "riscv64")]
    let may_resolve = !crate::task::atomic_mode::in_atomic_mode();
    #[cfg(not(target_arch = "riscv64"))]
    let may_resolve = true;

    if may_resolve && handler(exception).is_ok() {
        return;
    }

    // Use the exception table to recover to normal execution.
    let inst_addr = f.instruction_pointer();
    if let Some(new_addr) = ExTable::find_recovery_inst_addr(inst_addr) {
        f.set_instruction_pointer(new_addr);
    } else {
        panic!("Cannot handle user page fault; trapframe: {:#x?}", f);
    }
}

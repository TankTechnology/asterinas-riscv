// SPDX-License-Identifier: MPL-2.0

//! Kernel-native Copy-on-Write (COW) process memory checkpoint and time-travel restore.
//!
//! Enables AI Agent sandboxes to snapshot a warm process address space (`Vmar` + CPU
//! `UserContext`) in sub-millisecond time with zero physical page copies, and rewind
//! arbitrarily mutated heap/stack/mmap memory back to the checkpoint in a single `prctl`.

use alloc::collections::BTreeMap;

use ostd::arch::cpu::context::UserContext;

use crate::{
    prelude::*,
    process::process_vm::activate_vmar,
    vm::vmar::{Vmar, VmarHandle},
};

const MAX_CHECKPOINTS_PER_PROCESS: usize = 16;

struct VmCheckpoint {
    vmar: VmarHandle,
    user_ctx: UserContext,
}

/// Per-process table of saved COW memory checkpoints.
pub(crate) struct VmCheckpointTable {
    next_id: u64,
    entries: BTreeMap<u64, VmCheckpoint>,
}

impl VmCheckpointTable {
    pub(crate) const fn new() -> Self {
        Self {
            next_id: 1,
            entries: BTreeMap::new(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Captures a COW memory + register checkpoint of the calling single-threaded process.
/// Returns a positive `snap_id` on initial capture.
pub(crate) fn checkpoint_current(ctx: &Context, user_ctx: &UserContext) -> Result<u64> {
    if ctx.process.tasks().lock().as_slice().len() != 1 {
        return Err(errno!(
            EINVAL,
            "VM checkpoint requires a single-threaded process"
        ));
    }

    let snap_vmar = {
        let current_vmar = ctx.thread_local.vmar().borrow();
        let vmar = current_vmar
            .as_ref()
            .ok_or_else(|| errno!(EINVAL, "process has no active VMAR"))?;
        Vmar::fork_from(vmar, ctx.process.saved_pid())
    };

    let mut table = ctx.process.vm_checkpoints().lock();
    if table.entries.len() >= MAX_CHECKPOINTS_PER_PROCESS {
        return Err(errno!(ENOSPC, "too many active VM checkpoints"));
    }

    let snap_id = table.next_id;
    table.next_id = table.next_id.wrapping_add(1).max(1);
    table.entries.insert(
        snap_id,
        VmCheckpoint {
            vmar: snap_vmar,
            user_ctx: user_ctx.clone(),
        },
    );

    Ok(snap_id)
}

/// Rewinds the calling single-threaded process's entire address space and CPU registers
/// back to `snap_id` via COW clone of the saved checkpoint.
/// The checkpoint remains valid for repeated rollbacks until dropped.
pub(crate) fn restore_current(
    snap_id: u64,
    ctx: &Context,
    user_ctx: &mut UserContext,
) -> Result<()> {
    if ctx.process.tasks().lock().as_slice().len() != 1 {
        return Err(errno!(
            EINVAL,
            "VM restore requires a single-threaded process"
        ));
    }

    let (restored_vmar, saved_user_ctx) = {
        let table = ctx.process.vm_checkpoints().lock();
        let snap = table
            .entries
            .get(&snap_id)
            .ok_or_else(|| errno!(ENOENT, "VM checkpoint not found"))?;
        let cloned = Vmar::fork_from(&snap.vmar, ctx.process.saved_pid());
        (cloned, snap.user_ctx.clone())
    };

    let (vmar_guard, old_vmar) = activate_vmar(ctx, restored_vmar);
    drop(vmar_guard);
    drop(old_vmar);

    *user_ctx = saved_user_ctx;
    Ok(())
}

/// Releases one checkpoint (`snap_id > 0`) or all checkpoints (`snap_id == 0`).
pub(crate) fn drop_checkpoint(snap_id: u64, ctx: &Context) -> Result<()> {
    let mut table = ctx.process.vm_checkpoints().lock();
    if snap_id == 0 {
        table.entries.clear();
        return Ok(());
    }
    table
        .entries
        .remove(&snap_id)
        .ok_or_else(|| errno!(ENOENT, "VM checkpoint not found"))?;
    Ok(())
}

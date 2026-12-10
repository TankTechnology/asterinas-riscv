// SPDX-License-Identifier: MPL-2.0

use super::{SyscallReturn, statmount::read_mnt_id_req};
use crate::{fs::vfs::path::MNT_UNIQUE_ID_MIN, prelude::*};

/// Sentinel for `mnt_id_req::mnt_id` requesting the namespace root.
const LSMT_ROOT: u64 = u64::MAX;

/// `flags` bit: return descendants in descending `unique_id` order.
const LISTMOUNT_REVERSE: u32 = 1 << 0;

/// Upper bound on `nr_mnt_ids`.
/// Reference: <https://elixir.bootlin.com/linux/v6.17/source/fs/namespace.c#L6036>
const LISTMOUNT_NR_LIMIT: usize = 1_000_000;

pub(super) fn sys_listmount(
    req_ptr: Vaddr,
    mnt_ids_ptr: Vaddr,
    nr_mnt_ids: usize,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!(
        "req_ptr = 0x{:x}, mnt_ids_ptr = 0x{:x}, nr_mnt_ids = {}, flags = 0x{:x}",
        req_ptr, mnt_ids_ptr, nr_mnt_ids, flags,
    );

    if flags & !LISTMOUNT_REVERSE != 0 {
        return Err(errno!(EINVAL, "invalid listmount flags"));
    }
    let reverse = flags & LISTMOUNT_REVERSE != 0;

    if nr_mnt_ids > LISTMOUNT_NR_LIMIT {
        return Err(errno!(EOVERFLOW, "nr_mnt_ids too large"));
    }

    let user_space = ctx.user_space();

    // Validate the output buffer up front so an invalid pointer surfaces
    // as `EFAULT` before any namespace work is done.
    let mut mnt_ids_writer = user_space.writer(mnt_ids_ptr, nr_mnt_ids * size_of::<u64>())?;

    let (req, mnt_ns) = read_mnt_id_req(req_ptr, ctx)?;
    if req.mnt_id != LSMT_ROOT && req.mnt_id < MNT_UNIQUE_ID_MIN {
        return Err(errno!(EINVAL, "mnt_id is not a valid unique mount ID"));
    }
    if req.param != 0 && req.param < MNT_UNIQUE_ID_MIN {
        return Err(errno!(EINVAL, "param is not a valid unique mount ID"));
    }

    let parent_mount = if req.mnt_id == LSMT_ROOT {
        mnt_ns.root().clone()
    } else {
        mnt_ns
            .lookup_by_unique_id(req.mnt_id)
            .ok_or_else(|| errno!(ENOENT, "no such mount"))?
    };

    if nr_mnt_ids == 0 {
        return Ok(SyscallReturn::Return(0));
    }

    let mounts = mnt_ns.descendant_mounts_of(&parent_mount);
    let ids: Vec<_> = if reverse {
        mounts
            .rev()
            .map(|mount| mount.unique_id())
            .filter(|&id| req.param == 0 || id < req.param)
            .take(nr_mnt_ids)
            .collect()
    } else {
        mounts
            .map(|mount| mount.unique_id())
            .filter(|&id| id > req.param)
            .take(nr_mnt_ids)
            .collect()
    };

    for id in &ids {
        mnt_ids_writer.write_val(id)?;
    }

    Ok(SyscallReturn::Return(ids.len() as isize))
}

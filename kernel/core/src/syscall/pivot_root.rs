// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs::vfs::path::FsPath, prelude::*, process::pid_table, syscall::constants::MAX_FILENAME_LEN,
};

pub(super) fn sys_pivot_root(
    new_root_ptr: Vaddr,
    put_old_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    super::mount::check_mount_api_capability(ctx)?;

    let new_root_name = ctx
        .user_space()
        .read_cstring(new_root_ptr, MAX_FILENAME_LEN)?;
    let put_old_name = ctx
        .user_space()
        .read_cstring(put_old_ptr, MAX_FILENAME_LEN)?;

    debug!(
        "pivot_root: new_root = {:?}, put_old = {:?}",
        new_root_name, put_old_name
    );

    let new_root_name = new_root_name.to_string_lossy();
    let new_root_path = FsPath::try_from(new_root_name.as_ref())?;
    let put_old_name = put_old_name.to_string_lossy();
    let put_old_path = FsPath::try_from(put_old_name.as_ref())?;

    // Magic-link lookup can enter procfs and take the PID table/resolver
    // locks. Finish lookup before acquiring either exclusive lock.
    let fs_ref = ctx.thread_local.borrow_fs();
    let resolver_snapshot = fs_ref.resolver().read().clone();
    let new_root_path = resolver_snapshot.lookup(&new_root_path)?;
    let put_old_path = resolver_snapshot.lookup(&put_old_path)?;

    // TODO: Locking the global PID table here is a workaround. We need to use a
    // more suitable lock (i.e. the global mount lock or the namespace lock) to avoid deadlock.
    let pid_table = pid_table::pid_table_mut();
    let mut path_resolver = fs_ref.resolver().write();
    path_resolver.pivot_root(new_root_path, put_old_path, &pid_table, ctx)?;

    Ok(SyscallReturn::Return(0))
}

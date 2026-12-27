// SPDX-License-Identifier: MPL-2.0

use crate::{
    prelude::*,
    process::{CloneFlags, ContextUnshareAdminApi},
    syscall::SyscallReturn,
};

pub(super) fn sys_unshare(unshare_flags: u32, ctx: &Context) -> Result<SyscallReturn> {
    let mut flags = CloneFlags::from_bits(unshare_flags)
        .ok_or_else(|| errno!(EINVAL, "invalid `unshare` flags"))?;
    debug!("unshare flags = {:?}", flags);

    apply_implied_flags(&mut flags);
    check_flags(flags, ctx)?;

    // Do not detach shared state before the fallible namespace work succeeds.
    if flags.intersects(CloneFlags::CLONE_FS | CloneFlags::CLONE_NS_FLAGS) {
        ctx.unshare_fs_and_namespaces(flags)?;
    }

    if flags.contains(CloneFlags::CLONE_FILES) {
        let nr_open = crate::process::rlimit::SYSCTL_NR_OPEN
            .load(core::sync::atomic::Ordering::Relaxed) as usize;
        let mut table = ctx.thread_local.borrow_file_table_mut();
        let has_excess =
            crate::fs::file::file_table::WithFileTable::read_with(&mut table, |t| {
                t.has_fd_at_or_above(nr_open)
            });
        drop(table);
        if has_excess {
            return Err(errno!(EMFILE, "open file descriptors exceed nr_open limit"));
        }
        ctx.unshare_files();
    }

    if flags.contains(CloneFlags::CLONE_SYSVSEM) {
        ctx.unshare_sysvsem();
    }

    Ok(SyscallReturn::Return(0))
}

fn apply_implied_flags(flags: &mut CloneFlags) {
    if flags.contains(CloneFlags::CLONE_NEWUSER) {
        *flags |= CloneFlags::CLONE_THREAD | CloneFlags::CLONE_FS;
    }

    if flags.contains(CloneFlags::CLONE_NEWPID) {
        *flags |= CloneFlags::CLONE_THREAD;
    }

    if flags.contains(CloneFlags::CLONE_NEWIPC) {
        *flags |= CloneFlags::CLONE_SYSVSEM;
    }

    if flags.contains(CloneFlags::CLONE_SIGHAND) {
        *flags |= CloneFlags::CLONE_THREAD;
    }

    if flags.contains(CloneFlags::CLONE_NEWNS) {
        *flags |= CloneFlags::CLONE_FS;
    }
}

fn check_flags(flags: CloneFlags, ctx: &Context) -> Result<()> {
    const VALID_FLAGS: CloneFlags = CloneFlags::CLONE_NS_FLAGS
        .union(CloneFlags::CLONE_NEWNS)
        .union(CloneFlags::CLONE_FILES)
        .union(CloneFlags::CLONE_FS)
        .union(CloneFlags::CLONE_SYSVSEM)
        .union(CloneFlags::CLONE_THREAD)
        .union(CloneFlags::CLONE_VM)
        .union(CloneFlags::CLONE_SIGHAND);

    let invalid_flags = flags - VALID_FLAGS;
    if !invalid_flags.is_empty() {
        return Err(errno!(EINVAL, "unsupported `unshare` flags"));
    }

    if flags.intersects(CloneFlags::CLONE_THREAD | CloneFlags::CLONE_VM | CloneFlags::CLONE_SIGHAND)
        && ctx.process.tasks().lock().as_slice().len() != 1
    {
        return Err(errno!(
            EINVAL,
            "`CLONE_THREAD`, `CLONE_VM`, and `CLONE_SIGHAND` can be specified only if the process is single-threaded"
        ));
    }

    if flags.contains(CloneFlags::CLONE_VM) && ctx.user_space().vmar().has_multiple_handles() {
        return Err(errno!(
            EINVAL,
            "`CLONE_VM` can only be used when the VMAR is not shared"
        ));
    }

    Ok(())
}

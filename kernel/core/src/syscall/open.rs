// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs,
    fs::{
        file::{
            AccessMode, CreationFlags, FileLike, InodeHandle, InodeMode, InodeType, OpenArgs,
            StatusFlags,
            file_table::{FdFlags, FileTableInsert, RawFileDesc},
        },
        vfs::{
            inode::HardLinkability,
            path::{
                AT_FDCWD, EmptyPathStr, FsPath, LookupResult, Path, PathResolver, ResolveOptions,
                SymlinkPolicy,
            },
        },
    },
    prelude::*,
    process::credentials::capabilities::CapSet,
    security::lsm::hooks as lsm_hooks,
    syscall::constants::MAX_FILENAME_LEN,
};

pub(super) fn sys_openat(
    dirfd: RawFileDesc,
    path_addr: Vaddr,
    flags: u32,
    mode: u16,
    ctx: &Context,
) -> Result<SyscallReturn> {
    openat_with_policy(dirfd, path_addr, flags, mode, SymlinkPolicy::Follow, ctx)
}

pub(super) fn openat_with_policy(
    dirfd: RawFileDesc,
    path_addr: Vaddr,
    flags: u32,
    mode: u16,
    policy: SymlinkPolicy,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let user_space = ctx.user_space();
    let mut stack_buf = [0u8; 64];
    let heap_fallback;
    let path_str: &str = {
        let mut reader = user_space.reader(path_addr, stack_buf.len())?;
        let mut writer = VmWriter::from(&mut stack_buf[..]);
        let copied = match reader.read_fallible(&mut writer) {
            Ok(n) => n,
            Err((err, 0)) => return Err(err.into()),
            Err((_, n)) => n,
        };
        if let Some(nul_pos) = stack_buf[..copied].iter().position(|&b| b == 0)
            && let Ok(s) = core::str::from_utf8(&stack_buf[..nul_pos])
        {
            s
        } else {
            let cstr = user_space.read_cstring(path_addr, MAX_FILENAME_LEN)?;
            heap_fallback = Some(cstr.to_string_lossy().into_owned());
            heap_fallback.as_deref().unwrap()
        }
    };
    debug!(
        "dirfd = {}, path = {:?}, flags = {}, mode = {}",
        dirfd, path_str, flags, mode
    );

    let file_handle = {
        let fs_path = FsPath::from_fd_at(dirfd, path_str, EmptyPathStr::Reject)?;

        let fs_ref = ctx.thread_local.borrow_fs();
        let umask = fs_ref.umask().get();

        let path_resolver = fs_ref.resolver().read();
        if ctx.process.agent_policy().is_some() || ctx.process.landlock_domain().is_some() {
            let open_args =
                OpenArgs::from_flags_and_mode(flags, InodeMode::from_bits_truncate(mode))?;
            let is_write = open_args.access_mode.is_writable()
                || open_args.creation_flags.contains(CreationFlags::O_CREAT)
                || open_args.creation_flags.contains(CreationFlags::O_TRUNC);
            if path_str.starts_with('/') {
                if let Some(agent_policy) = ctx.process.agent_policy() {
                    agent_policy.check_open(path_str, is_write)?;
                }
                if let Some(domain) = ctx.process.landlock_domain() {
                    use crate::security::landlock::*;
                    let mut req = 0u64;
                    if open_args.creation_flags.contains(CreationFlags::O_CREAT) {
                        req |= LANDLOCK_ACCESS_FS_MAKE_REG;
                    }
                    if open_args.access_mode.is_writable() {
                        req |= LANDLOCK_ACCESS_FS_WRITE_FILE;
                    }
                    if open_args.creation_flags.contains(CreationFlags::O_TRUNC) {
                        req |= LANDLOCK_ACCESS_FS_TRUNCATE;
                    }
                    if req != 0 {
                        domain.check_fs(path_str, req)?;
                    }
                }
            }
        }
        let handle = do_open(&path_resolver, &fs_path, flags, mode, umask, policy, ctx)?;
        if ctx.process.agent_policy().is_some() || ctx.process.landlock_domain().is_some() {
            let open_args =
                OpenArgs::from_flags_and_mode(flags, InodeMode::from_bits_truncate(mode))?;
            let is_write = open_args.access_mode.is_writable()
                || open_args.creation_flags.contains(CreationFlags::O_CREAT)
                || open_args.creation_flags.contains(CreationFlags::O_TRUNC);
            let abs = path_resolver.make_abs_path(handle.path()).into_string();
            if let Some(agent_policy) = ctx.process.agent_policy() {
                agent_policy.check_open(&abs, is_write)?;
            }
            if let Some(domain) = ctx.process.landlock_domain() {
                use crate::security::landlock::*;
                let mut req = 0u64;
                if handle.path().type_() == InodeType::Dir {
                    if open_args.access_mode.is_readable() {
                        req |= LANDLOCK_ACCESS_FS_READ_DIR;
                    }
                } else {
                    if open_args.access_mode.is_readable() {
                        req |= LANDLOCK_ACCESS_FS_READ_FILE;
                    }
                    if open_args.access_mode.is_writable() {
                        req |= LANDLOCK_ACCESS_FS_WRITE_FILE;
                    }
                    if open_args.creation_flags.contains(CreationFlags::O_CREAT) {
                        req |= LANDLOCK_ACCESS_FS_MAKE_REG;
                    }
                    if open_args.creation_flags.contains(CreationFlags::O_TRUNC) {
                        req |= LANDLOCK_ACCESS_FS_TRUNCATE;
                    }
                }
                if req != 0 {
                    domain.check_fs(&abs, req)?;
                }
            }
        }
        handle
    };

    let notify_open =
        crate::fs::vfs::file_system::FsEventSubscriberStats::has_any_global_subscribers()
            && file_handle
                .path()
                .fs()
                .fs_event_subscriber_stats()
                .has_any_subscribers();
    let notify_handle = if notify_open {
        Some(file_handle.clone())
    } else {
        None
    };

    let fd = {
        let mut file_table = ctx.thread_local.borrow_file_table_mut();
        let fd_flags =
            if CreationFlags::from_bits_truncate(flags).contains(CreationFlags::O_CLOEXEC) {
                FdFlags::CLOEXEC
            } else {
                FdFlags::empty()
            };
        if let Some(table) = file_table.get_mut() {
            table
                .insert(file_handle, fd_flags)
                .map_err(|(err, _)| err)?
        } else {
            file_table.lock_and_insert(file_handle, fd_flags)?
        }
    };
    if let Some(handle) = notify_handle {
        fs::vfs::notify::on_open(handle.common());
    }
    Ok(SyscallReturn::Return(fd.into()))
}

pub(super) fn sys_open(
    path_addr: Vaddr,
    flags: u32,
    mode: u16,
    ctx: &Context,
) -> Result<SyscallReturn> {
    sys_openat(AT_FDCWD, path_addr, flags, mode, ctx)
}

pub(super) fn sys_creat(path_addr: Vaddr, mode: u16, ctx: &Context) -> Result<SyscallReturn> {
    let flags =
        AccessMode::O_WRONLY as u32 | CreationFlags::O_CREAT.bits() | CreationFlags::O_TRUNC.bits();
    sys_openat(AT_FDCWD, path_addr, flags, mode, ctx)
}

fn do_open(
    path_resolver: &PathResolver,
    fs_path: &FsPath,
    flags: u32,
    raw_mode: u16,
    umask: u16,
    policy: SymlinkPolicy,
    ctx: &Context,
) -> Result<Arc<dyn FileLike>> {
    let masked_mode = InodeMode::from_bits_truncate(raw_mode & !umask);
    let open_args = OpenArgs::from_flags_and_mode(flags, masked_mode)?;

    let lookup_res =
        path_resolver.lookup_with_policy(fs_path, open_args.follow_tail_link(), policy)?;
    if open_args.is_tmpfile() {
        return do_open_tmpfile(lookup_res.into_path()?, &open_args, raw_mode, umask);
    }

    let file_handle: Arc<dyn FileLike> = match lookup_res {
        LookupResult::Resolved(path) => {
            if open_args.status_flags.contains(StatusFlags::O_NOATIME)
                && !open_args.status_flags.contains(StatusFlags::O_PATH)
            {
                check_o_noatime_permission(&path, ctx)?;
            }
            Arc::new(path.open(open_args)?)
        }
        LookupResult::AtParent(result) => {
            if !open_args.creation_flags.contains(CreationFlags::O_CREAT)
                || open_args.status_flags.contains(StatusFlags::O_PATH)
            {
                return Err(errno!(ENOENT, "the file does not exist"));
            }
            if result.target_is_dir() {
                return Err(errno!(
                    EISDIR,
                    "O_CREAT is specified but the file is a directory"
                ));
            }

            let (parent, tail_name) = result.into_parent_and_basename();
            let _ = open_args.inode_mode;
            let create_mode = parent.effective_child_mode(raw_mode, umask);
            let new_path = parent.new_child(&tail_name, InodeType::File, create_mode)?;
            fs::vfs::notify::on_create(&parent, || tail_name.clone());

            // Don't check access mode for newly created file.
            Arc::new(InodeHandle::new_unchecked_access(
                new_path,
                open_args.access_mode,
                open_args.status_flags,
            )?)
        }
    };

    Ok(file_handle)
}

pub(super) fn openat2_with_resolve(
    dirfd: RawFileDesc,
    path_addr: Vaddr,
    flags: u32,
    mode: u16,
    policy: SymlinkPolicy,
    resolve: ResolveOptions,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let path = ctx.user_space().read_cstring(path_addr, MAX_FILENAME_LEN)?;
    let path = path.to_string_lossy();
    if path.is_empty() {
        return Err(errno!(ENOENT, "the path is empty"));
    }

    let file_handle = {
        let fs_ref = ctx.thread_local.borrow_fs();
        let umask = fs_ref.umask().get();
        let path_resolver = fs_ref.resolver().read();
        let open_args =
            OpenArgs::from_flags_and_mode(flags, InodeMode::from_bits_truncate(mode & !umask))?;
        let follow_tail = open_args.follow_tail_link();
        let lookup_res =
            path_resolver.lookup_openat2(dirfd, path.as_ref(), follow_tail, policy, resolve)?;
        open_lookup_result(lookup_res, open_args, mode, umask, ctx)?
    };

    let notify_open =
        crate::fs::vfs::file_system::FsEventSubscriberStats::has_any_global_subscribers()
            && file_handle
                .path()
                .fs()
                .fs_event_subscriber_stats()
                .has_any_subscribers();
    let notify_handle = if notify_open {
        Some(file_handle.clone())
    } else {
        None
    };

    let fd = {
        let mut file_table = ctx.thread_local.borrow_file_table_mut();
        let fd_flags =
            if CreationFlags::from_bits_truncate(flags).contains(CreationFlags::O_CLOEXEC) {
                FdFlags::CLOEXEC
            } else {
                FdFlags::empty()
            };
        if let Some(table) = file_table.get_mut() {
            table
                .insert(file_handle, fd_flags)
                .map_err(|(err, _)| err)?
        } else {
            file_table.lock_and_insert(file_handle, fd_flags)?
        }
    };
    if let Some(handle) = notify_handle {
        fs::vfs::notify::on_open(handle.common());
    }
    Ok(SyscallReturn::Return(fd.into()))
}

fn open_lookup_result(
    lookup_res: LookupResult,
    open_args: OpenArgs,
    raw_mode: u16,
    umask: u16,
    ctx: &Context,
) -> Result<Arc<dyn FileLike>> {
    if open_args.is_tmpfile() {
        return do_open_tmpfile(lookup_res.into_path()?, &open_args, raw_mode, umask);
    }

    match lookup_res {
        LookupResult::Resolved(path) => {
            if open_args.status_flags.contains(StatusFlags::O_NOATIME)
                && !open_args.status_flags.contains(StatusFlags::O_PATH)
            {
                check_o_noatime_permission(&path, ctx)?;
            }
            Ok(Arc::new(path.open(open_args)?))
        }
        LookupResult::AtParent(result) => {
            if !open_args.creation_flags.contains(CreationFlags::O_CREAT)
                || open_args.status_flags.contains(StatusFlags::O_PATH)
            {
                return Err(errno!(ENOENT, "the file does not exist"));
            }
            if result.target_is_dir() {
                return Err(errno!(
                    EISDIR,
                    "O_CREAT is specified but the file is a directory"
                ));
            }

            let (parent, tail_name) = result.into_parent_and_basename();
            let create_mode = parent.effective_child_mode(raw_mode, umask);
            let new_path = parent.new_child(&tail_name, InodeType::File, create_mode)?;
            fs::vfs::notify::on_create(&parent, || tail_name.clone());

            Ok(Arc::new(InodeHandle::new_unchecked_access(
                new_path,
                open_args.access_mode,
                open_args.status_flags,
            )?))
        }
    }
}

fn check_o_noatime_permission(path: &Path, ctx: &Context) -> Result<()> {
    // Linux `may_open` requires ownership or `CAP_FOWNER` for `O_NOATIME`.
    // Reference: <https://elixir.bootlin.com/linux/v6.18/source/fs/namei.c#L3591>.
    let metadata = path.metadata()?;
    let credentials = ctx.posix_thread.credentials();
    if credentials.fsuid() == metadata.uid {
        return Ok(());
    }
    let current_user_ns = ctx.thread_local.borrow_user_ns();
    let has_fowner = lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        current_user_ns.as_ref(),
        ctx.posix_thread,
        CapSet::FOWNER,
    ))
    .is_ok();
    if has_fowner {
        Ok(())
    } else {
        Err(errno!(EPERM, "O_NOATIME requires ownership or CAP_FOWNER"))
    }
}

fn do_open_tmpfile(
    dir_path: Path,
    open_args: &OpenArgs,
    raw_mode: u16,
    umask: u16,
) -> Result<Arc<dyn FileLike>> {
    // `O_EXCL` with `O_TMPFILE` is allowed by Linux, but it prevents the tmpfile
    // from being linked later by `linkat(..., AT_EMPTY_PATH)`.
    // Reference: <https://man7.org/linux/man-pages/man2/open.2.html>.
    let hard_linkability = if open_args.creation_flags.contains(CreationFlags::O_EXCL) {
        HardLinkability::Unlinkable
    } else {
        HardLinkability::Linkable
    };
    let create_mode = dir_path.effective_child_mode(raw_mode, umask);
    let tmpfile_path = dir_path.create_tmpfile(create_mode, hard_linkability)?;

    Ok(Arc::new(InodeHandle::new_unchecked_access(
        tmpfile_path,
        open_args.access_mode,
        open_args.status_flags,
    )?))
}

/// Create an owner-only new file in the crashing task's current directory.
/// Never follow links or replace a pre-existing name.
pub(crate) fn create_core(ctx: &Context, name: &str) -> Result<Arc<dyn FileLike>> {
    let path = FsPath::from_fd_at(AT_FDCWD, name, EmptyPathStr::Reject)?;
    let fs = ctx.thread_local.borrow_fs();
    let resolver = fs.resolver().read();
    let flags =
        AccessMode::O_WRONLY as u32 | CreationFlags::O_CREAT.bits() | CreationFlags::O_EXCL.bits();
    do_open(
        &resolver,
        &path,
        flags,
        0o600,
        fs.umask().get(),
        SymlinkPolicy::NoSymlinks,
        ctx,
    )
}

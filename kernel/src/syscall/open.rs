// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs,
    fs::{
        file::{
            AccessMode, CreationFlags, FileLike, InodeHandle, InodeMode, InodeType, OpenArgs,
            StatusFlags,
            file_table::{FdFlags, RawFileDesc, get_file_fast},
        },
        vfs::{
            inode::HardLinkability,
            path::{
                AT_FDCWD, EmptyPathStr, FsPath, LookupResult, Path, PathResolver, SymlinkPolicy,
            },
        },
    },
    prelude::*,
    syscall::constants::MAX_FILENAME_LEN,
};

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct OpenResolveOpts {
    pub policy: Option<SymlinkPolicy>,
    pub in_root: bool,
    pub beneath: bool,
    pub no_xdev: bool,
}

pub fn sys_openat(
    dirfd: RawFileDesc,
    path_addr: Vaddr,
    flags: u32,
    mode: u16,
    ctx: &Context,
) -> Result<SyscallReturn> {
    openat_with_resolve(
        dirfd,
        path_addr,
        flags,
        mode,
        OpenResolveOpts::default(),
        ctx,
    )
}

pub(super) fn openat_with_resolve(
    dirfd: RawFileDesc,
    path_addr: Vaddr,
    flags: u32,
    mode: u16,
    resolve: OpenResolveOpts,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let policy = resolve.policy.unwrap_or(SymlinkPolicy::Follow);
    let file_handle = ctx
        .user_space()
        .with_filename(path_addr, MAX_FILENAME_LEN, |path| {
            debug!(
                "dirfd = {}, path = {:?}, flags = {}, mode = {}",
                dirfd, path, flags, mode
            );
            let fs_ref = ctx.thread_local.borrow_fs();
            let umask = fs_ref.umask().get();

            let path_resolver = fs_ref.resolver().read();
            let res = if resolve.in_root || resolve.beneath || resolve.no_xdev {
                do_open_scoped(
                    &path_resolver,
                    dirfd,
                    path,
                    flags,
                    mode,
                    umask,
                    policy,
                    resolve,
                    ctx,
                )
            } else {
                let fs_path = FsPath::from_fd_at(dirfd, path, EmptyPathStr::Reject)?;
                do_open(&path_resolver, &fs_path, flags, mode, umask, policy)
            };
            res.map_err(|err| match err.error() {
                Errno::EINTR => Error::new(Errno::ERESTARTSYS),
                _ => err,
            })
        })?;

    let fd = {
        let file_table = ctx.thread_local.borrow_file_table();
        let mut file_table_locked = file_table.unwrap().write();
        let fd_flags =
            if CreationFlags::from_bits_truncate(flags).contains(CreationFlags::O_CLOEXEC) {
                FdFlags::CLOEXEC
            } else {
                FdFlags::empty()
            };
        file_table_locked.insert(file_handle.clone(), fd_flags)?
    };
    let file_like: Arc<dyn FileLike> = file_handle;
    fs::vfs::notify::on_open(&file_like);
    Ok(SyscallReturn::Return(fd.into()))
}

pub fn sys_open(path_addr: Vaddr, flags: u32, mode: u16, ctx: &Context) -> Result<SyscallReturn> {
    sys_openat(AT_FDCWD, path_addr, flags, mode, ctx)
}

pub fn sys_creat(path_addr: Vaddr, mode: u16, ctx: &Context) -> Result<SyscallReturn> {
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
) -> Result<Arc<dyn FileLike>> {
    let masked_mode = InodeMode::from_bits_truncate(raw_mode & !umask);
    let open_args = OpenArgs::from_flags_and_mode(flags, masked_mode)?;

    let lookup_res =
        path_resolver.lookup_with_policy(fs_path, open_args.follow_tail_link(), policy)?;
    finish_open_lookup(lookup_res, open_args, raw_mode, umask)
}

#[expect(clippy::too_many_arguments)]
fn do_open_scoped(
    path_resolver: &PathResolver,
    dirfd: RawFileDesc,
    raw_path: &str,
    flags: u32,
    raw_mode: u16,
    umask: u16,
    policy: SymlinkPolicy,
    resolve: OpenResolveOpts,
    ctx: &Context,
) -> Result<Arc<dyn FileLike>> {
    if raw_path.is_empty() {
        return_errno_with_message!(Errno::ENOENT, "the path is empty");
    }
    if resolve.beneath && raw_path.starts_with('/') {
        return_errno_with_message!(Errno::EXDEV, "absolute path is rejected by RESOLVE_BENEATH");
    }

    let base_root = if raw_path.starts_with('/') && !resolve.in_root {
        path_resolver.root().clone()
    } else if dirfd == AT_FDCWD {
        path_resolver.cwd().clone()
    } else {
        let mut file_table = ctx.thread_local.borrow_file_table_mut();
        let file = get_file_fast!(&mut file_table, dirfd.try_into()?);
        file.path().clone()
    };

    let rel = raw_path.trim_start_matches('/');
    if !rel.is_empty() && base_root.type_() != InodeType::Dir {
        return_errno_with_message!(Errno::ENOTDIR, "openat2 base fd is not a directory");
    }
    let masked_mode = InodeMode::from_bits_truncate(raw_mode & !umask);
    let open_args = OpenArgs::from_flags_and_mode(flags, masked_mode)?;
    let scoped = PathResolver::with_scoped_root(base_root);
    let lookup_res = scoped.lookup_scoped(
        rel,
        open_args.follow_tail_link(),
        policy,
        resolve.beneath,
        resolve.no_xdev,
    )?;
    finish_open_lookup(lookup_res, open_args, raw_mode, umask)
}

fn finish_open_lookup(
    lookup_res: LookupResult,
    open_args: OpenArgs,
    raw_mode: u16,
    umask: u16,
) -> Result<Arc<dyn FileLike>> {
    if open_args.is_tmpfile() {
        return do_open_tmpfile(lookup_res.into_path()?, &open_args, raw_mode, umask);
    }

    let file_handle: Arc<dyn FileLike> = match lookup_res {
        LookupResult::Resolved(path) => Arc::new(path.open(open_args)?),
        LookupResult::AtParent(result) => {
            if !open_args.creation_flags.contains(CreationFlags::O_CREAT)
                || open_args.status_flags.contains(StatusFlags::O_PATH)
            {
                return_errno_with_message!(Errno::ENOENT, "the file does not exist");
            }
            if result.target_is_dir() {
                return_errno_with_message!(
                    Errno::EISDIR,
                    "O_CREAT is specified but the file is a directory"
                );
            }

            let (parent, tail_name) = result.into_parent_and_basename();
            let create_mode = parent.effective_child_mode(raw_mode, umask);
            let new_path = parent.new_fs_child(&tail_name, InodeType::File, create_mode)?;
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

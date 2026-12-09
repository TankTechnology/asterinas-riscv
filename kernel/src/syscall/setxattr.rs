// SPDX-License-Identifier: MPL-2.0

use alloc::borrow::Cow;

use super::SyscallReturn;
use crate::{
    fs,
    fs::{
        file::{
            FileLike, StatusFlags,
            file_table::{RawFileDesc, get_file_fast},
        },
        vfs::{
            path::{AT_FDCWD, EmptyPathStr, FsPath, Path},
            xattr::{
                POSIX_ACL_ACCESS_XATTR_NAME, SECURITY_CAPABILITY_XATTR_NAME, XATTR_NAME_MAX_LEN,
                XATTR_VALUE_MAX_LEN, XattrName, XattrNamespace, XattrSetFlags,
                posix_acl_mode_from_access_xattr,
            },
        },
    },
    prelude::*,
    process::{UserNamespace, credentials::capabilities::CapSet},
    security::lsm::hooks as lsm_hooks,
    syscall::constants::MAX_FILENAME_LEN,
};

pub fn sys_setxattr(
    path_ptr: Vaddr,
    name_ptr: Vaddr,
    value_ptr: Vaddr,
    value_len: usize,
    flags: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let user_space = ctx.user_space();
    let path = user_space.read_cstring(path_ptr, MAX_FILENAME_LEN)?;

    setxattr(
        XattrFileCtx::Path(path),
        name_ptr,
        value_ptr,
        value_len,
        flags,
        &user_space,
        ctx,
    )?;

    Ok(SyscallReturn::Return(0))
}

pub fn sys_lsetxattr(
    path_ptr: Vaddr,
    name_ptr: Vaddr,
    value_ptr: Vaddr,
    value_len: usize,
    flags: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let user_space = ctx.user_space();
    let path = user_space.read_cstring(path_ptr, MAX_FILENAME_LEN)?;

    setxattr(
        XattrFileCtx::PathNoFollow(path),
        name_ptr,
        value_ptr,
        value_len,
        flags,
        &user_space,
        ctx,
    )?;

    Ok(SyscallReturn::Return(0))
}

pub fn sys_fsetxattr(
    raw_fd: RawFileDesc,
    name_ptr: Vaddr,
    value_ptr: Vaddr,
    value_len: usize,
    flags: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, raw_fd.try_into()?);

    let user_space = ctx.user_space();
    setxattr(
        XattrFileCtx::FileHandle(file),
        name_ptr,
        value_ptr,
        value_len,
        flags,
        &user_space,
        ctx,
    )?;

    Ok(SyscallReturn::Return(0))
}

fn setxattr(
    file_ctx: XattrFileCtx,
    name_ptr: Vaddr,
    value_ptr: Vaddr,
    value_len: usize,
    flags: i32,
    user_space: &CurrentUserSpace,
    ctx: &Context,
) -> Result<()> {
    let flags = XattrSetFlags::from_bits(flags as _)
        .ok_or_else(|| Error::with_message(Errno::EINVAL, "invalid xattr flags"))?;

    let name_cstr = read_xattr_name_cstr_from_user(name_ptr, user_space)?;
    let name_str = name_cstr.to_string_lossy();
    let xattr_name = parse_xattr_name(name_str.as_ref())?;
    check_xattr_namespace(xattr_name.namespace(), ctx)?;

    if value_len > XATTR_VALUE_MAX_LEN {
        return_errno_with_message!(Errno::E2BIG, "xattr value too long");
    }
    let mut value_reader = user_space.reader(value_ptr, value_len)?;

    let path = lookup_path_for_xattr(&file_ctx, ctx)?;
    path.check_mount_writable()?;
    check_xattr_write_permission(&path, xattr_name, ctx)?;
    if xattr_name.full_name() == POSIX_ACL_ACCESS_XATTR_NAME {
        let mut raw_acl = vec![0u8; value_len];
        if value_len > 0 {
            value_reader.read_fallible(&mut VmWriter::from(raw_acl.as_mut_slice()))?;
        }
        let mut mem_reader = VmReader::from(raw_acl.as_slice()).to_fallible();
        path.set_xattr(xattr_name, &mut mem_reader, flags)?;
        if let Ok(current_mode) = path.mode()
            && let Some(synced_mode) = posix_acl_mode_from_access_xattr(&raw_acl, current_mode)
        {
            let _ = path.set_mode(synced_mode);
        }
    } else {
        path.set_xattr(xattr_name, &mut value_reader, flags)?;
    }
    fs::vfs::notify::on_attr_change(&path);
    Ok(())
}

/// The context to describe the target file for xattr operations.
pub(super) enum XattrFileCtx<'a> {
    Path(CString),
    PathNoFollow(CString),
    FileHandle(Cow<'a, Arc<dyn FileLike>>),
}

pub(super) fn lookup_path_for_xattr<'a>(
    file_ctx: &'a XattrFileCtx<'a>,
    ctx: &'a Context,
) -> Result<Cow<'a, Path>> {
    let lookup_path_from_fs =
        |path: &CString, ctx: &Context, symlink_no_follow: bool| -> Result<Cow<'_, Path>> {
            let path = path.to_string_lossy();
            let fs_path = FsPath::from_fd_at(AT_FDCWD, &path, EmptyPathStr::Reject)?;
            let fs_ref = ctx.thread_local.borrow_fs();
            let path_resolver = fs_ref.resolver().read();
            let path = if symlink_no_follow {
                path_resolver.lookup_no_follow(&fs_path)?
            } else {
                path_resolver.lookup(&fs_path)?
            };
            Ok(Cow::Owned(path))
        };

    match file_ctx {
        XattrFileCtx::Path(path) => lookup_path_from_fs(path, ctx, false),
        XattrFileCtx::PathNoFollow(path) => lookup_path_from_fs(path, ctx, true),
        XattrFileCtx::FileHandle(file) => {
            let file = file.as_inode_handle_or_err()?;
            if file.status_flags().contains(StatusFlags::O_PATH) {
                return_errno_with_message!(Errno::EBADF, "the file is opened as a path");
            }
            let path = file.path();
            Ok(Cow::Borrowed(path))
        }
    }
}

pub(super) fn read_xattr_name_cstr_from_user(
    name_ptr: Vaddr,
    user_space: &CurrentUserSpace,
) -> Result<CString> {
    user_space
        .read_cstring(name_ptr, XATTR_NAME_MAX_LEN + 1)
        .map_err(|err| {
            if err.error() == Errno::ENAMETOOLONG {
                Error::with_message(Errno::ERANGE, "xattr name too long")
            } else {
                err
            }
        })
}

pub(super) fn parse_xattr_name(name_str: &str) -> Result<XattrName<'_>> {
    if name_str.is_empty() || name_str.len() > XATTR_NAME_MAX_LEN {
        return_errno_with_message!(Errno::ERANGE, "xattr name empty or too long");
    }

    let xattr_name = XattrName::try_from_full_name(name_str)
        .ok_or_else(|| Error::with_message(Errno::EOPNOTSUPP, "invalid xattr namespace"))?;
    Ok(xattr_name)
}

pub(super) fn check_xattr_namespace(namespace: XattrNamespace, ctx: &Context) -> Result<()> {
    if namespace != XattrNamespace::Trusted {
        return Ok(());
    }

    require_init_ns_capability(CapSet::SYS_ADMIN, ctx)
}

pub(super) fn check_xattr_write_permission(
    path: &Path,
    xattr_name: XattrName<'_>,
    ctx: &Context,
) -> Result<()> {
    match xattr_name.namespace() {
        XattrNamespace::User => Ok(()),
        XattrNamespace::Trusted => require_init_ns_capability(CapSet::SYS_ADMIN, ctx),
        XattrNamespace::Security => {
            if xattr_name.full_name() == SECURITY_CAPABILITY_XATTR_NAME {
                require_init_ns_capability(CapSet::SETFCAP, ctx)
            } else {
                require_init_ns_capability(CapSet::SYS_ADMIN, ctx)
            }
        }
        XattrNamespace::System => {
            if !matches!(
                xattr_name.full_name(),
                "system.posix_acl_access" | "system.posix_acl_default"
            ) {
                return_errno_with_message!(
                    Errno::EOPNOTSUPP,
                    "unsupported system extended attribute"
                );
            }
            let owner = path.owner()?;
            if ctx.posix_thread.credentials().fsuid() == owner {
                return Ok(());
            }
            require_init_ns_capability(CapSet::FOWNER, ctx)
        }
    }
}

fn require_init_ns_capability(capability: CapSet, ctx: &Context) -> Result<()> {
    if !ctx
        .posix_thread
        .credentials()
        .effective_capset()
        .contains(capability)
    {
        return_errno_with_message!(
            Errno::EPERM,
            "insufficient capabilities for extended attribute operation"
        );
    }

    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        UserNamespace::get_init_singleton().as_ref(),
        ctx.posix_thread,
        capability,
    ))
}

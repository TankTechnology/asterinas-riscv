// SPDX-License-Identifier: MPL-2.0

use super::{SyscallReturn, open::openat2_with_resolve};
use crate::{
    fs::{
        file::{CreationFlags, StatusFlags, file_table::RawFileDesc},
        vfs::path::{ResolveOptions, SymlinkPolicy},
    },
    prelude::*,
    util::CopyCompat,
};

/// Linux's `struct open_how`.
///
/// Reference: <https://man7.org/linux/man-pages/man2/openat2.2.html>
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

const _: () = assert!(size_of::<OpenHow>() == 24);

const RESOLVE_NO_XDEV: u64 = 0x01;
const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;
const RESOLVE_IN_ROOT: u64 = 0x10;
const RESOLVE_CACHED: u64 = 0x20;
const RESOLVE_KNOWN: u64 = RESOLVE_NO_XDEV
    | RESOLVE_NO_MAGICLINKS
    | RESOLVE_NO_SYMLINKS
    | RESOLVE_BENEATH
    | RESOLVE_IN_ROOT
    | RESOLVE_CACHED;

pub(super) fn sys_openat2(
    dirfd: RawFileDesc,
    path_addr: Vaddr,
    how_addr: Vaddr,
    size: usize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if size < size_of::<OpenHow>() {
        return Err(errno!(EINVAL, "open_how size is too small"));
    }
    if size > PAGE_SIZE {
        return Err(errno!(E2BIG, "open_how exceeds one page"));
    }

    let how: OpenHow = ctx.user_space().read_val_compat(how_addr, size)?;
    const VALID_FLAGS: u32 =
        CreationFlags::all().bits() | StatusFlags::all().bits() | (1 << 15) | 3;
    if how.flags & !u64::from(VALID_FLAGS) != 0 {
        return Err(errno!(EINVAL, "unknown open flag"));
    }
    let flags = how.flags as u32;
    let creation = CreationFlags::from_bits_truncate(flags);
    if how.mode & !0o7777 != 0
        || (how.mode != 0
            && !creation.intersects(CreationFlags::O_CREAT | CreationFlags::O_TMPFILE))
    {
        return Err(errno!(EINVAL, "invalid open mode"));
    }
    if how.resolve & !RESOLVE_KNOWN != 0 {
        return Err(errno!(EINVAL, "unknown RESOLVE flag in open_how"));
    }
    if how.resolve & RESOLVE_CACHED != 0 {
        return Err(errno!(EAGAIN, "RESOLVE_CACHED lookup miss"));
    }
    if (how.resolve & (RESOLVE_BENEATH | RESOLVE_IN_ROOT)) == (RESOLVE_BENEATH | RESOLVE_IN_ROOT) {
        return Err(errno!(
            EINVAL,
            "RESOLVE_BENEATH and RESOLVE_IN_ROOT are mutually exclusive"
        ));
    }

    let policy = if how.resolve & RESOLVE_NO_SYMLINKS != 0 {
        SymlinkPolicy::NoSymlinks
    } else if how.resolve & RESOLVE_NO_MAGICLINKS != 0 {
        SymlinkPolicy::NoMagicLinks
    } else {
        SymlinkPolicy::Follow
    };
    let resolve = ResolveOptions {
        no_xdev: how.resolve & RESOLVE_NO_XDEV != 0,
        beneath: how.resolve & RESOLVE_BENEATH != 0,
        in_root: how.resolve & RESOLVE_IN_ROOT != 0,
    };
    openat2_with_resolve(
        dirfd,
        path_addr,
        flags,
        how.mode as u16,
        policy,
        resolve,
        ctx,
    )
}

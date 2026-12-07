// SPDX-License-Identifier: MPL-2.0

use super::{
    SyscallReturn,
    open::{OpenResolveOpts, openat_with_resolve},
};
use crate::{
    fs::{
        file::{CreationFlags, StatusFlags, file_table::RawFileDesc},
        vfs::path::SymlinkPolicy,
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

/// `RESOLVE_*` bits from `linux/openat2.h`.
const RESOLVE_NO_XDEV: u64 = 0x01;
const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;
const RESOLVE_IN_ROOT: u64 = 0x10;
const RESOLVE_CACHED: u64 = 0x20;

/// All `RESOLVE_*` bits defined by Linux.
const RESOLVE_KNOWN: u64 = RESOLVE_NO_XDEV
    | RESOLVE_NO_MAGICLINKS
    | RESOLVE_NO_SYMLINKS
    | RESOLVE_BENEATH
    | RESOLVE_IN_ROOT
    | RESOLVE_CACHED;

const RESOLVE_SUPPORTED: u64 = RESOLVE_NO_XDEV
    | RESOLVE_NO_MAGICLINKS
    | RESOLVE_NO_SYMLINKS
    | RESOLVE_BENEATH
    | RESOLVE_IN_ROOT;

pub fn sys_openat2(
    dirfd: RawFileDesc,
    path_addr: Vaddr,
    how_addr: Vaddr,
    size: usize,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if size < size_of::<OpenHow>() {
        return_errno_with_message!(Errno::EINVAL, "open_how size is too small");
    }
    if size > PAGE_SIZE {
        return_errno_with_message!(Errno::E2BIG, "open_how exceeds one page");
    }

    let how: OpenHow = ctx.user_space().read_val_compat(how_addr, size)?;
    // O_LARGEFILE is accepted by the kernel even when libc defines it as zero.
    const VALID_FLAGS: u32 =
        CreationFlags::all().bits() | StatusFlags::all().bits() | (1 << 15) | 3;
    if how.flags & !u64::from(VALID_FLAGS) != 0 {
        return_errno_with_message!(Errno::EINVAL, "unknown open flag");
    }
    let flags = how.flags as u32;
    let creation = CreationFlags::from_bits_truncate(flags);
    if how.mode & !0o7777 != 0
        || (how.mode != 0
            && !creation.intersects(CreationFlags::O_CREAT | CreationFlags::O_TMPFILE))
    {
        return_errno_with_message!(Errno::EINVAL, "invalid open mode");
    }
    if flags & StatusFlags::O_PATH.bits() != 0 {
        let path_flags = StatusFlags::O_PATH.bits()
            | (CreationFlags::O_DIRECTORY | CreationFlags::O_NOFOLLOW | CreationFlags::O_CLOEXEC)
                .bits();
        if flags & !path_flags != 0 {
            return_errno_with_message!(Errno::EINVAL, "invalid flag for O_PATH");
        }
    }
    if how.resolve & !RESOLVE_KNOWN != 0 {
        return_errno_with_message!(Errno::EINVAL, "unknown RESOLVE flag in open_how");
    }
    if how.resolve & !RESOLVE_SUPPORTED != 0 {
        return_errno_with_message!(Errno::EAGAIN, "RESOLVE_CACHED lookup miss");
    }
    if (how.resolve & (RESOLVE_BENEATH | RESOLVE_IN_ROOT)) == (RESOLVE_BENEATH | RESOLVE_IN_ROOT) {
        return_errno_with_message!(
            Errno::EINVAL,
            "RESOLVE_BENEATH and RESOLVE_IN_ROOT are mutually exclusive"
        );
    }

    let policy = if how.resolve & RESOLVE_NO_SYMLINKS != 0 {
        SymlinkPolicy::NoSymlinks
    } else if how.resolve & RESOLVE_NO_MAGICLINKS != 0 {
        SymlinkPolicy::NoMagicLinks
    } else {
        SymlinkPolicy::Follow
    };
    let resolve = OpenResolveOpts {
        policy: Some(policy),
        in_root: how.resolve & RESOLVE_IN_ROOT != 0,
        beneath: how.resolve & RESOLVE_BENEATH != 0,
        no_xdev: how.resolve & RESOLVE_NO_XDEV != 0,
    };
    openat_with_resolve(dirfd, path_addr, flags, how.mode as u16, resolve, ctx)
}

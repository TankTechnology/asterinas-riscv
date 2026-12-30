// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::{
        file::file_table::{RawFileDesc, get_file_fast},
        vfs::{
            inode::Metadata,
            path::{AT_FDCWD, EmptyPathStr, FsPath},
        },
    },
    prelude::*,
    syscall::constants::MAX_FILENAME_LEN,
    time::timespec_t,
};

pub(super) fn sys_fstat(
    raw_fd: RawFileDesc,
    stat_buf_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!("fd = {}, stat_buf_addr = 0x{:x}", raw_fd, stat_buf_ptr);

    let mut file_table = ctx.thread_local.borrow_file_table_mut();
    let file = get_file_fast!(&mut file_table, raw_fd.try_into()?);

    let stat = Stat::new(file.path().metadata()?, ctx);
    ctx.user_space().write_val(stat_buf_ptr, &stat)?;

    Ok(SyscallReturn::Return(0))
}

pub(super) fn sys_stat(
    filename_ptr: Vaddr,
    stat_buf_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    sys_fstatat(AT_FDCWD, filename_ptr, stat_buf_ptr, 0, ctx)
}

pub(super) fn sys_lstat(
    filename_ptr: Vaddr,
    stat_buf_ptr: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    sys_fstatat(
        AT_FDCWD,
        filename_ptr,
        stat_buf_ptr,
        StatFlags::AT_SYMLINK_NOFOLLOW.bits(),
        ctx,
    )
}

pub(super) fn sys_fstatat(
    dirfd: RawFileDesc,
    filename_ptr: Vaddr,
    stat_buf_ptr: Vaddr,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let user_space = ctx.user_space();
    let flags = StatFlags::from_bits(flags).ok_or_else(|| errno!(EINVAL, "invalid flags"))?;

    // Zero-allocation stack fast path for short UTF-8 paths (< 64 bytes = 1 cache line).
    let mut stack_buf = [0u8; 64];
    let heap_fallback;
    let filename_str: &str = {
        let mut reader = user_space.reader(filename_ptr, stack_buf.len())?;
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
            let cstr = user_space.read_cstring(filename_ptr, MAX_FILENAME_LEN)?;
            heap_fallback = Some(cstr.to_string_lossy().into_owned());
            heap_fallback.as_deref().unwrap()
        }
    };

    debug!(
        "dirfd = {}, filename = {:?}, stat_buf_ptr = 0x{:x}, flags = {:?}",
        dirfd, filename_str, stat_buf_ptr, flags
    );

    let path = {
        let fs_path =
            FsPath::from_fd_at(dirfd, filename_str, EmptyPathStr::AllowIfFlag(flags.bits()))?;

        let fs_ref = ctx.thread_local.borrow_fs();
        let path_resolver = fs_ref.resolver().read();
        if flags.contains(StatFlags::AT_SYMLINK_NOFOLLOW) {
            path_resolver.lookup_no_follow(&fs_path)?
        } else {
            path_resolver.lookup(&fs_path)?
        }
    };

    let stat = Stat::new(path.metadata()?, ctx);
    user_space.write_val(stat_buf_ptr, &stat)?;
    Ok(SyscallReturn::Return(0))
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug)]
    struct StatFlags: u32 {
        const AT_EMPTY_PATH       = 1 << 12;
        const AT_NO_AUTOMOUNT     = 1 << 11;
        const AT_SYMLINK_NOFOLLOW = 1 << 8;
    }
}

/// File status; `struct stat` in Linux.
///
/// This is the x86_64-specific version.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.16.9/source/arch/x86/include/uapi/asm/stat.h#L83>.
#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct Stat {
    /// Device.
    st_dev: u64,
    /// File serial number.
    st_ino: u64,
    /// Link count.
    st_nlink: u64,
    /// File mode.
    st_mode: u32,
    /// User ID of the file's owner.
    st_uid: u32,
    /// Group ID of the file's group.
    st_gid: u32,
    /// Padding bytes.
    __pad0: u32,
    /// Device number, if device.
    st_rdev: u64,
    /// Total size, in bytes
    st_size: i64,
    /// Optimal block size for I/O.
    st_blksize: i64,
    /// Number 512-byte blocks allocated.
    st_blocks: i64,
    /// Time of last access.
    st_atime: timespec_t,
    /// Time of last modification.
    st_mtime: timespec_t,
    /// Time of last status change.
    st_ctime: timespec_t,
    /// Unused fields.
    __unused: [i64; 3],
}

/// File status; `struct stat` in Linux.
///
/// This is the generic version that is used by most popular 64-bit architectures except x86_64.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.16.9/source/include/uapi/asm-generic/stat.h#L24>.
#[cfg(not(target_arch = "x86_64"))]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct Stat {
    /// Device.
    st_dev: u64,
    /// File serial number.
    st_ino: u64,
    /// File mode.
    st_mode: u32,
    /// Link count.
    st_nlink: u32,
    /// User ID of the file's owner.
    st_uid: u32,
    /// Group ID of the file's group.
    st_gid: u32,
    /// Device number, if device.
    st_rdev: u64,
    /// Padding bytes.
    __pad1: u64,
    /// Size of file, in bytes.
    st_size: i64,
    /// Optimal block size for I/O.
    st_blksize: i32,
    /// Padding bytes.
    __pad2: i32,
    /// Number 512-byte blocks allocated.
    st_blocks: i64,
    /// Time of last access.
    st_atime: timespec_t,
    /// Time of last modification.
    st_mtime: timespec_t,
    /// Time of last status change.
    st_ctime: timespec_t,
    /// Unused fields.
    __unused4: u32,
    /// Unused fields.
    __unused5: u32,
}

impl Stat {
    #[cfg_attr(
        not(target_arch = "x86_64"),
        expect(clippy::inconsistent_struct_constructor)
    )]
    fn new(info: Metadata, ctx: &Context) -> Self {
        let user_ns = ctx.thread_local.borrow_user_ns();
        Self {
            st_dev: info.container_dev_id.as_encoded_u64(),
            st_ino: info.ino,
            st_nlink: info.nr_hard_links as _,
            st_mode: info.type_ as u32 | info.mode.bits() as u32,
            st_uid: user_ns.map_kuid(info.uid).into(),
            st_gid: user_ns.map_kgid(info.gid).into(),
            st_rdev: info.self_dev_id.map_or(0, |id| id.as_encoded_u64()),
            st_size: info.size as i64,
            st_blksize: info.optimal_block_size as _,
            st_blocks: info.nr_sectors_allocated as _,
            st_atime: info.last_access_at.into(),
            st_mtime: info.last_modify_at.into(),
            st_ctime: info.last_meta_change_at.into(),
            ..Default::default()
        }
    }
}

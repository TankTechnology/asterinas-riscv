// SPDX-License-Identifier: MPL-2.0

//! `name_to_handle_at` and `open_by_handle_at`: produce and consume opaque file
//! handles so user space (e.g. systemd) can identify and re-open a file by a
//! stable identity rather than by path.
//!
//! A file handle is a `struct file_handle` in user space:
//!
//! ```c
//! struct file_handle {
//!     unsigned int handle_bytes; // size of f_handle[]
//!     int handle_type;           // opaque type tag
//!     unsigned char f_handle[];  // opaque payload
//! };
//! ```
//!
//! Asterinas encodes a bare little-endian 64-bit inode number as the payload.
//! The encoding and decoding are entirely in-kernel, so the tag and payload are
//! opaque to user space; they only need to round-trip through
//! `open_by_handle_at`.

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::{
        file::{
            CreationFlags, FileLike, InodeMode, InodeType, OpenArgs,
            file_table::{FdFlags, FileTableInsert, RawFileDesc, get_file_fast},
        },
        vfs::path::{AT_FDCWD, EmptyPathStr, FsPath, Path},
    },
    prelude::*,
    syscall::constants::MAX_FILENAME_LEN,
};

/// The `handle_type` tag written into `struct file_handle`. Opaque to user space.
const FILE_HANDLE_TYPE_INO64: i32 = 0x81;

/// Payload size: little-endian `u64` inode number plus `u32` mount ID.
const FILE_HANDLE_SIZE: u32 = 12;

/// Linux `MAX_HANDLE_SZ`.
const MAX_HANDLE_SZ: u32 = 128;

bitflags! {
    struct NameToHandleFlags: u32 {
        const AT_EMPTY_PATH = 0x1000;
        const AT_SYMLINK_FOLLOW = 0x400;
    }
}

pub(super) fn sys_name_to_handle_at(
    dirfd: RawFileDesc,
    pathname_ptr: Vaddr,
    handle_ptr: Vaddr,
    mount_id_ptr: Vaddr,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let user_space = ctx.user_space();
    let pathname = user_space.read_cstring(pathname_ptr, MAX_FILENAME_LEN)?;
    let flags = NameToHandleFlags::from_bits(flags)
        .ok_or_else(|| errno!(EINVAL, "invalid name_to_handle_at flags"))?;

    // Resolve the path to an inode. By default the final component is *not*
    // followed when it is a symlink; `AT_SYMLINK_FOLLOW` opts in to following.
    let path = {
        let pathname = pathname.to_string_lossy();
        let fs_path = FsPath::from_fd_at(
            dirfd,
            pathname.as_ref(),
            EmptyPathStr::AllowIfFlag(flags.bits()),
        )?;
        let fs_ref = ctx.thread_local.borrow_fs();
        let resolver = fs_ref.resolver().read();
        if flags.contains(NameToHandleFlags::AT_SYMLINK_FOLLOW) {
            resolver.lookup(&fs_path)?
        } else {
            resolver.lookup_no_follow(&fs_path)?
        }
    };

    let ino = path.inode().ino();
    let mount_id = path.mount_node().id() as i32;
    let mut handle = [0u8; FILE_HANDLE_SIZE as usize];
    handle[..8].copy_from_slice(&ino.to_le_bytes());
    handle[8..].copy_from_slice(&(mount_id as u32).to_le_bytes());

    // Validate user buffers and handle_bytes bounds before filesystem handle
    // encoding (matching Linux's do_name_to_handle ordering): handle pointer
    // read access, mount_id write access, MAX_HANDLE_SZ upper bound, and finally
    // EOVERFLOW for an undersized buffer.
    let handle_bytes: u32 = user_space.read_val(handle_ptr)?;
    user_space.write_val(mount_id_ptr, &0i32)?;
    if handle_bytes > MAX_HANDLE_SZ {
        return Err(errno!(EINVAL, "file handle bytes exceeds MAX_HANDLE_SZ"));
    }
    if handle_bytes < FILE_HANDLE_SIZE {
        user_space.write_val(handle_ptr, &FILE_HANDLE_SIZE)?;
        return Err(errno!(EOVERFLOW, "file handle buffer too small"));
    }
    path.inode().fs().directory_by_id(ino)?;
    user_space.write_val(handle_ptr, &FILE_HANDLE_SIZE)?;
    user_space.write_val(handle_ptr + 4, &FILE_HANDLE_TYPE_INO64)?;
    user_space.write_bytes(handle_ptr + 8, handle.as_slice())?;

    // The mount id lets `open_by_handle_at` pin the right mount to interpret
    // the handle against.
    user_space.write_val(mount_id_ptr, &mount_id)?;

    Ok(SyscallReturn::Return(0))
}

pub(super) fn sys_open_by_handle_at(
    mount_fd: RawFileDesc,
    handle_ptr: Vaddr,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let user_space = ctx.user_space();

    use crate::{process::credentials::capabilities::CapSet, security::lsm::hooks};
    hooks::on_capable(hooks::CapableContext::new(
        crate::process::UserNamespace::get_init_singleton().as_ref(),
        ctx.posix_thread,
        CapSet::DAC_READ_SEARCH,
    ))?;
    // Read handle size first; Linux returns EINVAL for zero or oversized
    // handle_bytes (before inspecting handle_type).
    let handle_bytes: u32 = user_space.read_val(handle_ptr)?;
    if handle_bytes == 0 || handle_bytes > MAX_HANDLE_SZ {
        return Err(errno!(EINVAL, "invalid handle_bytes"));
    }

    // Resolve `mount_fd` to a path on the target mount. AT_FDCWD resolves to cwd;
    // invalid fd numbers fail with EBADF; non-path fds fail with ESTALE below via
    // mount mismatch or filesystem handle lookup failure.
    let mount_path: Path = if mount_fd == AT_FDCWD {
        let fs_ref = ctx.thread_local.borrow_fs();
        fs_ref.resolver().read().cwd().clone()
    } else {
        if mount_fd < 0 {
            return Err(errno!(EBADF, "invalid mount fd"));
        }
        let fd = mount_fd.try_into()?;
        let mut file_table = ctx.thread_local.borrow_file_table_mut();
        let file = get_file_fast!(&mut file_table, fd);
        file.path().clone()
    };

    let handle_type: i32 = user_space.read_val(handle_ptr + 4)?;
    if handle_type != FILE_HANDLE_TYPE_INO64 || handle_bytes != FILE_HANDLE_SIZE {
        return Err(errno!(ESTALE, "invalid file handle type or size"));
    }
    let mut fh = [0u8; FILE_HANDLE_SIZE as usize];
    user_space.read_bytes(handle_ptr + 8, &mut fh)?;
    let ino = u64::from_le_bytes(fh[..8].try_into().unwrap());
    let handle_mount_id = u32::from_le_bytes(fh[8..].try_into().unwrap());

    let mount = mount_path.mount_node().clone();
    if handle_mount_id != mount.id() as u32 {
        return Err(errno!(ESTALE, "file handle belongs to a different mount"));
    }
    let inode = mount
        .fs()
        .directory_by_id(ino)
        .map_err(|_| errno!(ESTALE, "cannot decode file handle inode"))?;
    if inode.type_() == InodeType::SymLink {
        return Err(errno!(ELOOP, "file handle refers to a symlink"));
    }

    let open_args = OpenArgs::from_flags_and_mode(flags, InodeMode::from_bits_truncate(0))?;
    let path = Path::from_inode_and_mount(mount, inode);
    let file_handle: Arc<dyn FileLike> = Arc::new(path.open(open_args)?);

    let fd = {
        let file_table = ctx.thread_local.borrow_file_table();
        let fd_flags =
            if CreationFlags::from_bits_truncate(flags).contains(CreationFlags::O_CLOEXEC) {
                FdFlags::CLOEXEC
            } else {
                FdFlags::empty()
            };
        file_table.lock_and_insert(file_handle, fd_flags)?
    };

    Ok(SyscallReturn::Return(fd.into()))
}

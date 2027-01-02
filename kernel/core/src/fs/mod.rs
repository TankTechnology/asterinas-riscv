// SPDX-License-Identifier: MPL-2.0

pub mod file;
mod fs_impls;
pub(crate) mod initramfs;
pub(crate) mod pipe;
pub(crate) mod rootfs;
pub(crate) mod thread_info;
pub mod utils;
pub mod vfs;

pub use fs_impls::devtmpfs;
pub(crate) use fs_impls::{
    cgroupfs, configfs, devpts, exfat, ext4, fuse, procfs, pseudofs, ramfs, sysfs, tmpfs,
};

use crate::{
    fs::{
        file::{AccessMode, InodeType, OpenArgs, file_table::FdFlags, mkmod},
        vfs::{
            path::{FsPath, Path, PathResolver, PerMountFlags},
            registry::FsAndRoot,
        },
    },
    init,
    prelude::*,
};

pub(crate) fn init() {
    vfs::init();
    fs_impls::init();
}

pub(crate) fn init_on_each_cpu() {
    fs_impls::init_on_each_cpu();
}

pub(crate) fn init_in_first_kthread(path_resolver: &PathResolver) {
    fs_impls::init_in_first_kthread();
    initramfs::init_in_first_kthread(path_resolver).unwrap();
}

pub(crate) fn init_in_first_process(ctx: &Context) {
    let fs = ctx.thread_local.borrow_fs();
    let path_resolver = fs.resolver().read();

    let dev_path = lookup_or_create_dev(&path_resolver).unwrap();
    dev_path
        .mount(
            FsAndRoot::new(devtmpfs::singleton().clone()),
            PerMountFlags::default(),
            Some("devtmpfs".to_string()),
            ctx,
        )
        .unwrap();
    if init::booted_from_rootfs() || cfg!(target_arch = "riscv64") {
        crate::device::pty::init_in_first_process(&path_resolver, ctx).unwrap();
        crate::device::shm::init_in_first_process(&path_resolver, ctx).unwrap();
    }

    // Initialize the file table for the first process.
    let tty_path = FsPath::try_from("/dev/console").unwrap();
    let stdin = {
        let open_args = OpenArgs::from_modes(AccessMode::O_RDONLY, mkmod!(u+r));
        path_resolver
            .lookup(&tty_path)
            .unwrap()
            .open(open_args)
            .unwrap()
    };
    let stdout = {
        let open_args = OpenArgs::from_modes(AccessMode::O_WRONLY, mkmod!(u+w));
        path_resolver
            .lookup(&tty_path)
            .unwrap()
            .open(open_args)
            .unwrap()
    };
    let stderr = {
        let open_args = OpenArgs::from_modes(AccessMode::O_WRONLY, mkmod!(u+w));
        path_resolver
            .lookup(&tty_path)
            .unwrap()
            .open(open_args)
            .unwrap()
    };

    let file_table = ctx.thread_local.borrow_file_table();
    let mut file_table_locked = file_table.write();

    file_table_locked
        .insert(Arc::new(stdin), FdFlags::empty())
        .map_err(|(err, _)| err)
        .unwrap();
    file_table_locked
        .insert(Arc::new(stdout), FdFlags::empty())
        .map_err(|(err, _)| err)
        .unwrap();
    file_table_locked
        .insert(Arc::new(stderr), FdFlags::empty())
        .map_err(|(err, _)| err)
        .unwrap();
}

fn lookup_or_create_dev(path_resolver: &PathResolver) -> Result<Path> {
    match path_resolver.lookup(&FsPath::try_from("/dev")?) {
        Err(error) if error.error() == Errno::ENOENT => {
            path_resolver
                .root()
                .new_child("dev", InodeType::Dir, mkmod!(a+rx, u+w))
        }
        result => result,
    }
}

/// Reads an entire regular file from the current task's VFS namespace into a
/// byte vector, validating that its size lies within `min_size..=max_size`.
///
/// Intended for Layer 2 hardware drivers loading firmware or operator binaries
/// from `/lib/firmware/...` or similar VFS paths.
pub fn read_vfs_file(
    path_str: &str,
    min_size: usize,
    max_size: usize,
) -> core::result::Result<Vec<u8>, &'static str> {
    let current_task = ostd::task::Task::current().ok_or("no_current_task")?;
    let thread_local = current_task.as_thread_local().ok_or("no_thread_local")?;
    let fs_path = FsPath::try_from(path_str).map_err(|_| "invalid_vfs_path")?;
    let path = thread_local
        .borrow_fs()
        .resolver()
        .read()
        .lookup(&fs_path)
        .map_err(|_| "vfs_file_not_found")?;
    let size = path.inode().size();
    if !(min_size..=max_size).contains(&size) {
        return Err("vfs_file_bad_size");
    }
    let mut buf = vec![0u8; size];
    let mut off = 0usize;
    while off < size {
        let n = path
            .inode()
            .read_bytes_at(off, &mut buf[off..])
            .map_err(|_| "vfs_file_read_failed")?;
        if n == 0 {
            break;
        }
        off += n;
    }
    buf.truncate(off);
    Ok(buf)
}

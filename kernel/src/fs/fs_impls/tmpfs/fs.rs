// SPDX-License-Identifier: MPL-2.0

use crate::{
    fs::{
        file::{InodeMode, mkmod},
        ramfs::RamFs,
        vfs::{
            file_system::FileSystem,
            registry::{FsCreationCtx, FsProperties, FsType},
        },
    },
    prelude::*,
    process::{Gid, Uid, UserNamespace},
};

/// The temporary file system uses ramfs with a per-mount page pool.
pub type TmpFs = RamFs;

pub(in crate::fs) fn default_max_blocks() -> usize {
    crate::vm::mem_total() / PAGE_SIZE / 2
}

struct MountOptions {
    mode: InodeMode,
    uid: Uid,
    gid: Gid,
    max_blocks: usize,
}

impl Default for MountOptions {
    fn default() -> Self {
        Self {
            // The default is a world-writable sticky directory (01777).
            mode: mkmod!(a+rwx) | InodeMode::S_ISVTX,
            uid: Uid::new_root(),
            gid: Gid::new_root(),
            max_blocks: default_max_blocks(),
        }
    }
}

impl MountOptions {
    fn parse(args: &str, user_ns: &UserNamespace) -> Result<Self> {
        let mut options = Self::default();
        for option in args.split(',') {
            let (key, value) = option.split_once('=').unwrap_or((option, ""));
            let invalid_option =
                |_| Error::with_message(Errno::EINVAL, "invalid tmpfs mount option");
            match key {
                "mode" => {
                    let bits = u32::from_str_radix(value, 8).map_err(invalid_option)?;
                    options.mode = InodeMode::from_bits_truncate((bits & 0o7777) as u16);
                }
                "uid" => options.uid = user_ns.make_kuid(value.parse().map_err(invalid_option)?)?,
                "gid" => options.gid = user_ns.make_kgid(value.parse().map_err(invalid_option)?)?,
                "size" => options.max_blocks = parse_size(value)?,
                "nr_blocks" => options.max_blocks = parse_quantity(value)?,
                _ => {}
            }
        }
        Ok(options)
    }
}

fn parse_size(value: &str) -> Result<usize> {
    let bytes = if let Some(percent) = value.strip_suffix('%') {
        let percent = percent.parse::<usize>().map_err(|_| invalid_size())?;
        crate::vm::mem_total()
            .checked_mul(percent)
            .ok_or_else(invalid_size)?
            / 100
    } else {
        parse_quantity(value)?
    };
    Ok(bytes.div_ceil(PAGE_SIZE))
}

fn parse_quantity(value: &str) -> Result<usize> {
    let (digits, unit) = match value.as_bytes().last().map(u8::to_ascii_lowercase) {
        Some(unit @ (b'k' | b'm' | b'g' | b't' | b'p' | b'e')) => {
            let power = b"kmgtpe".iter().position(|&suffix| suffix == unit).unwrap() + 1;
            (&value[..value.len() - 1], 10 * power)
        }
        _ => (value, 0),
    };
    let number = digits.parse::<usize>().map_err(|_| invalid_size())?;
    let multiplier = 1usize.checked_shl(unit as u32).ok_or_else(invalid_size)?;
    number.checked_mul(multiplier).ok_or_else(invalid_size)
}

fn invalid_size() -> Error {
    Error::with_message(Errno::EINVAL, "invalid tmpfs mount size")
}

// The inode counts remain an approximation until tmpfs implements inode limits.
pub(in crate::fs) fn default_max_inodes() -> usize {
    crate::vm::mem_total() / PAGE_SIZE / 2
}

pub(super) struct TmpFsType;

impl FsType for TmpFsType {
    type Key = ();

    fn name(&self) -> &'static str {
        "tmpfs"
    }

    fn properties(&self) -> FsProperties {
        FsProperties::empty()
    }

    fn create(&self, fs_creation_ctx: &mut FsCreationCtx) -> Result<Arc<dyn FileSystem>> {
        let options = if let Some(args) = fs_creation_ctx.args() {
            MountOptions::parse(
                args,
                &fs_creation_ctx.task_ctx().thread_local.borrow_user_ns(),
            )?
        } else {
            MountOptions::default()
        };
        Ok(TmpFs::new_tmpfs_mount(
            options.max_blocks,
            options.mode,
            (options.uid, options.gid),
        ))
    }

    fn sysnode(&self) -> Option<Arc<dyn aster_systree::SysNode>> {
        None
    }
}

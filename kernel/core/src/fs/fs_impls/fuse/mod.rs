// SPDX-License-Identifier: MPL-2.0

//! Userspace filesystems served by a file descriptor on /dev/fuse.
//!
//! This transport is independent of virtio-fs. Mounting never requires the
//! daemon to have entered its request loop. Unmount and last device close
//! both terminate the connection.

mod channel;
mod handle;
mod inode;

use aster_fuse::FUSE_ROOT_ID;
use channel::Connection;
pub(crate) use channel::{Channel, register_device};
use inode::Node;

use crate::{
    fs::{
        file::{
            AccessMode, InodeMode, InodeType,
            file_table::{RawFileDesc, get_file_fast},
        },
        pseudofs::AnonDeviceId,
        utils::NAME_MAX,
        vfs::{
            file_system::{FileSystem, FsEventSubscriberStats, SuperBlock},
            inode::{Inode, Metadata},
            registry::{FsCreationCtx, FsProperties, FsType},
        },
    },
    prelude::*,
    process::{Gid, Uid, posix_thread::AsPosixThread},
};

pub(super) fn init() {
    crate::fs::vfs::registry::register(&FuseType).unwrap();
}

struct FuseType;

#[derive(Default)]
struct MountOptions {
    fd: Option<RawFileDesc>,
    uid: Option<u32>,
    gid: Option<u32>,
    root: Option<u16>,
    max_read: Option<usize>,
    default_permissions: bool,
}

impl MountOptions {
    fn parse(args: &str) -> Result<Self> {
        let mut options = Self::default();
        for item in args.split(',') {
            let (name, value) = item.split_once('=').unwrap_or((item, ""));
            match name {
                "fd" if options.fd.is_none() => {
                    options.fd = Some(value.parse().map_err(|_| errno!(EINVAL))?)
                }
                "user_id" if options.uid.is_none() => {
                    options.uid = Some(value.parse().map_err(|_| errno!(EINVAL))?)
                }
                "group_id" if options.gid.is_none() => {
                    options.gid = Some(value.parse().map_err(|_| errno!(EINVAL))?)
                }
                "rootmode" if options.root.is_none() => {
                    options.root = Some(u16::from_str_radix(value, 8).map_err(|_| errno!(EINVAL))?)
                }
                "max_read" if options.max_read.is_none() => {
                    options.max_read = Some(value.parse().map_err(|_| errno!(EINVAL))?)
                }
                "default_permissions" if value.is_empty() => options.default_permissions = true,
                // Do not accept allow_other or silently weaken access checks.
                _ => return Err(errno!(EINVAL, "unsupported or duplicate FUSE mount option")),
            }
        }
        Ok(options)
    }
}

impl FsType for FuseType {
    type Key = ();
    fn name(&self) -> &'static str {
        "fuse"
    }
    fn properties(&self) -> FsProperties {
        FsProperties::empty()
    }
    fn sysnode(&self) -> Option<Arc<dyn aster_systree::SysNode>> {
        None
    }
    fn create(&self, creation: &mut FsCreationCtx) -> Result<Arc<dyn FileSystem>> {
        let opts = MountOptions::parse(creation.args().ok_or_else(|| errno!(EINVAL))?)?;
        let ctx = creation.ctx().ok_or_else(|| errno!(EINVAL))?;
        let uid = Uid::new(opts.uid.ok_or_else(|| errno!(EINVAL))?);
        let gid = Gid::new(opts.gid.ok_or_else(|| errno!(EINVAL))?);
        let root = opts.root.ok_or_else(|| errno!(EINVAL))?;
        if InodeType::from_raw_mode(root)? != InodeType::Dir {
            return Err(errno!(EINVAL, "invalid FUSE root mode"));
        }
        let creds = ctx.posix_thread.credentials();
        if uid != creds.ruid() || gid != creds.rgid() {
            return Err(errno!(EPERM, "FUSE mount must belong to its caller"));
        }
        let fd = opts.fd.ok_or_else(|| errno!(EINVAL))?;
        let connection = {
            let mut table = ctx.thread_local.borrow_file_table_mut();
            let file = get_file_fast!(&mut table, fd.try_into()?);
            let handle = file.as_inode_handle_or_err()?;
            if handle.access_mode() != AccessMode::O_RDWR {
                return Err(errno!(EBADF));
            }
            handle
                .downcast_open_file::<Channel>()?
                .ok_or_else(|| errno!(EINVAL))?
                .0
                .clone()
        };
        let dev = AnonDeviceId::acquire().ok_or_else(|| errno!(ENOSPC))?;
        let mut metadata =
            Metadata::new_dir(1, InodeMode::from_bits_truncate(root), PAGE_SIZE, dev.id());
        metadata.uid = uid;
        metadata.gid = gid;
        connection.attach()?;
        Ok(Arc::new_cyclic(|fs| FuseFs {
            root: Node::new(fs.clone(), FUSE_ROOT_ID, metadata),
            nodes: SpinLock::new(BTreeMap::new()),
            connection,
            uid,
            gid,
            max_read: opts
                .max_read
                .unwrap_or(channel::CHUNK)
                .clamp(1, channel::CHUNK),
            sb: SuperBlock::new(0x65735546, PAGE_SIZE, NAME_MAX, dev.id()),
            _device: dev,
            events: FsEventSubscriberStats::new(),
        }))
    }
}

struct FuseFs {
    root: Arc<Node>,
    nodes: SpinLock<BTreeMap<u64, Weak<Node>>>,
    connection: Arc<Connection>,
    uid: Uid,
    gid: Gid,
    max_read: usize,
    sb: SuperBlock,
    _device: AnonDeviceId,
    events: FsEventSubscriberStats,
}

impl FuseFs {
    fn check_owner(&self) -> Result<()> {
        let thread = current_thread!();
        let posix = thread.as_posix_thread().ok_or_else(|| errno!(EACCES))?;
        let creds = posix.credentials();
        if [creds.ruid(), creds.euid(), creds.suid(), creds.fsuid()]
            .iter()
            .any(|uid| *uid != self.uid)
            || [creds.rgid(), creds.egid(), creds.sgid(), creds.fsgid()]
                .iter()
                .any(|gid| *gid != self.gid)
        {
            return Err(errno!(EACCES));
        }
        Ok(())
    }
}

impl FileSystem for FuseFs {
    fn name(&self) -> &'static str {
        "fuse"
    }
    fn sync(&self) -> Result<()> {
        Ok(())
    }
    fn root_inode(&self) -> Arc<dyn Inode> {
        self.root.clone()
    }
    fn sb(&self) -> SuperBlock {
        self.sb.clone()
    }
    fn max_name_len(&self) -> usize {
        NAME_MAX
    }
    fn fs_event_subscriber_stats(&self) -> &FsEventSubscriberStats {
        &self.events
    }
    fn options(&self) -> Option<String> {
        Some(alloc::format!(
            "user_id={},group_id={}",
            u32::from(self.uid),
            u32::from(self.gid)
        ))
    }
}
impl Drop for FuseFs {
    fn drop(&mut self) {
        self.connection.disconnect();
    }
}

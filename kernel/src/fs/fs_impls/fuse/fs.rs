// SPDX-License-Identifier: MPL-2.0

//! `"fuse"` and `"fuseblk"` VFS filesystem registration, mount option parsing,
//! `/sys/fs/fuse/connections` sysfs node, and `FuseFs` superblock implementation.

use aster_fuse::{EntryReply, FUSE_ROOT_ID, StatfsOperation};
use aster_systree::{
    AttrLessBranchNodeFields, SysNode, SysObj, SysPerms, SysStr, inherit_sys_branch_node,
};
use device_id::DeviceId;
use inherit_methods_macro::inherit_methods;
use spin::Once;

use super::{
    conn::{AttrVersion, FuseConn},
    dev::FuseDevFile,
    inode::{FuseInode, InodeCache},
};
use crate::{
    fs::{
        file::{
            InodeHandle, InodeMode, InodeType,
            file_table::{RawFileDesc, get_file_fast},
        },
        pseudofs::AnonDeviceId,
        utils::NAME_MAX,
        vfs::{
            file_system::{FileSystem, FsEventSubscriberStats, SuperBlock},
            inode::Inode,
            registry::{FsCreationCtx, FsProperties, FsType},
        },
    },
    prelude::*,
    process::{Gid, Uid},
};

/// `FUSE_SUPER_MAGIC` (`0x65735546`, `"FUse"`).
const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;
const DEFAULT_BLOCK_SIZE: usize = 4096;

pub(super) struct FuseFsType;
pub(super) struct FuseBlkFsType;
pub(super) struct FuseCtlFsType;

pub(super) static FUSE_FS_TYPE: FuseFsType = FuseFsType;
pub(super) static FUSEBLK_FS_TYPE: FuseBlkFsType = FuseBlkFsType;
pub(super) static FUSECTL_FS_TYPE: FuseCtlFsType = FuseCtlFsType;

static FUSE_SYSFS_NODE: Once<Arc<FuseSysNode>> = Once::new();

#[derive(Debug)]
struct FuseSysNode {
    fields: AttrLessBranchNodeFields<dyn SysObj, Self>,
}

#[inherit_methods(from = "self.fields")]
impl FuseSysNode {
    fn new(name: &'static str) -> Arc<Self> {
        Arc::new_cyclic(|weak_self| Self {
            fields: AttrLessBranchNodeFields::new(SysStr::from(name), weak_self.clone()),
        })
    }

    fn add_child(&self, new_child: Arc<dyn SysObj>) -> aster_systree::Result<()>;
}

inherit_sys_branch_node!(FuseSysNode, fields, {
    fn perms(&self) -> SysPerms {
        SysPerms::DEFAULT_RO_PERMS
    }
});

fn fuse_sysnode() -> Arc<dyn SysNode> {
    FUSE_SYSFS_NODE
        .call_once(|| {
            let root = FuseSysNode::new("fuse");
            let connections = FuseSysNode::new("connections");
            root.add_child(connections as Arc<dyn SysObj>)
                .expect("failed to build /sys/fs/fuse/connections");
            root
        })
        .clone()
}

impl FsType for FuseFsType {
    type Key = ();

    fn name(&self) -> &'static str {
        "fuse"
    }

    fn properties(&self) -> FsProperties {
        FsProperties::empty()
    }

    fn create(&self, fs_creation_ctx: &mut FsCreationCtx) -> Result<Arc<dyn FileSystem>> {
        create_fuse_fs("fuse", false, fs_creation_ctx)
    }

    fn sysnode(&self) -> Option<Arc<dyn SysNode>> {
        Some(fuse_sysnode())
    }
}

impl FsType for FuseBlkFsType {
    type Key = ();

    fn name(&self) -> &'static str {
        "fuseblk"
    }

    fn properties(&self) -> FsProperties {
        FsProperties::NEED_DISK
    }

    fn create(&self, fs_creation_ctx: &mut FsCreationCtx) -> Result<Arc<dyn FileSystem>> {
        create_fuse_fs("fuseblk", true, fs_creation_ctx)
    }

    fn sysnode(&self) -> Option<Arc<dyn SysNode>> {
        None
    }
}

impl FsType for FuseCtlFsType {
    type Key = ();

    fn name(&self) -> &'static str {
        "fusectl"
    }

    fn properties(&self) -> FsProperties {
        FsProperties::empty()
    }

    fn create(&self, _fs_creation_ctx: &mut FsCreationCtx) -> Result<Arc<dyn FileSystem>> {
        Ok(crate::fs::ramfs::RamFs::new_fusectl())
    }

    fn sysnode(&self) -> Option<Arc<dyn SysNode>> {
        None
    }
}

#[derive(Debug)]
struct FuseMountOptions {
    fd: RawFileDesc,
    rootmode: u32,
    user_id: u32,
    group_id: u32,
    allow_other: bool,
    blksize: usize,
    subtype: Option<String>,
}

impl FuseMountOptions {
    fn parse(args: Option<&str>, need_blksize_default: bool) -> Result<Self> {
        let args = args
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "missing FUSE mount options"))?;

        let mut fd: Option<RawFileDesc> = None;
        let mut rootmode: Option<u32> = None;
        let mut user_id: Option<u32> = None;
        let mut group_id: Option<u32> = None;
        let mut allow_other = false;
        let mut blksize = if need_blksize_default {
            512
        } else {
            DEFAULT_BLOCK_SIZE
        };
        let mut subtype: Option<String> = None;

        for raw_opt in args.split(',') {
            let opt = raw_opt.trim();
            if opt.is_empty() {
                continue;
            }
            if let Some((key, val)) = opt.split_once('=') {
                match key {
                    "fd" => {
                        let parsed = val.parse::<i32>().map_err(|_| {
                            Error::with_message(Errno::EINVAL, "invalid FUSE fd mount option")
                        })?;
                        if parsed < 0 {
                            return_errno_with_message!(Errno::EINVAL, "negative FUSE fd option");
                        }
                        fd = Some(RawFileDesc::from(parsed));
                    }
                    "rootmode" => {
                        let parsed = u32::from_str_radix(val, 8).map_err(|_| {
                            Error::with_message(
                                Errno::EINVAL,
                                "invalid octal FUSE rootmode mount option",
                            )
                        })?;
                        rootmode = Some(parsed);
                    }
                    "user_id" => {
                        let parsed = val.parse::<u32>().map_err(|_| {
                            Error::with_message(Errno::EINVAL, "invalid FUSE user_id mount option")
                        })?;
                        user_id = Some(parsed);
                    }
                    "group_id" => {
                        let parsed = val.parse::<u32>().map_err(|_| {
                            Error::with_message(Errno::EINVAL, "invalid FUSE group_id mount option")
                        })?;
                        group_id = Some(parsed);
                    }
                    "blksize" => {
                        let parsed = val.parse::<usize>().map_err(|_| {
                            Error::with_message(Errno::EINVAL, "invalid FUSE blksize option")
                        })?;
                        if !(512..=DEFAULT_BLOCK_SIZE).contains(&parsed)
                            || !parsed.is_power_of_two()
                        {
                            return_errno_with_message!(
                                Errno::EINVAL,
                                "unsupported FUSE blksize value"
                            );
                        }
                        blksize = parsed;
                    }
                    "max_read" | "fsname" => {}
                    "subtype" => {
                        if !val.is_empty() {
                            subtype = Some(val.to_string());
                        }
                    }
                    _ => {}
                }
            } else {
                match opt {
                    "allow_other" => allow_other = true,
                    "default_permissions" | "auto_unmount" | "blkdev" | "allow_root" => {
                        if opt == "allow_root" {
                            allow_other = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        let fd = fd.ok_or_else(|| Error::with_message(Errno::EINVAL, "FUSE mount requires fd="))?;
        let rootmode = rootmode
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "FUSE mount requires rootmode="))?;
        let user_id = user_id
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "FUSE mount requires user_id="))?;
        let group_id = group_id
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "FUSE mount requires group_id="))?;

        let root_type = InodeType::from_raw_mode(rootmode as u16)
            .map_err(|_| Error::with_message(Errno::EINVAL, "invalid FUSE rootmode file type"))?;
        if root_type != InodeType::Dir && root_type != InodeType::File {
            return_errno_with_message!(Errno::EINVAL, "unsupported FUSE root inode type");
        }

        Ok(Self {
            fd,
            rootmode,
            user_id,
            group_id,
            allow_other,
            blksize,
            subtype,
        })
    }
}

fn create_fuse_fs(
    fs_type_name: &'static str,
    is_fuseblk: bool,
    fs_creation_ctx: &mut FsCreationCtx,
) -> Result<Arc<dyn FileSystem>> {
    if is_fuseblk {
        let _ = fs_creation_ctx.resolve_block_device()?;
    }

    let opts = FuseMountOptions::parse(fs_creation_ctx.args(), is_fuseblk)?;
    let conn = {
        let mut file_table = fs_creation_ctx.task_ctx().thread_local.borrow_file_table_mut();
        let file = get_file_fast!(&mut file_table, opts.fd.try_into()?);
        let inode_handle = file
            .downcast_ref::<InodeHandle>()
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "FUSE fd is not a device handle"))?;
        let fuse_dev = inode_handle
            .downcast_open_file::<FuseDevFile>()?
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "FUSE fd is not /dev/fuse"))?;
        fuse_dev.conn()
    };

    conn.activate_for_mount(opts.user_id, opts.allow_other)?;

    let source = fs_creation_ctx
        .source()
        .map(ToString::to_string)
        .or_else(|| opts.subtype.clone())
        .unwrap_or_else(|| fs_type_name.to_string());

    Ok(FuseFs::new(fs_type_name, source, conn, &opts) as Arc<dyn FileSystem>)
}

/// A mounted user-space FUSE filesystem.
pub(super) struct FuseFs {
    fs_name: &'static str,
    source: String,
    _anon_device_id: AnonDeviceId,
    default_sb: SuperBlock,
    root: Arc<FuseInode>,
    conn: Arc<FuseConn>,
    inode_cache: InodeCache,
    fs_event_subscriber_stats: FsEventSubscriberStats,
}

impl FuseFs {
    fn new(
        fs_name: &'static str,
        source: String,
        conn: Arc<FuseConn>,
        opts: &FuseMountOptions,
    ) -> Arc<Self> {
        let anon_device_id = AnonDeviceId::acquire().expect("no anonymous device ID for FUSE");
        let container_dev_id = anon_device_id.id();
        let default_sb = SuperBlock::new(
            FUSE_SUPER_MAGIC,
            opts.blksize,
            NAME_MAX,
            container_dev_id,
        );

        let root_type = InodeType::from_raw_mode(opts.rootmode as u16).unwrap_or(InodeType::Dir);
        let root_mode = InodeMode::from_bits_truncate(opts.rootmode as u16);

        Arc::new_cyclic(|weak_fs| {
            let root = FuseInode::new_root(
                root_type,
                root_mode,
                Uid::new(opts.user_id),
                Gid::new(opts.group_id),
                opts.blksize,
                weak_fs.clone(),
                container_dev_id,
                conn.bump_attr_version(),
            );
            let inode_cache = InodeCache::new(&root);
            Self {
                fs_name,
                source,
                _anon_device_id: anon_device_id,
                default_sb,
                root,
                conn,
                inode_cache,
                fs_event_subscriber_stats: FsEventSubscriberStats::new(),
            }
        })
    }

    pub(super) fn conn(&self) -> &Arc<FuseConn> {
        &self.conn
    }

    pub(super) fn container_device_id(&self) -> DeviceId {
        self.default_sb.container_dev_id
    }

    pub(super) fn lookup_inode_from_cache(
        self: &Arc<Self>,
        lookup_reply: EntryReply,
        request_attr_version: AttrVersion,
    ) -> Result<Arc<FuseInode>> {
        self.inode_cache
            .lookup_inode(lookup_reply, request_attr_version, self)
    }

    pub(super) fn insert_inode_to_cache(&self, inode: &Arc<FuseInode>) {
        self.inode_cache.insert_inode(inode);
    }

    pub(super) fn remove_inode_from_cache(&self, inode: &FuseInode) -> Option<Weak<FuseInode>> {
        self.inode_cache.remove_inode(inode)
    }
}

impl Drop for FuseFs {
    fn drop(&mut self) {
        self.conn.destroy_on_umount();
    }
}

impl FileSystem for FuseFs {
    fn name(&self) -> &'static str {
        self.fs_name
    }

    fn source(&self) -> Option<&str> {
        Some(&self.source)
    }

    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn Inode> {
        self.root.clone()
    }

    fn container_dev_id(&self) -> DeviceId {
        self.default_sb.container_dev_id
    }

    fn sb(&self) -> SuperBlock {
        let mut sb = self.default_sb.clone();
        if let Ok(reply) = self.conn.do_fuse_op(FUSE_ROOT_ID, StatfsOperation) {
            let st = reply.st();
            sb.blocks = st.blocks() as usize;
            sb.bfree = st.bfree() as usize;
            sb.bavail = st.bavail() as usize;
            sb.files = st.files() as usize;
            sb.ffree = st.ffree() as usize;
            if st.bsize() > 0 {
                sb.bsize = st.bsize() as usize;
            }
            if st.namelen() > 0 {
                sb.namelen = st.namelen() as usize;
            }
            if st.frsize() > 0 {
                sb.frsize = st.frsize() as usize;
            }
        }
        sb
    }

    fn fs_event_subscriber_stats(&self) -> &FsEventSubscriberStats {
        &self.fs_event_subscriber_stats
    }
}

// SPDX-License-Identifier: MPL-2.0

use crate::{
    fs::vfs::inode::Inode,
    prelude::*,
    process::credentials::capabilities::CapSet,
};

pub const XATTR_NAME_MAX_LEN: usize = 255;
pub const XATTR_VALUE_MAX_LEN: usize = 65536;
pub const XATTR_LIST_MAX_LEN: usize = 65536;

/// Canonical extended-attribute name storing Linux VFS file capabilities.
pub const SECURITY_CAPABILITY_XATTR_NAME: &str = "security.capability";

/// Represents different namespaces with different capabilities
/// for extended attributes (xattrs).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, TryFromInt)]
pub enum XattrNamespace {
    User = 1,
    Trusted = 2,
    System = 3,
    Security = 4,
    // More namespaces can be added here.
}

/// Represents the name of an xattr. It includes both a valid namespace
/// and a full name string slice, which contains the namespace prefix.
///
/// For example, "user.foo" is a valid xattr name, and its namespace
/// is `XattrNamespace::User`.
#[derive(Clone, Copy, Debug, Hash)]
pub struct XattrName<'a> {
    namespace: XattrNamespace,
    full_name: &'a str,
}

impl XattrNamespace {
    pub fn try_from_full_name(full_name: &str) -> Option<XattrNamespace> {
        const USER_PREFIX: &str = "user.";
        const TRUSTED_PREFIX: &str = "trusted.";
        const SYSTEM_PREFIX: &str = "system.";
        const SECURITY_PREFIX: &str = "security.";

        if full_name.starts_with(USER_PREFIX) {
            Some(XattrNamespace::User)
        } else if full_name.starts_with(TRUSTED_PREFIX) {
            Some(XattrNamespace::Trusted)
        } else if full_name.starts_with(SYSTEM_PREFIX) {
            Some(XattrNamespace::System)
        } else if full_name.starts_with(SECURITY_PREFIX) {
            Some(XattrNamespace::Security)
        } else {
            None
        }
    }

    pub fn is_user(&self) -> bool {
        matches!(self, XattrNamespace::User)
    }
}

impl<'a> XattrName<'a> {
    pub fn try_from_full_name(full_name: &'a str) -> Option<Self> {
        let namespace = XattrNamespace::try_from_full_name(full_name)?;
        Some(Self {
            namespace,
            full_name,
        })
    }

    pub fn namespace(&self) -> XattrNamespace {
        self.namespace
    }

    pub const fn full_name(&self) -> &'a str {
        self.full_name
    }

    pub const fn full_name_len(&self) -> usize {
        self.full_name.len()
    }
}

bitflags::bitflags! {
    /// Flags for setting an xattr value.
    pub struct XattrSetFlags: u8 {
        /// Creates a new xattr if it doesn't exist, or replaces the value if it does.
        const CREATE_OR_REPLACE = 0;
        /// Creates a new xattr, fails if it already exists.
        const CREATE_ONLY = 1;
        /// Replaces the value of an existing xattr, fails if it doesn't exist.
        const REPLACE_ONLY = 2;
    }
}

/// Decoded Linux VFS file capabilities (`security.capability` v2 / v3).
///
/// Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/include/uapi/linux/capability.h#L56>.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VfsFileCaps {
    pub permitted: CapSet,
    pub inheritable: CapSet,
    pub is_effective: bool,
}

/// Reads and decodes `security.capability` from `inode`, returning `None` if
/// absent, unsupported, or scoped to a non-root namespace ID.
pub fn read_file_capabilities(inode: &Arc<dyn Inode>) -> Option<VfsFileCaps> {
    const VFS_CAP_REVISION_MASK: u32 = 0xFF00_0000;
    const VFS_CAP_REVISION_2: u32 = 0x0200_0000;
    const VFS_CAP_REVISION_3: u32 = 0x0300_0000;
    const VFS_CAP_FLAGS_EFFECTIVE: u32 = 0x0000_0001;
    const VFS_CAP_V2_LEN: usize = 20;
    const VFS_CAP_V3_LEN: usize = 24;

    let name = XattrName::try_from_full_name(SECURITY_CAPABILITY_XATTR_NAME)?;
    let mut buf = [0u8; VFS_CAP_V3_LEN];
    let mut writer = VmWriter::from(&mut buf[..]).to_fallible();
    let len = inode.get_xattr(name, &mut writer).ok()?;

    let magic_etc = if len >= 4 {
        u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])
    } else {
        return None;
    };

    match magic_etc & VFS_CAP_REVISION_MASK {
        VFS_CAP_REVISION_2 if len == VFS_CAP_V2_LEN => {}
        VFS_CAP_REVISION_3 if len == VFS_CAP_V3_LEN => {
            let rootid = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
            if rootid != 0 {
                return None;
            }
        }
        _ => return None,
    }

    let permitted_lo = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let inheritable_lo = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let permitted_hi = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
    let inheritable_hi = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);

    Some(VfsFileCaps {
        permitted: CapSet::from_lo_hi(permitted_lo, permitted_hi),
        inheritable: CapSet::from_lo_hi(inheritable_lo, inheritable_hi),
        is_effective: (magic_etc & VFS_CAP_FLAGS_EFFECTIVE) != 0,
    })
}

/// Best-effort removal of `security.capability` on privileged-attribute invalidation
/// (`chown`, truncate, etc.), matching Linux's `security_inode_killpriv`.
pub fn clear_file_capabilities(inode: &Arc<dyn Inode>) {
    if let Some(name) = XattrName::try_from_full_name(SECURITY_CAPABILITY_XATTR_NAME) {
        let _ = inode.remove_xattr(name);
    }
}

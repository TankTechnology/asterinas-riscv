// SPDX-License-Identifier: MPL-2.0

use crate::{
    fs::{
        file::{InodeMode, InodeType, Permission},
        vfs::{inode::Inode, path::Dentry},
    },
    prelude::*,
    process::{
        Gid, Uid, UserNamespace, credentials::capabilities::CapSet, posix_thread::AsPosixThread,
    },
    security::lsm::hooks as lsm_hooks,
};

pub(crate) const XATTR_NAME_MAX_LEN: usize = 255;
pub(crate) const XATTR_VALUE_MAX_LEN: usize = 65536;
pub(crate) const XATTR_LIST_MAX_LEN: usize = 65536;
pub(crate) const SECURITY_CAPABILITY_XATTR_NAME: &str = "security.capability";
pub(crate) const POSIX_ACL_ACCESS_XATTR_NAME: &str = "system.posix_acl_access";
pub(crate) const POSIX_ACL_DEFAULT_XATTR_NAME: &str = "system.posix_acl_default";

/// Clears `security.capability` on an inode (e.g. during `chown`), ignoring
/// absence or unsupported-filesystem errors.
pub(in crate::fs) fn clear_security_capability(dentry: &Dentry) -> Result<()> {
    let inode = dentry.inode().as_ref();
    if inode.type_() != InodeType::File {
        return Ok(());
    }

    let xattr_name = XattrName::try_from_full_name(SECURITY_CAPABILITY_XATTR_NAME).unwrap();
    match inode.remove_xattr(dentry, xattr_name) {
        Ok(()) => Ok(()),
        Err(error) if matches!(error.error(), Errno::ENODATA | Errno::EOPNOTSUPP) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Clears file privileges after an operation modifies file contents.
pub(in crate::fs) fn clear_file_priv(dentry: &Dentry) -> Result<()> {
    let inode = dentry.inode().as_ref();
    if inode.type_() != InodeType::File {
        return Ok(());
    }

    if inode.may_have_xattr() {
        let xattr_name = XattrName::try_from_full_name(SECURITY_CAPABILITY_XATTR_NAME).unwrap();
        match inode.remove_xattr(dentry, xattr_name) {
            Ok(()) => Ok(()),
            Err(error) if matches!(error.error(), Errno::ENODATA | Errno::EOPNOTSUPP) => Ok(()),
            Err(error) => Err(error),
        }?;
    }

    clear_set_id_bits(dentry)
}

fn clear_set_id_bits(dentry: &Dentry) -> Result<()> {
    let inode = dentry.inode().as_ref();
    let mut mode = inode.mode()?;
    if !mode.intersects(InodeMode::S_ISUID | InodeMode::S_ISGID) {
        return Ok(());
    }

    let current_thread = current_thread!();
    let posix_thread = current_thread.as_posix_thread().unwrap();

    // Callers with `CAP_FSETID` may preserve both set-ID bits across content changes.
    if lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        UserNamespace::get_init_singleton().as_ref(),
        posix_thread,
        CapSet::FSETID,
    ))
    .is_ok()
    {
        return Ok(());
    }

    let original_mode = mode;
    mode.remove(InodeMode::S_ISUID);

    if mode.contains(InodeMode::S_ISGID) {
        let inode_gid = inode.group()?;
        let credentials = posix_thread.credentials();
        let retain_sgid =
            !mode.contains(InodeMode::S_IXGRP) && credentials.has_group_for_fs_access(inode_gid);

        if !retain_sgid {
            mode.remove(InodeMode::S_ISGID);
        }
    }

    if mode == original_mode {
        return Ok(());
    }
    inode.set_mode(dentry, mode)
}

/// Represents different namespaces with different capabilities
/// for extended attributes (xattrs).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, TryFromInt)]
pub(crate) enum XattrNamespace {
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
#[derive(Debug, Clone, Copy, Hash)]
pub(crate) struct XattrName<'a> {
    namespace: XattrNamespace,
    full_name: &'a str,
}

impl XattrNamespace {
    pub(crate) fn try_from_full_name(full_name: &str) -> Option<XattrNamespace> {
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

    pub(crate) fn is_user(&self) -> bool {
        matches!(self, XattrNamespace::User)
    }
}

impl<'a> XattrName<'a> {
    pub(crate) fn try_from_full_name(full_name: &'a str) -> Option<Self> {
        let namespace = XattrNamespace::try_from_full_name(full_name)?;
        Some(Self {
            namespace,
            full_name,
        })
    }

    pub(crate) fn namespace(&self) -> XattrNamespace {
        self.namespace
    }

    pub(crate) const fn full_name(&self) -> &'a str {
        self.full_name
    }

    pub(crate) const fn full_name_len(&self) -> usize {
        self.full_name.len()
    }
}

bitflags::bitflags! {
    /// Flags for setting an xattr value.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct XattrSetFlags: u8 {
        /// Creates a new xattr if it doesn't exist, or replaces the value if it does.
        const CREATE_OR_REPLACE = 0;
        /// Creates a new xattr, fails if it already exists.
        const CREATE_ONLY       = 1;
        /// Replaces the value of an existing xattr, fails if it doesn't exist.
        const REPLACE_ONLY      = 2;
    }
}

const POSIX_ACL_XATTR_VERSION: u32 = 0x0002;
const POSIX_ACL_HEADER_LEN: usize = 4;
const POSIX_ACL_ENTRY_LEN: usize = 8;

const ACL_USER_OBJ: u16 = 0x01;
const ACL_USER: u16 = 0x02;
const ACL_GROUP_OBJ: u16 = 0x04;
const ACL_GROUP: u16 = 0x08;
const ACL_MASK: u16 = 0x10;
const ACL_OTHER: u16 = 0x20;

const ACL_READ: u16 = 0x04;
const ACL_WRITE: u16 = 0x02;
const ACL_EXECUTE: u16 = 0x01;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PosixAclEntry {
    tag: u16,
    perm: u16,
    id: u32,
}

fn parse_posix_acl_entries(raw: &[u8]) -> Option<Vec<PosixAclEntry>> {
    if raw.len() < POSIX_ACL_HEADER_LEN
        || !(raw.len() - POSIX_ACL_HEADER_LEN).is_multiple_of(POSIX_ACL_ENTRY_LEN)
    {
        return None;
    }
    let version = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if version != POSIX_ACL_XATTR_VERSION {
        return None;
    }

    let count = (raw.len() - POSIX_ACL_HEADER_LEN) / POSIX_ACL_ENTRY_LEN;
    let mut entries = Vec::with_capacity(count);
    for idx in 0..count {
        let off = POSIX_ACL_HEADER_LEN + idx * POSIX_ACL_ENTRY_LEN;
        let tag = u16::from_le_bytes([raw[off], raw[off + 1]]);
        let perm = u16::from_le_bytes([raw[off + 2], raw[off + 3]]) & 0o7;
        let id = u32::from_le_bytes([raw[off + 4], raw[off + 5], raw[off + 6], raw[off + 7]]);
        entries.push(PosixAclEntry { tag, perm, id });
    }
    Some(entries)
}

fn encode_posix_acl_entries(entries: &[PosixAclEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(POSIX_ACL_HEADER_LEN + entries.len() * POSIX_ACL_ENTRY_LEN);
    out.extend_from_slice(&POSIX_ACL_XATTR_VERSION.to_le_bytes());
    for entry in entries {
        out.extend_from_slice(&entry.tag.to_le_bytes());
        out.extend_from_slice(&(entry.perm & 0o7).to_le_bytes());
        out.extend_from_slice(&entry.id.to_le_bytes());
    }
    out
}

fn read_inode_xattr_bytes<I: Inode + ?Sized>(inode: &I, full_name: &str) -> Option<Vec<u8>> {
    let name = XattrName::try_from_full_name(full_name)?;
    let mut stack_buf = [0u8; 260];
    let mut writer = VmWriter::from(&mut stack_buf[..]).to_fallible();
    match inode.get_xattr(name, &mut writer) {
        Ok(len) => Some(stack_buf[..len].to_vec()),
        Err(err) if err.error() == Errno::ERANGE => {
            let mut empty = VmWriter::from([].as_mut_slice()).to_fallible();
            let needed = inode.get_xattr(name, &mut empty).ok()?;
            if needed == 0 || needed > XATTR_VALUE_MAX_LEN {
                return None;
            }
            let mut heap_buf = vec![0u8; needed];
            let mut heap_writer = VmWriter::from(heap_buf.as_mut_slice()).to_fallible();
            let read_len = inode.get_xattr(name, &mut heap_writer).ok()?;
            heap_buf.truncate(read_len);
            Some(heap_buf)
        }
        Err(_) => None,
    }
}

/// Evaluates `entries` against POSIX.1e access rules (`fs/posix_acl.c:posix_acl_permission`).
fn evaluate_posix_acl_entries<F>(
    entries: &[PosixAclEntry],
    owner_uid: Uid,
    owner_gid: Gid,
    caller_uid: Uid,
    caller_gid: Gid,
    in_supplementary_group: F,
    perm: Permission,
) -> Option<bool>
where
    F: Fn(Gid) -> bool,
{
    let mut want = 0u16;
    if perm.may_read() {
        want |= ACL_READ;
    }
    if perm.may_write() {
        want |= ACL_WRITE;
    }
    if perm.may_exec() {
        want |= ACL_EXECUTE;
    }
    if want == 0 {
        return Some(true);
    }

    let mask = entries
        .iter()
        .find(|entry| entry.tag == ACL_MASK)
        .map(|entry| entry.perm);

    if caller_uid == owner_uid {
        let user_obj = entries.iter().find(|entry| entry.tag == ACL_USER_OBJ)?;
        return Some((user_obj.perm & want) == want);
    }

    let caller_uid_raw = u32::from(caller_uid);
    for entry in entries.iter().filter(|entry| entry.tag == ACL_USER) {
        if entry.id == caller_uid_raw {
            let effective = entry.perm & mask.unwrap_or(0o7);
            return Some((effective & want) == want);
        }
    }

    let mut matched_group = false;
    if caller_gid == owner_gid || in_supplementary_group(owner_gid) {
        if let Some(group_obj) = entries.iter().find(|entry| entry.tag == ACL_GROUP_OBJ) {
            matched_group = true;
            let effective = group_obj.perm & mask.unwrap_or(0o7);
            if (effective & want) == want {
                return Some(true);
            }
        }
    }

    for entry in entries.iter().filter(|entry| entry.tag == ACL_GROUP) {
        let entry_gid = Gid::new(entry.id);
        if caller_gid == entry_gid || in_supplementary_group(entry_gid) {
            matched_group = true;
            let effective = entry.perm & mask.unwrap_or(0o7);
            if (effective & want) == want {
                return Some(true);
            }
        }
    }

    if matched_group {
        return Some(false);
    }

    let other = entries.iter().find(|entry| entry.tag == ACL_OTHER)?;
    Some((other.perm & want) == want)
}

/// Evaluates `system.posix_acl_access` on `inode` if present, returning `None`
/// when the inode carries no valid access ACL so the caller falls back to mode bits.
pub(crate) fn check_posix_acl_permission<I, F>(
    inode: &I,
    owner_uid: Uid,
    owner_gid: Gid,
    caller_uid: Uid,
    caller_gid: Gid,
    in_supplementary_group: F,
    perm: Permission,
) -> Option<bool>
where
    I: Inode + ?Sized,
    F: Fn(Gid) -> bool,
{
    if !matches!(inode.type_(), InodeType::File | InodeType::Dir) {
        return None;
    }
    let raw = read_inode_xattr_bytes(inode, POSIX_ACL_ACCESS_XATTR_NAME)?;
    let entries = parse_posix_acl_entries(&raw)?;
    evaluate_posix_acl_entries(
        &entries,
        owner_uid,
        owner_gid,
        caller_uid,
        caller_gid,
        in_supplementary_group,
        perm,
    )
}

/// Computes the updated file mode corresponding to a newly written `system.posix_acl_access`
/// payload, preserving `S_ISUID | S_ISGID | S_ISVTX` (`0o7000`).
pub(crate) fn posix_acl_mode_from_access_xattr(
    raw_acl: &[u8],
    current_mode: InodeMode,
) -> Option<InodeMode> {
    let entries = parse_posix_acl_entries(raw_acl)?;
    let user_obj = entries.iter().find(|e| e.tag == ACL_USER_OBJ)?.perm & 0o7;
    let group_obj = entries.iter().find(|e| e.tag == ACL_GROUP_OBJ)?.perm & 0o7;
    let other = entries.iter().find(|e| e.tag == ACL_OTHER)?.perm & 0o7;
    let group_class = entries
        .iter()
        .find(|e| e.tag == ACL_MASK)
        .map(|e| e.perm & 0o7)
        .unwrap_or(group_obj);

    let special_bits = current_mode.bits() & 0o7000;
    let perm_bits = (user_obj << 6) | (group_class << 3) | other;
    Some(InodeMode::from_bits_truncate(special_bits | perm_bits))
}

/// Updates `system.posix_acl_access` after `chmod`, matching Linux's `posix_acl_chmod`.
pub(in crate::fs) fn sync_posix_acl_on_chmod(dentry: &Dentry, new_mode: InodeMode) {
    let inode = dentry.inode().as_ref();
    let Some(raw) = read_inode_xattr_bytes(inode, POSIX_ACL_ACCESS_XATTR_NAME) else {
        return;
    };
    let Some(mut entries) = parse_posix_acl_entries(&raw) else {
        return;
    };

    let owner_perm = (new_mode.bits() >> 6) & 0o7;
    let group_perm = (new_mode.bits() >> 3) & 0o7;
    let other_perm = new_mode.bits() & 0o7;
    let has_mask = entries.iter().any(|entry| entry.tag == ACL_MASK);

    for entry in &mut entries {
        match entry.tag {
            ACL_USER_OBJ => entry.perm = owner_perm,
            ACL_MASK => entry.perm = group_perm,
            ACL_GROUP_OBJ if !has_mask => entry.perm = group_perm,
            ACL_OTHER => entry.perm = other_perm,
            _ => {}
        }
    }

    if let Some(name) = XattrName::try_from_full_name(POSIX_ACL_ACCESS_XATTR_NAME) {
        let encoded = encode_posix_acl_entries(&entries);
        let mut reader = VmReader::from(encoded.as_slice()).to_fallible();
        let _ = inode.set_xattr(dentry, name, &mut reader, XattrSetFlags::REPLACE_ONLY);
    }
}

/// Fast existence check for `system.posix_acl_default` on a directory inode.
pub(in crate::fs) fn has_default_posix_acl(dir_inode: &Arc<dyn Inode>) -> bool {
    if dir_inode.type_() != InodeType::Dir {
        return false;
    }
    let Some(name) = XattrName::try_from_full_name(POSIX_ACL_DEFAULT_XATTR_NAME) else {
        return false;
    };
    let mut empty = VmWriter::from([].as_mut_slice()).to_fallible();
    dir_inode
        .get_xattr(name, &mut empty)
        .is_ok_and(|len| len >= POSIX_ACL_HEADER_LEN)
}

/// Inherited POSIX.1e ACL payloads to install on a newly created child inode.
pub(in crate::fs) struct InheritedPosixAcls {
    pub(in crate::fs) access_acl: Option<Vec<u8>>,
    pub(in crate::fs) default_acl: Option<Vec<u8>>,
}

/// Derives the initial mode and inherited POSIX ACLs for a new child of `parent_dir`,
/// matching Linux's `posix_acl_create` / `posix_acl_create_masq`.
pub(in crate::fs) fn prepare_child_creation_acls(
    parent_dir: &Arc<dyn Inode>,
    child_type: InodeType,
    mut mode: InodeMode,
) -> (InodeMode, InheritedPosixAcls) {
    if child_type == InodeType::SymLink {
        return (
            mode,
            InheritedPosixAcls {
                access_acl: None,
                default_acl: None,
            },
        );
    }

    let Some(default_raw) =
        read_inode_xattr_bytes(parent_dir.as_ref(), POSIX_ACL_DEFAULT_XATTR_NAME)
    else {
        return (
            mode,
            InheritedPosixAcls {
                access_acl: None,
                default_acl: None,
            },
        );
    };
    let Some(mut entries) = parse_posix_acl_entries(&default_raw) else {
        return (
            mode,
            InheritedPosixAcls {
                access_acl: None,
                default_acl: None,
            },
        );
    };

    let inherited_default = (child_type == InodeType::Dir).then_some(default_raw);

    let mode_bits = mode.bits();
    let mut owner_perm = (mode_bits >> 6) & 0o7;
    let mut group_perm = (mode_bits >> 3) & 0o7;
    let mut other_perm = mode_bits & 0o7;
    let has_mask = entries.iter().any(|entry| entry.tag == ACL_MASK);

    for entry in &mut entries {
        match entry.tag {
            ACL_USER_OBJ => {
                entry.perm &= owner_perm;
                owner_perm = entry.perm;
            }
            ACL_MASK => {
                entry.perm &= group_perm;
                group_perm = entry.perm;
            }
            ACL_GROUP_OBJ if !has_mask => {
                entry.perm &= group_perm;
                group_perm = entry.perm;
            }
            ACL_OTHER => {
                entry.perm &= other_perm;
                other_perm = entry.perm;
            }
            _ => {}
        }
    }

    let special_bits = mode_bits & 0o7000;
    mode = InodeMode::from_bits_truncate(
        special_bits | (owner_perm << 6) | (group_perm << 3) | other_perm,
    );

    (
        mode,
        InheritedPosixAcls {
            access_acl: Some(encode_posix_acl_entries(&entries)),
            default_acl: inherited_default,
        },
    )
}

/// Applies inherited POSIX.1e access and default ACLs onto `child_dentry`.
pub(in crate::fs) fn apply_inherited_posix_acls(
    child_dentry: &Dentry,
    inherited: InheritedPosixAcls,
) {
    let child_inode = child_dentry.inode();
    if let Some(default_acl) = inherited.default_acl
        && let Some(name) = XattrName::try_from_full_name(POSIX_ACL_DEFAULT_XATTR_NAME)
    {
        let mut reader = VmReader::from(default_acl.as_slice()).to_fallible();
        let _ = child_inode.set_xattr(
            child_dentry,
            name,
            &mut reader,
            XattrSetFlags::CREATE_OR_REPLACE,
        );
    }
    if let Some(access_acl) = inherited.access_acl
        && let Some(name) = XattrName::try_from_full_name(POSIX_ACL_ACCESS_XATTR_NAME)
    {
        let mut reader = VmReader::from(access_acl.as_slice()).to_fallible();
        let _ = child_inode.set_xattr(
            child_dentry,
            name,
            &mut reader,
            XattrSetFlags::CREATE_OR_REPLACE,
        );
    }
}

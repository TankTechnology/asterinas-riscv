// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicU32, Ordering};

use super::SyscallReturn;
use crate::{prelude::*, syscall::constants::MAX_FILENAME_LEN};

static NEXT_KEY_SERIAL: AtomicU32 = AtomicU32::new(1);
static SESSION_KEYRING_SERIAL: AtomicU32 = AtomicU32::new(0);
/// Default Linux session keyring permissions (`KEY_POS_ALL | KEY_USR_VIEW | KEY_USR_READ`).
static SESSION_KEYRING_PERM: AtomicU32 = AtomicU32::new(0x3f03_0000);

fn alloc_serial() -> u32 {
    NEXT_KEY_SERIAL.fetch_add(1, Ordering::Relaxed)
}

fn session_keyring_serial() -> u32 {
    let serial = SESSION_KEYRING_SERIAL.load(Ordering::Relaxed);
    if serial != 0 {
        return serial;
    }
    let candidate = alloc_serial();
    match SESSION_KEYRING_SERIAL.compare_exchange(
        0,
        candidate,
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        Ok(_) => candidate,
        Err(existing) => existing,
    }
}

const KEYCTL_GET_KEYRING_ID: i32 = 0;
const KEYCTL_JOIN_SESSION_KEYRING: i32 = 1;
const KEYCTL_UPDATE: i32 = 2;
const KEYCTL_REVOKE: i32 = 3;
const KEYCTL_CHOWN: i32 = 4;
const KEYCTL_SETPERM: i32 = 5;
const KEYCTL_DESCRIBE: i32 = 6;
const KEYCTL_CLEAR: i32 = 7;
const KEYCTL_LINK: i32 = 8;
const KEYCTL_UNLINK: i32 = 9;
const KEYCTL_SEARCH: i32 = 10;
const KEYCTL_SESSION_TO_PARENT: i32 = 18;

pub(super) fn sys_add_key(
    type_addr: Vaddr,
    desc_addr: Vaddr,
    _payload_addr: Vaddr,
    _plen: usize,
    _keyring: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let _ = ctx.user_space().read_cstring(type_addr, MAX_FILENAME_LEN)?;
    let _ = ctx.user_space().read_cstring(desc_addr, MAX_FILENAME_LEN)?;
    Ok(SyscallReturn::Return(alloc_serial() as isize))
}

pub(super) fn sys_request_key(
    type_addr: Vaddr,
    desc_addr: Vaddr,
    _callout_info: Vaddr,
    _dest_ringid: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let _ = ctx.user_space().read_cstring(type_addr, MAX_FILENAME_LEN)?;
    let _ = ctx.user_space().read_cstring(desc_addr, MAX_FILENAME_LEN)?;
    Err(errno!(ENOKEY, "no matching key"))
}

pub(super) fn sys_keyctl(
    option: i32,
    arg2: u64,
    arg3: u64,
    arg4: u64,
    _arg5: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    match option {
        KEYCTL_GET_KEYRING_ID => Ok(SyscallReturn::Return(session_keyring_serial() as isize)),
        KEYCTL_JOIN_SESSION_KEYRING => {
            // Linux CVE-2016-9604: keyrings with names starting with '.' are
            // reserved and cannot be joined as session keyrings.
            if arg2 != 0 {
                let name = ctx
                    .user_space()
                    .read_cstring(arg2 as Vaddr, MAX_FILENAME_LEN)?;
                if name.as_bytes().first() == Some(&b'.') {
                    return Err(errno!(EPERM, "session keyring name is reserved"));
                }
            }
            Ok(SyscallReturn::Return(session_keyring_serial() as isize))
        }
        KEYCTL_SETPERM => {
            SESSION_KEYRING_PERM.store(arg3 as u32, Ordering::Relaxed);
            Ok(SyscallReturn::Return(0))
        }
        KEYCTL_DESCRIBE => {
            let creds = ctx.posix_thread.credentials();
            let euid: u32 = creds.euid().into();
            let egid: u32 = creds.egid().into();
            let perm = SESSION_KEYRING_PERM.load(Ordering::Relaxed);
            let desc = alloc::format!("keyring;{};{};{:08x};_ses\0", euid, egid, perm);
            let buf_addr = arg3 as Vaddr;
            let buf_len = arg4 as usize;
            if buf_addr != 0 && buf_len >= desc.len() {
                let user_space = ctx.user_space();
                let mut writer = user_space.writer(buf_addr, desc.len())?;
                let mut reader = VmReader::from(desc.as_bytes());
                writer.write_fallible(&mut reader)?;
            }
            Ok(SyscallReturn::Return(desc.len() as isize))
        }
        KEYCTL_REVOKE
        | KEYCTL_UPDATE
        | KEYCTL_CHOWN
        | KEYCTL_CLEAR
        | KEYCTL_LINK
        | KEYCTL_UNLINK
        | KEYCTL_SESSION_TO_PARENT => Ok(SyscallReturn::Return(0)),
        KEYCTL_SEARCH => Err(errno!(ENOKEY, "no matching key")),
        _ => Err(errno!(EOPNOTSUPP, "keyctl command is not supported")),
    }
}

// SPDX-License-Identifier: MPL-2.0

//! Linux Landlock syscalls (`landlock_create_ruleset`, `landlock_add_rule`, `landlock_restrict_self`).

use core::fmt::Display;

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    events::IoEvents,
    fs::{
        file::{
            AccessMode, FileCommon, FileLike, StatusFlags,
            file_table::{FdFlags, FileDesc, FileTableInsert},
        },
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::{
        credentials::capabilities::CapSet,
        signal::{PollHandle, Pollable},
    },
    security::landlock::{
        LANDLOCK_ABI_VERSION, LANDLOCK_CREATE_RULESET_VERSION, LANDLOCK_RULE_NET_PORT,
        LANDLOCK_RULE_PATH_BENEATH, LandlockLayer, LandlockRulesetData,
    },
};

/// Anonymous file descriptor holding a mutable Landlock ruleset under construction.
struct LandlockRulesetFile {
    data: Mutex<LandlockRulesetData>,
    common: FileCommon,
}

impl Debug for LandlockRulesetFile {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LandlockRulesetFile")
            .finish_non_exhaustive()
    }
}

impl LandlockRulesetFile {
    fn new(data: LandlockRulesetData) -> Self {
        let pseudo_path = AnonInodeFs::new_path(|_| "anon_inode:[landlock-ruleset]".to_string());
        Self {
            data: Mutex::new(data),
            common: FileCommon::new(pseudo_path, AccessMode::O_RDWR, StatusFlags::empty()),
        }
    }
}

impl Pollable for LandlockRulesetFile {
    fn poll(&self, _mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        IoEvents::empty()
    }
}

impl FileLike for LandlockRulesetFile {
    fn read_at(&self, _offset: usize, _writer: &mut VmWriter) -> Result<usize> {
        Err(errno!(EINVAL, "Landlock ruleset fd is not readable"))
    }

    fn write_at(&self, _offset: usize, _reader: &mut VmReader) -> Result<usize> {
        Err(errno!(EINVAL, "Landlock ruleset fd is not writable"))
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo(u32);
        impl Display for FdInfo {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                writeln!(f, "pos:\t0\nflags:\t0{:o}", self.0)
            }
        }
        Box::new(FdInfo(fd_flags.bits() as u32))
    }
}

pub(super) fn sys_landlock_create_ruleset(
    attr_ptr: u64,
    size: u64,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags == LANDLOCK_CREATE_RULESET_VERSION {
        if attr_ptr != 0 || size != 0 {
            return Err(errno!(
                EINVAL,
                "LANDLOCK_CREATE_RULESET_VERSION requires attr=NULL and size=0"
            ));
        }
        return Ok(SyscallReturn::Return(LANDLOCK_ABI_VERSION as isize));
    }
    if flags != 0 {
        return Err(errno!(EINVAL, "unsupported landlock_create_ruleset flags"));
    }
    if attr_ptr == 0 || size < 8 || size > 64 {
        return Err(errno!(EINVAL, "invalid landlock_ruleset_attr size"));
    }

    let mut raw = [0u8; 64];
    let n = size as usize;
    ctx.user_space()
        .read_bytes(attr_ptr as Vaddr, &mut raw[..n])?;
    // Reject non-zero unknown trailing bytes beyond ABI v4 (16 bytes)
    if n > 16 && raw[16..n].iter().any(|&b| b != 0) {
        return Err(errno!(
            E2BIG,
            "unknown non-zero Landlock ruleset attr fields"
        ));
    }
    let handled_access_fs = u64::from_ne_bytes(raw[0..8].try_into().unwrap());
    let handled_access_net = if n >= 16 {
        u64::from_ne_bytes(raw[8..16].try_into().unwrap())
    } else {
        0
    };

    let data = LandlockRulesetData::new(handled_access_fs, handled_access_net)?;
    let file = Arc::new(LandlockRulesetFile::new(data));
    let file_table = ctx.thread_local.borrow_file_table();
    let fd = file_table.lock_and_insert(file, FdFlags::CLOEXEC)?;
    Ok(SyscallReturn::Return(fd.into()))
}

pub(super) fn sys_landlock_add_rule(
    ruleset_fd: u64,
    rule_type: u64,
    rule_attr_ptr: u64,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags != 0 || rule_attr_ptr == 0 {
        return Err(errno!(EINVAL, "invalid landlock_add_rule arguments"));
    }

    let ruleset_file = {
        let file_table = ctx.thread_local.borrow_file_table();
        let fd: FileDesc = (ruleset_fd as i32)
            .try_into()
            .map_err(|_| errno!(EBADF, "invalid ruleset_fd"))?;
        file_table.read().get_file(fd)?.clone()
    };
    let ruleset = ruleset_file
        .downcast_ref::<LandlockRulesetFile>()
        .ok_or_else(|| errno!(EBADFD, "fd is not a Landlock ruleset"))?;

    match rule_type {
        LANDLOCK_RULE_PATH_BENEATH => {
            // Linux UAPI `struct landlock_path_beneath_attr` is packed: u64 allowed_access + i32 parent_fd (12 bytes)
            let mut buf = [0u8; 12];
            ctx.user_space()
                .read_bytes(rule_attr_ptr as Vaddr, &mut buf)?;
            let allowed_access = u64::from_ne_bytes(buf[0..8].try_into().unwrap());
            let parent_fd = i32::from_ne_bytes(buf[8..12].try_into().unwrap());

            let parent_file = {
                let file_table = ctx.thread_local.borrow_file_table();
                let fd: FileDesc = parent_fd
                    .try_into()
                    .map_err(|_| errno!(EBADF, "invalid parent_fd"))?;
                file_table.read().get_file(fd)?.clone()
            };
            let abs_path = ctx
                .thread_local
                .borrow_fs()
                .resolver()
                .read()
                .make_abs_path(parent_file.path())
                .into_string();
            ruleset
                .data
                .lock()
                .add_path_rule(abs_path, allowed_access)?;
        }
        LANDLOCK_RULE_NET_PORT => {
            let mut buf = [0u8; 16];
            ctx.user_space()
                .read_bytes(rule_attr_ptr as Vaddr, &mut buf)?;
            let allowed_access = u64::from_ne_bytes(buf[0..8].try_into().unwrap());
            let port_u64 = u64::from_ne_bytes(buf[8..16].try_into().unwrap());
            if port_u64 > u16::MAX as u64 {
                return Err(errno!(EINVAL, "Landlock net port out of range"));
            }
            ruleset
                .data
                .lock()
                .add_net_port_rule(port_u64 as u16, allowed_access)?;
        }
        _ => return Err(errno!(EINVAL, "unsupported Landlock rule_type")),
    }

    Ok(SyscallReturn::Return(0))
}

pub(super) fn sys_landlock_restrict_self(
    ruleset_fd: u64,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags != 0 {
        return Err(errno!(EINVAL, "unsupported landlock_restrict_self flags"));
    }
    let creds = ctx.posix_thread.credentials();
    if !creds.no_new_privs() && !creds.effective_capset().contains(CapSet::SYS_ADMIN) {
        return Err(errno!(
            EPERM,
            "landlock_restrict_self requires PR_SET_NO_NEW_PRIVS or CAP_SYS_ADMIN"
        ));
    }

    let ruleset_file = {
        let file_table = ctx.thread_local.borrow_file_table();
        let fd: FileDesc = (ruleset_fd as i32)
            .try_into()
            .map_err(|_| errno!(EBADF, "invalid ruleset_fd"))?;
        file_table.read().get_file(fd)?.clone()
    };
    let ruleset = ruleset_file
        .downcast_ref::<LandlockRulesetFile>()
        .ok_or_else(|| errno!(EBADFD, "fd is not a Landlock ruleset"))?;

    let layer = LandlockLayer::from(ruleset.data.lock().clone());
    ctx.process.push_landlock_layer(layer)?;
    Ok(SyscallReturn::Return(0))
}

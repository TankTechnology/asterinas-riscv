// SPDX-License-Identifier: MPL-2.0

//! System V shared memory attachment helpers.

use crate::{
    ipc::IpcNamespace,
    prelude::*,
    vm::{
        perms::VmPerms,
        vmar::{MmapMode, VmarMapOffset},
    },
};

bitflags! {
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct ShmFlags: u32 {
        const SHM_RDONLY = 0x1000;
        const SHM_RND = 0x2000;
        const SHM_REMAP = 0x4000;
        const SHM_EXEC = 0x100000;
    }
}

pub(crate) fn shm_attach(
    shmid: i32,
    mut addr: Vaddr,
    flags: ShmFlags,
    ipc_ns: &Arc<IpcNamespace>,
    ctx: &Context,
) -> Result<Vaddr> {
    if flags.contains(ShmFlags::SHM_RND) {
        addr &= !(PAGE_SIZE - 1);
    } else if !addr.is_multiple_of(PAGE_SIZE) {
        return Err(errno!(EINVAL, "unaligned shared memory address"));
    }
    let offset = if flags.contains(ShmFlags::SHM_REMAP) {
        if addr == 0 {
            return Err(errno!(EINVAL, "SHM_REMAP requires an address"));
        }
        VmarMapOffset::FixedReplace(addr)
    } else if addr != 0 {
        VmarMapOffset::FixedNoReplace(addr)
    } else {
        VmarMapOffset::Any
    };
    let mut perms = VmPerms::READ;
    let mut may = VmPerms::MAY_READ | VmPerms::MAY_EXEC;
    let mut access = 0o4;
    if !flags.contains(ShmFlags::SHM_RDONLY) {
        perms |= VmPerms::WRITE;
        may |= VmPerms::MAY_WRITE;
        access |= 0o2;
    }
    if flags.contains(ShmFlags::SHM_EXEC) {
        perms |= VmPerms::EXEC;
        access |= 0o1;
    }
    let (vmo, attachment) = ipc_ns.shared_memory().reserve_attach(
        shmid,
        access,
        ctx.process.saved_pid(),
        ctx.posix_thread,
    )?;
    let user_space = ctx.user_space();
    user_space
        .vmar()
        .new_map(vmo.size(), perms)
        .vmo(vmo)
        .map_mode(MmapMode::Shared)
        .may_perms(may)
        .offset(offset)
        .shm_attachment(attachment)
        .build()
        .map_err(|error| {
            if error.error() == Errno::EEXIST {
                errno!(EINVAL, "shared memory address is occupied")
            } else {
                error
            }
        })
}

pub(crate) fn shm_detach(addr: Vaddr, ctx: &Context) -> Result<()> {
    // Detach remains valid after entering a different IPC namespace.
    ctx.user_space().vmar().detach_shm(addr)
}

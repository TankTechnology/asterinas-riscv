// SPDX-License-Identifier: MPL-2.0

use align_ext::AlignExt;

use super::PermissionMode;
use crate::{
    ipc::{IpcId, IpcNamespace},
    prelude::*,
    vm::{
        perms::VmPerms,
        vmar::{MmapMode, VmarMapOffset},
    },
};

bitflags! {
    pub(crate) struct ShmFlags: u32 {
        /// Attach read-only.
        const SHM_RDONLY = 0x1000;
        /// Round the attach address down to `SHMLBA` (page) boundary.
        const SHM_RND = 0x2000;
        /// Replace any existing mapping in the attach range.
        const SHM_REMAP = 0x4000;
        /// Grant execution access to the segment.
        const SHM_EXEC = 0x100000;
    }
}

pub(crate) fn shm_attach(
    shmid: IpcId,
    shmaddr: Vaddr,
    shmflg: ShmFlags,
    ipc_ns: &Arc<IpcNamespace>,
    ctx: &Context,
) -> Result<Vaddr> {
    if shmaddr == 0 && shmflg.contains(ShmFlags::SHM_REMAP) {
        return Err(errno!(EINVAL, "SHM_REMAP requires an address"));
    }
    let mut required_perm = PermissionMode::READ;
    if !shmflg.contains(ShmFlags::SHM_RDONLY) {
        required_perm |= PermissionMode::WRITE;
    }
    if shmflg.contains(ShmFlags::SHM_EXEC) {
        required_perm |= PermissionMode::EXECUTE;
    }

    let pid = ctx.process.pid();
    let (vmo, size) = ipc_ns.with_shm_set(shmid, required_perm, |shm_set| {
        shm_set.attach(pid);
        Ok((shm_set.vmo().clone(), shm_set.size()))
    })?;
    let size = size.align_up(PAGE_SIZE);

    let mut vm_perms = VmPerms::READ;
    if !shmflg.contains(ShmFlags::SHM_RDONLY) {
        vm_perms |= VmPerms::WRITE;
    }
    if shmflg.contains(ShmFlags::SHM_EXEC) {
        vm_perms |= VmPerms::EXEC;
    }

    let user_space = ctx.user_space();
    let vmar = user_space.vmar();
    let map_result: Result<Vaddr> = (|| {
        let mut options = vmar
            .new_map(size, vm_perms)
            .map_mode(MmapMode::Shared)
            .vmo(vmo);

        if shmflg.contains(ShmFlags::SHM_RDONLY) {
            options = options.may_perms(VmPerms::ALL_MAY_PERMS - VmPerms::MAY_WRITE);
        }
        if shmaddr != 0 {
            let addr = if shmflg.contains(ShmFlags::SHM_RND) {
                shmaddr.align_down(PAGE_SIZE)
            } else {
                if !shmaddr.is_multiple_of(PAGE_SIZE) {
                    return Err(errno!(EINVAL, "shmaddr is not aligned"));
                }
                shmaddr
            };
            let offset = if shmflg.contains(ShmFlags::SHM_REMAP) {
                VmarMapOffset::FixedReplace(addr)
            } else {
                VmarMapOffset::FixedNoReplace(addr)
            };
            options = options.offset(offset);
        }

        options.build().map_err(|error| {
            if error.error() == Errno::EEXIST {
                errno!(EINVAL, "the requested shared memory address is occupied")
            } else {
                error
            }
        })
    })();
    let map_addr = match map_result {
        Ok(addr) => addr,
        Err(error) => {
            let _ = ipc_ns.release_shm_attachment(shmid, pid);
            return Err(error);
        }
    };
    ipc_ns.record_shm_attachment(pid, map_addr, shmid);

    Ok(map_addr)
}

pub(crate) fn shm_detach(shmaddr: Vaddr, ipc_ns: &Arc<IpcNamespace>, ctx: &Context) -> Result<()> {
    if !shmaddr.is_multiple_of(PAGE_SIZE) {
        return Err(errno!(EINVAL, "shmaddr is not aligned"));
    }

    let pid = ctx.process.pid();
    let shmid = ipc_ns
        .take_shm_attachment(pid, shmaddr)
        .ok_or_else(|| errno!(EINVAL, "no shared memory attached at the address"))?;

    let user_space = ctx.user_space();
    let vmar = user_space.vmar();
    let unmap_result: Result<()> = (|| {
        let range = {
            let guard = vmar.query(shmaddr..shmaddr + PAGE_SIZE);
            let mapping = guard
                .iter()
                .next()
                .ok_or_else(|| errno!(EINVAL, "the address is not mapped"))?;
            mapping.map_to_addr()..mapping.map_end()
        };
        vmar.remove_mapping(range);
        Ok(())
    })();
    if let Err(error) = unmap_result {
        ipc_ns.record_shm_attachment(pid, shmaddr, shmid);
        return Err(error);
    }
    ipc_ns.release_shm_attachment(shmid, pid)?;

    Ok(())
}

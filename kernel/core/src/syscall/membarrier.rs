// SPDX-License-Identifier: MPL-2.0

use ostd::cpu::CpuSet;

use super::SyscallReturn;
use crate::prelude::*;

fn synchronize_all_cpus() {
    let full = CpuSet::new_full();
    ostd::smp::inter_processor_call(&full, || {
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    })
    .wait();
}

pub(super) fn sys_membarrier(
    cmd: u32,
    flags: u32,
    _cpu_id: i32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    const QUERY: u32 = 0;
    const GLOBAL: u32 = 1 << 0;
    const GLOBAL_EXPEDITED: u32 = 1 << 1;
    const REGISTER_GLOBAL_EXPEDITED: u32 = 1 << 2;
    const PRIVATE_EXPEDITED: u32 = 1 << 3;
    const REGISTER_PRIVATE_EXPEDITED: u32 = 1 << 4;
    const PRIVATE_EXPEDITED_SYNC_CORE: u32 = 1 << 5;
    const REGISTER_PRIVATE_EXPEDITED_SYNC_CORE: u32 = 1 << 6;
    const GET_REGISTRATIONS: u32 = 1 << 9;

    if flags != 0 {
        return Err(errno!(EINVAL, "membarrier flags are unsupported"));
    }

    const BASE_SUPPORTED: u32 = GLOBAL
        | GLOBAL_EXPEDITED
        | REGISTER_GLOBAL_EXPEDITED
        | PRIVATE_EXPEDITED
        | REGISTER_PRIVATE_EXPEDITED
        | GET_REGISTRATIONS;
    const SUPPORTED: u32 = if crate::arch::SUPPORTS_MEMBARRIER_SYNC_CORE {
        BASE_SUPPORTED | PRIVATE_EXPEDITED_SYNC_CORE | REGISTER_PRIVATE_EXPEDITED_SYNC_CORE
    } else {
        BASE_SUPPORTED
    };

    let user_space = ctx.user_space();
    let vmar = user_space.vmar();

    match cmd {
        QUERY => Ok(SyscallReturn::Return(SUPPORTED as isize)),
        GLOBAL | GLOBAL_EXPEDITED => {
            synchronize_all_cpus();
            Ok(SyscallReturn::Return(0))
        }
        REGISTER_GLOBAL_EXPEDITED => {
            if vmar.membarrier_registrations() & REGISTER_GLOBAL_EXPEDITED == 0 {
                synchronize_all_cpus();
                vmar.register_membarrier(REGISTER_GLOBAL_EXPEDITED);
            }
            Ok(SyscallReturn::Return(0))
        }
        REGISTER_PRIVATE_EXPEDITED => {
            if vmar.membarrier_registrations() & REGISTER_PRIVATE_EXPEDITED == 0 {
                synchronize_all_cpus();
                vmar.register_membarrier(REGISTER_PRIVATE_EXPEDITED);
            }
            Ok(SyscallReturn::Return(0))
        }
        PRIVATE_EXPEDITED => {
            if vmar.membarrier_registrations() & REGISTER_PRIVATE_EXPEDITED == 0 {
                return Err(errno!(
                    EPERM,
                    "private expedited membarrier is not registered"
                ));
            }
            synchronize_all_cpus();
            Ok(SyscallReturn::Return(0))
        }
        REGISTER_PRIVATE_EXPEDITED_SYNC_CORE => {
            if !crate::arch::SUPPORTS_MEMBARRIER_SYNC_CORE {
                return Err(errno!(EINVAL, "sync-core membarrier is unsupported"));
            }

            if vmar.membarrier_registrations() & REGISTER_PRIVATE_EXPEDITED_SYNC_CORE == 0 {
                synchronize_all_cpus();
                vmar.register_membarrier(REGISTER_PRIVATE_EXPEDITED_SYNC_CORE);
            }
            Ok(SyscallReturn::Return(0))
        }
        PRIVATE_EXPEDITED_SYNC_CORE => {
            if !crate::arch::SUPPORTS_MEMBARRIER_SYNC_CORE {
                return Err(errno!(EINVAL, "sync-core membarrier is unsupported"));
            }

            if vmar.membarrier_registrations() & REGISTER_PRIVATE_EXPEDITED_SYNC_CORE == 0 {
                return Err(errno!(
                    EPERM,
                    "private expedited sync-core membarrier is not registered"
                ));
            }
            synchronize_all_cpus();
            crate::arch::flush_icache_for_membarrier(vmar.vm_space())?;
            Ok(SyscallReturn::Return(0))
        }
        GET_REGISTRATIONS => Ok(SyscallReturn::Return(
            vmar.membarrier_registrations() as isize
        )),
        _ => Err(errno!(EINVAL, "membarrier command is unsupported")),
    }
}

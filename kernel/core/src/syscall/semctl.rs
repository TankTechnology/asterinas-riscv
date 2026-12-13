// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    ipc::{
        IpcControlCmd, IpcId,
        semaphore::system_v::{PermissionMode, sem::Semaphore},
    },
    prelude::*,
    process::Pid,
};

pub(super) fn sys_semctl(
    semid: i32,
    semnum: i32,
    op: i32,
    arg: Vaddr,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if semid < 0 {
        return Err(errno!(EINVAL, "negative semaphore IDs are invalid"));
    }
    let cmd = IpcControlCmd::try_from(op)?;

    debug!(
        "semctl: semid = {:?}, semnum = {}, cmd = {:?}, arg = {:x}",
        semid, semnum, cmd, arg
    );

    let ns_proxy = ctx.thread_local.borrow_ns_proxy();
    let ipc_ns = ns_proxy.ipc_ns();
    let user_space = ctx.user_space();

    if matches!(cmd, IpcControlCmd::IPC_INFO | IpcControlCmd::SEM_INFO) {
        let (highest, info) = ipc_ns.sem_info(matches!(cmd, IpcControlCmd::SEM_INFO));
        user_space.write_val(arg, &info)?;
        return Ok(SyscallReturn::Return(highest as isize));
    }
    let semid =
        IpcId::try_from(semid as u32).map_err(|_| errno!(EINVAL, "the semaphore ID is invalid"))?;

    match cmd {
        IpcControlCmd::IPC_RMID => {
            ipc_ns.remove_sem_set(semid, ctx.posix_thread)?;
        }
        IpcControlCmd::IPC_SET => {
            let entry = user_space.read_val(arg)?;
            ipc_ns.set_sem_permission(semid, entry, ctx.posix_thread)?;
        }
        IpcControlCmd::IPC_STAT | IpcControlCmd::SEM_STAT | IpcControlCmd::SEM_STAT_ANY => {
            let required_perm = if matches!(cmd, IpcControlCmd::SEM_STAT_ANY) {
                PermissionMode::empty()
            } else {
                PermissionMode::READ
            };
            let entry = ipc_ns.with_sem_set(semid, required_perm, ctx.posix_thread, |set| {
                Ok(set.semid_ds())
            })?;
            user_space.write_val(arg, &entry)?;
            if !matches!(cmd, IpcControlCmd::IPC_STAT) {
                // Our semaphore table uses the ID itself as the inventory index.
                return Ok(SyscallReturn::Return(semid.get() as isize));
            }
        }
        IpcControlCmd::SEM_GETPID => {
            fn sem_pid(sem: &Semaphore) -> Pid {
                sem.latest_modified_pid().in_namespace(current!().pid_ns())
            }
            let pid: Pid =
                ipc_ns.with_sem_set(semid, PermissionMode::READ, ctx.posix_thread, |sem_set| {
                    sem_set.get(semnum as usize, sem_pid)
                })?;

            return Ok(SyscallReturn::Return(pid as isize));
        }
        IpcControlCmd::SEM_GETVAL => {
            fn sem_val(sem: &Semaphore) -> i32 {
                sem.val()
            }
            let val: i32 =
                ipc_ns.with_sem_set(semid, PermissionMode::READ, ctx.posix_thread, |sem_set| {
                    sem_set.get(semnum as usize, sem_val)
                })?;

            return Ok(SyscallReturn::Return(val as isize));
        }
        IpcControlCmd::SEM_GETALL => {
            let values =
                ipc_ns.with_sem_set(semid, PermissionMode::READ, ctx.posix_thread, |set| {
                    set.getall()
                })?;
            user_space.write_slice(arg, &values)?;
        }
        IpcControlCmd::SEM_GETNCNT => {
            let cnt: usize =
                ipc_ns.with_sem_set(semid, PermissionMode::READ, ctx.posix_thread, |sem_set| {
                    sem_set.pending_decrease_count(semnum as usize)
                })?;

            return Ok(SyscallReturn::Return(cnt as isize));
        }
        IpcControlCmd::SEM_GETZCNT => {
            let cnt: usize =
                ipc_ns.with_sem_set(semid, PermissionMode::READ, ctx.posix_thread, |sem_set| {
                    sem_set.pending_zero_count(semnum as usize)
                })?;

            return Ok(SyscallReturn::Return(cnt as isize));
        }
        IpcControlCmd::SEM_SETVAL => {
            // In `SEM_SETVAL`, the argument is parsed as an `i32`.
            let val = arg as i32;

            ipc_ns.with_sem_set(semid, PermissionMode::ALTER, ctx.posix_thread, |sem_set| {
                sem_set.setval(semnum as usize, val, ctx.process.saved_pid())
            })?;
        }
        IpcControlCmd::SEM_SETALL => {
            ipc_ns.with_sem_set(semid, PermissionMode::ALTER, ctx.posix_thread, |set| {
                let mut values = Vec::new();
                values
                    .try_reserve_exact(set.num_sems())
                    .map_err(|_| errno!(ENOMEM))?;
                values.resize(set.num_sems(), 0u16);
                user_space.read_slice(arg, &mut values)?;
                set.setall(&values, ctx.process.saved_pid())
            })?;
        }
        IpcControlCmd::IPC_INFO | IpcControlCmd::SEM_INFO => unreachable!(),
    }

    Ok(SyscallReturn::Return(0))
}

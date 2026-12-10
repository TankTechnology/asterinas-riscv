// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{
    fs::file::{FileLike, file_table::FileDesc},
    prelude::*,
    process::{
        Pid, pid_table,
        posix_thread::{AsPosixThread, PosixThread, alien_access::AlienAccessMode},
    },
};

const KCMP_FILE: u32 = 0;
const KCMP_VM: u32 = 1;
const KCMP_FILES: u32 = 2;
const KCMP_FS: u32 = 3;
const KCMP_SIGHAND: u32 = 4;
const KCMP_TYPES: u32 = 8;
const KCMP_UNEQUAL_NO_ORDER: isize = 3;

pub(super) fn sys_kcmp(
    pid1: Pid,
    pid2: Pid,
    comparison_type: u32,
    idx1: u64,
    idx2: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    let (task1, task2) = {
        let table = pid_table::pid_table_mut();
        let t1 = table
            .get_thread(pid1)
            .ok_or_else(|| errno!(ESRCH, "no such thread"))?;
        let t2 = table
            .get_thread(pid2)
            .ok_or_else(|| errno!(ESRCH, "no such thread"))?;
        (t1, t2)
    };
    let thread1 = task1.as_posix_thread().unwrap();
    let thread2 = task2.as_posix_thread().unwrap();
    let process1 = thread1
        .weak_process()
        .upgrade()
        .ok_or_else(|| errno!(ESRCH, "process exited"))?;
    let process2 = thread2
        .weak_process()
        .upgrade()
        .ok_or_else(|| errno!(ESRCH, "process exited"))?;
    thread1.check_alien_access_from(ctx.posix_thread, AlienAccessMode::READ_WITH_REAL_CREDS)?;
    thread2.check_alien_access_from(ctx.posix_thread, AlienAccessMode::READ_WITH_REAL_CREDS)?;

    let equal = match comparison_type {
        KCMP_FILE => {
            let first = file_for_thread(thread1, file_desc(idx1)?)?;
            let second = file_for_thread(thread2, file_desc(idx2)?)?;
            Arc::ptr_eq(&first, &second)
        }
        KCMP_FILES => {
            let first = file_table_ptr_for_thread(thread1)?;
            let second = file_table_ptr_for_thread(thread2)?;
            core::ptr::eq(first, second)
        }
        KCMP_VM => Arc::ptr_eq(&process1, &process2),
        KCMP_FS => {
            let f1 = thread1.read_fs().clone();
            let f2 = thread2.read_fs().clone();
            match (f1, f2) {
                (Some(a), Some(b)) => Arc::ptr_eq(&a, &b),
                _ => false,
            }
        }
        KCMP_SIGHAND => {
            let first = process1.sig_dispositions().lock().clone();
            Arc::ptr_eq(&first, &process2.sig_dispositions().lock())
        }
        KCMP_TYPES.. => return Err(errno!(EINVAL, "invalid kcmp comparison type")),
        _ => return Err(errno!(EOPNOTSUPP, "kcmp comparison type not supported")),
    };

    let comparison = if equal { 0 } else { KCMP_UNEQUAL_NO_ORDER };
    Ok(SyscallReturn::Return(comparison))
}

fn file_for_thread(thread: &PosixThread, fd: FileDesc) -> Result<Arc<dyn FileLike>> {
    let table_guard = thread.file_table().lock();
    let table = table_guard
        .as_ref()
        .ok_or_else(|| errno!(ESRCH, "the thread file table is gone"))?;
    let file = table.read().get_file(fd)?.clone();
    Ok(file)
}

fn file_table_ptr_for_thread(
    thread: &PosixThread,
) -> Result<*const crate::fs::file::file_table::FileTable> {
    let table_guard = thread.file_table().lock();
    let table = table_guard
        .as_ref()
        .ok_or_else(|| errno!(ESRCH, "the thread file table is gone"))?;
    let read_guard = table.read();
    Ok(&*read_guard as *const _)
}

fn file_desc(index: u64) -> Result<FileDesc> {
    let raw_fd =
        i32::try_from(index).map_err(|_| errno!(EBADF, "the file descriptor is invalid"))?;
    raw_fd.try_into()
}

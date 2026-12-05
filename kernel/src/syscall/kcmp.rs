// SPDX-License-Identifier: MPL-2.0

//! The `kcmp(2)` system call.

use ostd::sync::RoArc;

use crate::{
    fs::file::{
        FileLike,
        file_table::{FileDesc, FileTable},
    },
    prelude::*,
    process::{
        Pid, pid_table,
        posix_thread::{AsPosixThread, PosixThread, alien_access::AlienAccessMode},
    },
    syscall::SyscallReturn,
};

const KCMP_FILE: u32 = 0;
const KCMP_VM: u32 = 1;
const KCMP_FILES: u32 = 2;
const KCMP_FS: u32 = 3;
const KCMP_SIGHAND: u32 = 4;
const KCMP_IO: u32 = 5;
const KCMP_SYSVSEM: u32 = 6;
const KCMP_TYPES: u32 = 8;
const KCMP_UNEQUAL_NO_ORDER: isize = 3;

/// Compares the identity of two tasks' kernel resources.
pub fn sys_kcmp(
    pid1: Pid,
    pid2: Pid,
    comparison_type: u32,
    idx1: u64,
    idx2: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    debug!(
        "pid1 = {}, pid2 = {}, type = {}, idx1 = {}, idx2 = {}",
        pid1, pid2, comparison_type, idx1, idx2
    );

    let (task1, task2) = {
        let namespace = ctx.process.pid_ns();
        let lookup = |tid| {
            let thread = if namespace.is_init() {
                pid_table::pid_table_mut().get_thread(tid)
            } else {
                namespace
                    .process_of_vpid(tid)
                    .map(|process| process.main_thread())
            };
            thread.ok_or_else(|| Error::new(Errno::ESRCH))
        };
        (lookup(pid1)?, lookup(pid2)?)
    };
    let thread1 = task1.as_posix_thread().unwrap();
    let thread2 = task2.as_posix_thread().unwrap();
    // Keep each owner alive while inspecting a thread that may be exiting.
    let process1 = thread1
        .weak_process()
        .upgrade()
        .ok_or_else(|| Error::new(Errno::ESRCH))?;
    let process2 = thread2
        .weak_process()
        .upgrade()
        .ok_or_else(|| Error::new(Errno::ESRCH))?;
    thread1.check_alien_access_from(ctx.posix_thread, AlienAccessMode::READ_WITH_REAL_CREDS)?;
    thread2.check_alien_access_from(ctx.posix_thread, AlienAccessMode::READ_WITH_REAL_CREDS)?;

    let equal = match comparison_type {
        KCMP_FILE => {
            let first = file_for_thread(thread1, file_desc(idx1)?)?;
            let second = file_for_thread(thread2, file_desc(idx2)?)?;
            Arc::ptr_eq(&first, &second)
        }
        KCMP_FILES => {
            let first = file_table_for_thread(thread1)?;
            first.ptr_eq(&file_table_for_thread(thread2)?)
        }
        KCMP_VM if Arc::ptr_eq(&process1, &process2) => true,
        KCMP_VM => {
            let first = process1.lock_vmar().snapshot();
            let second = process2.lock_vmar().snapshot();
            first.ptr_eq(&second)
        }
        KCMP_FS if Arc::ptr_eq(&task1, &task2) => true,
        KCMP_FS => {
            let first = thread1.read_fs().clone();
            Arc::ptr_eq(&first, &thread2.read_fs())
        }
        KCMP_SIGHAND if Arc::ptr_eq(&process1, &process2) => true,
        KCMP_SIGHAND => {
            let first = process1.sig_dispositions().lock().clone();
            Arc::ptr_eq(&first, &process2.sig_dispositions().lock())
        }
        KCMP_IO => thread1.io_context().shares_with(thread2.io_context()),
        KCMP_SYSVSEM => {
            let order = if core::ptr::eq(thread1, thread2) {
                core::cmp::Ordering::Equal
            } else {
                thread1.sem_undo().id().cmp(&thread2.sem_undo().id())
            };
            let result = match order {
                core::cmp::Ordering::Equal => 0,
                core::cmp::Ordering::Less => 1,
                core::cmp::Ordering::Greater => 2,
            };
            return Ok(SyscallReturn::Return(result));
        }
        KCMP_TYPES.. => {
            return_errno_with_message!(Errno::EINVAL, "invalid kcmp comparison type");
        }
        _ => {
            return_errno_with_message!(
                Errno::EOPNOTSUPP,
                "the kcmp comparison type is not supported"
            );
        }
    };

    let comparison = if equal { 0 } else { KCMP_UNEQUAL_NO_ORDER };
    Ok(SyscallReturn::Return(comparison))
}

fn file_for_thread(thread: &PosixThread, fd: FileDesc) -> Result<Arc<dyn FileLike>> {
    let table = file_table_for_thread(thread)?;
    let file = table.read().get_file(fd)?.clone();
    Ok(file)
}

fn file_table_for_thread(thread: &PosixThread) -> Result<RoArc<FileTable>> {
    thread
        .file_table()
        .lock()
        .as_ref()
        .cloned()
        .ok_or_else(|| Error::with_message(Errno::ESRCH, "the thread file table is gone"))
}

fn file_desc(index: u64) -> Result<FileDesc> {
    let raw_fd = i32::try_from(index)
        .map_err(|_| Error::with_message(Errno::EBADF, "the file descriptor is invalid"))?;
    raw_fd.try_into()
}

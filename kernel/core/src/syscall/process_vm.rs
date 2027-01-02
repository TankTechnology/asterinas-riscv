// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    prelude::*,
    process::posix_thread::{AsPosixThread, alien_access::AlienAccessMode},
};

#[repr(C)]
#[derive(Clone, Copy, Pod)]
struct IoVec {
    base: usize,
    len: usize,
}

const IOV_MAX: usize = 1024;
const COPY_CHUNK: usize = 65536;

fn copy_process_vm(
    pid: i32,
    local_ptr: Vaddr,
    local_count: usize,
    remote_ptr: Vaddr,
    remote_count: usize,
    is_read: bool,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if (local_count as isize) < 0
        || (remote_count as isize) < 0
        || local_count > IOV_MAX
        || remote_count > IOV_MAX
    {
        return Err(errno!(EINVAL, "invalid iovec count"));
    }
    if pid <= 0 {
        return Err(errno!(ESRCH, "invalid target pid"));
    }
    if local_count == 0 || remote_count == 0 {
        return Ok(SyscallReturn::Return(0));
    }

    let target = ctx
        .process
        .pid_ns()
        .process_of_vpid(pid as u32)
        .ok_or_else(|| errno!(ESRCH, "target process does not exist"))?;
    {
        let target_main = target.main_thread();
        let target_pt = target_main
            .as_posix_thread()
            .ok_or_else(|| errno!(ESRCH, "target has no main thread"))?;
        target_pt
            .check_alien_access_from(ctx.posix_thread, AlienAccessMode::ATTACH_WITH_FS_CREDS)
            .map_err(|_| errno!(EPERM, "alien memory access is denied"))?;
    }

    let user = ctx.user_space();
    let mut locals = Vec::with_capacity(local_count);
    for i in 0..local_count {
        locals.push(user.read_val::<IoVec>((local_ptr + i * size_of::<IoVec>()) as Vaddr)?);
    }
    let mut remotes = Vec::with_capacity(remote_count);
    for i in 0..remote_count {
        remotes.push(user.read_val::<IoVec>((remote_ptr + i * size_of::<IoVec>()) as Vaddr)?);
    }

    let vmar_guard = target.lock_vmar();
    let vmar = vmar_guard
        .as_ref()
        .ok_or_else(|| errno!(ESRCH, "target address space no longer exists"))?;
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut total = 0usize;
    let (mut li, mut lo, mut ri, mut ro) = (0usize, 0usize, 0usize, 0usize);
    while li < locals.len() && ri < remotes.len() {
        let l_rem = locals[li].len.saturating_sub(lo);
        if l_rem == 0 {
            li += 1;
            lo = 0;
            continue;
        }
        let r_rem = remotes[ri].len.saturating_sub(ro);
        if r_rem == 0 {
            ri += 1;
            ro = 0;
            continue;
        }
        let n = l_rem.min(r_rem).min(COPY_CHUNK);
        let l_addr = locals[li].base.saturating_add(lo);
        let r_addr = remotes[ri].base.saturating_add(ro);
        let moved = if is_read {
            let mut w = VmWriter::from(&mut buf[..n]).to_fallible();
            let got = match vmar.read_alien(r_addr, &mut w) {
                Ok(g) => g,
                Err((_, g)) => g,
            };
            if got == 0 || user.write_bytes(l_addr as Vaddr, &buf[..got]).is_err() {
                0
            } else {
                got
            }
        } else {
            if user.read_bytes(l_addr as Vaddr, &mut buf[..n]).is_err() {
                if total == 0 {
                    return Err(errno!(EFAULT, "local iovec buffer is inaccessible"));
                }
                break;
            }
            let mut r = VmReader::from(&buf[..n]).to_fallible();
            match vmar.write_alien(r_addr, &mut r) {
                Ok(p) => p,
                Err((_, p)) => p,
            }
        };
        if moved == 0 {
            if total == 0 {
                return Err(errno!(EFAULT, "remote memory is inaccessible"));
            }
            break;
        }
        total += moved;
        lo += moved;
        ro += moved;
        if moved < n {
            break;
        }
    }

    Ok(SyscallReturn::Return(total as _))
}

pub(super) fn sys_process_vm_readv(
    pid: i32,
    local_ptr: Vaddr,
    local_count: usize,
    remote_ptr: Vaddr,
    remote_count: usize,
    flags: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags != 0 {
        return Err(errno!(EINVAL, "process_vm flags must be zero"));
    }
    copy_process_vm(
        pid,
        local_ptr,
        local_count,
        remote_ptr,
        remote_count,
        true,
        ctx,
    )
}

pub(super) fn sys_process_vm_writev(
    pid: i32,
    local_ptr: Vaddr,
    local_count: usize,
    remote_ptr: Vaddr,
    remote_count: usize,
    flags: u64,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags != 0 {
        return Err(errno!(EINVAL, "process_vm flags must be zero"));
    }
    copy_process_vm(
        pid,
        local_ptr,
        local_count,
        remote_ptr,
        remote_count,
        false,
        ctx,
    )
}

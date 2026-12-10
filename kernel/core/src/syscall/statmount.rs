// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::{
        file::{InodeHandle, file_table::RawFileDesc},
        pseudofs::NsFile,
        vfs::path::{MNT_UNIQUE_ID_MIN, MountNamespace, MountStat},
    },
    prelude::*,
};

const MNT_ID_REQ_SIZE_VER0: usize = 24;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct MountRequest {
    size: u32,
    mnt_ns_fd: u32,
    pub(super) mnt_id: u64,
    pub(super) param: u64,
    mnt_ns_id: u64,
}

pub(super) fn read_mnt_id_req(
    req_ptr: Vaddr,
    ctx: &Context,
) -> Result<(MountRequest, Arc<MountNamespace>)> {
    let user = ctx.user_space();
    let size = user.read_val::<u32>(req_ptr)? as usize;
    if size < MNT_ID_REQ_SIZE_VER0 {
        return Err(errno!(EINVAL, "unsupported mnt_id_req size"));
    }
    if size > PAGE_SIZE {
        return Err(errno!(E2BIG, "mnt_id_req size is too large"));
    }

    let mut raw_bytes = [0u8; size_of::<MountRequest>()];
    let copy_len = size.min(raw_bytes.len());
    user.read_bytes(req_ptr, &mut raw_bytes[..copy_len])?;
    if size > raw_bytes.len() {
        let mut tail = [0u8; 64];
        let mut off = raw_bytes.len();
        while off < size {
            let step = (size - off).min(tail.len());
            user.read_bytes(req_ptr + off, &mut tail[..step])?;
            if tail[..step].iter().any(|&b| b != 0) {
                return Err(errno!(E2BIG, "unsupported trailing mnt_id_req fields"));
            }
            off += step;
        }
    }

    let req = MountRequest::from_bytes(&raw_bytes);
    if size == MNT_ID_REQ_SIZE_VER0 && req.mnt_ns_fd != 0 {
        return Err(errno!(EINVAL, "non-zero spare field"));
    }

    let current_ns = ctx.thread_local.borrow_ns_proxy().mnt_ns().clone();
    let ns = match (req.mnt_ns_id, req.mnt_ns_fd) {
        (0, 0) => current_ns.clone(),
        (id, 0) => {
            MountNamespace::lookup_stat_id(id).ok_or_else(|| errno!(ENOENT, "no such mnt_ns"))?
        }
        (0, fd) => {
            let raw_fd = RawFileDesc::try_from(u64::from(fd))
                .map_err(|_| errno!(EBADF, "invalid mount namespace fd"))?;
            let file = ctx
                .thread_local
                .borrow_file_table()
                .read()
                .get_file(raw_fd.try_into()?)?
                .clone();
            let handle = file
                .downcast_ref::<InodeHandle>()
                .ok_or_else(|| errno!(EINVAL, "fd is not a namespace file"))?;
            let ns_file = handle
                .downcast_open_file::<NsFile<MountNamespace>>()?
                .ok_or_else(|| errno!(EINVAL, "fd is not a mount namespace"))?;
            ns_file.ns().clone()
        }
        _ => {
            return Err(errno!(
                EINVAL,
                "cannot specify both mnt_ns_id and mnt_ns_fd"
            ));
        }
    };
    if !Arc::ptr_eq(&ns, &current_ns) {
        ns.check_admin(ctx.posix_thread)?;
    }

    Ok((req, ns))
}

pub(super) fn sys_statmount(
    req_ptr: Vaddr,
    buf_ptr: Vaddr,
    buf_size: usize,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags != 0 {
        return Err(errno!(EINVAL, "invalid statmount flags"));
    }

    let (req, ns) = read_mnt_id_req(req_ptr, ctx)?;
    if req.mnt_id < MNT_UNIQUE_ID_MIN {
        return Err(errno!(EINVAL, "mnt_id is not a valid unique mount ID"));
    }

    let resolver = ctx.thread_local.borrow_fs().resolver().read().clone();
    let (mut record, strings) =
        ns.stat_mount(req.mnt_id, req.param, &resolver, ctx.posix_thread)?;
    let header = size_of::<MountStat>();
    let total = header
        .checked_add(strings.len())
        .ok_or_else(|| errno!(EOVERFLOW, "statmount buffer size overflow"))?;
    if !strings.is_empty() && total > buf_size {
        return Err(errno!(EOVERFLOW, "statmount output buffer is too small"));
    }

    let copied = total.min(buf_size);
    record.size = copied
        .try_into()
        .map_err(|_| errno!(EOVERFLOW, "statmount record size overflow"))?;
    let user = ctx.user_space();
    let mut writer = user.writer(buf_ptr, copied)?;
    writer.write_fallible(&mut VmReader::from(
        &record.as_bytes()[..copied.min(header)],
    ))?;
    if !strings.is_empty() {
        writer.write_fallible(&mut VmReader::from(strings.as_slice()))?;
    }

    Ok(SyscallReturn::Return(0))
}

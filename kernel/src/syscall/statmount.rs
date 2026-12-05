// SPDX-License-Identifier: MPL-2.0

use ostd::mm::VmIo;

use super::SyscallReturn;
use crate::{
    fs::{
        file::InodeHandle,
        pseudofs::NsFile,
        vfs::path::{MNT_UNIQUE_ID_MIN, MountNamespace, MountStat},
    },
    prelude::*,
    util::CopyCompat,
};

#[repr(C)]
#[derive(Clone, Copy, Pod)]
struct MountRequest {
    size: u32,
    namespace_fd: u32,
    mount_id: u64,
    mask: u64,
    namespace_id: u64,
}

pub(super) fn sys_statmount(
    req_ptr: Vaddr,
    buf_ptr: Vaddr,
    buf_size: usize,
    flags: u32,
    ctx: &Context,
) -> Result<SyscallReturn> {
    if flags != 0 {
        return_errno!(Errno::EINVAL);
    }
    let user = ctx.user_space();
    let size = user.read_val::<u32>(req_ptr)? as usize;
    if size < 24 {
        return_errno!(Errno::EINVAL);
    }
    if size > PAGE_SIZE {
        return_errno!(Errno::E2BIG);
    }
    let req: MountRequest = user.read_val_compat(req_ptr, size)?;
    if req.mount_id < MNT_UNIQUE_ID_MIN {
        return_errno!(Errno::EINVAL);
    }
    let current_ns = ctx.thread_local.borrow_ns_proxy().unwrap().mnt_ns().clone();
    let ns = match (req.namespace_id, req.namespace_fd) {
        (0, 0) => current_ns.clone(),
        (id, 0) => MountNamespace::lookup_stat_id(id).ok_or(Error::new(Errno::ENOENT))?,
        (0, fd) => {
            let table = ctx.thread_local.borrow_file_table();
            let file = table
                .unwrap()
                .read()
                .get_file(fd.cast_signed().try_into()?)?
                .clone();
            let handle = file
                .downcast_ref::<InodeHandle>()
                .ok_or(Error::new(Errno::EINVAL))?;
            let ns_file = handle
                .downcast_open_file::<NsFile<MountNamespace>>()?
                .ok_or(Error::new(Errno::EINVAL))?;
            ns_file.ns().clone()
        }
        _ => return_errno!(Errno::EINVAL),
    };
    if !Arc::ptr_eq(&ns, &current_ns) {
        ns.check_admin(ctx.posix_thread)?;
    }
    let resolver = ctx.thread_local.borrow_fs().resolver().read().clone();
    let (mut record, strings) =
        ns.stat_mount(req.mount_id, req.mask, &resolver, ctx.posix_thread)?;
    let header = size_of::<MountStat>();
    let total = header
        .checked_add(strings.len())
        .ok_or(Error::new(Errno::EOVERFLOW))?;
    if !strings.is_empty() && total > buf_size {
        return_errno!(Errno::EOVERFLOW);
    }
    let copied = total.min(buf_size);
    record.size = copied
        .try_into()
        .map_err(|_| Error::new(Errno::EOVERFLOW))?;
    let mut writer = user.writer(buf_ptr, copied)?;
    writer.write_fallible(&mut VmReader::from(
        &record.as_bytes()[..copied.min(header)],
    ))?;
    writer.write_fallible(&mut VmReader::from(strings.as_slice()))?;
    Ok(SyscallReturn::Return(0))
}

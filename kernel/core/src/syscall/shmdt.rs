// SPDX-License-Identifier: MPL-2.0

use super::SyscallReturn;
use crate::{ipc::shared_memory::shm::shm_detach, prelude::*};

pub(super) fn sys_shmdt(addr: Vaddr, ctx: &Context) -> Result<SyscallReturn> {
    shm_detach(addr, ctx)?;
    Ok(SyscallReturn::Return(0))
}

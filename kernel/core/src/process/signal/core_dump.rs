// SPDX-License-Identifier: MPL-2.0

//! Bounded ELF core records. Only the faulting RV64 thread's integer
//! registers are emitted. No mappings, helper processes or pipe patterns.

use ostd::arch::cpu::context::UserContext;

use super::sig_num::SigNum;
use crate::prelude::*;

pub(crate) static CORE_PATTERN: Mutex<String> = Mutex::new(String::new());

#[cfg(not(target_arch = "riscv64"))]
pub(super) fn write_core(_: &Context, _: &UserContext, _: SigNum) -> Result<()> {
    Err(Error::new(Errno::EOPNOTSUPP))
}

#[cfg(target_arch = "riscv64")]
pub(super) fn write_core(ctx: &Context, user: &UserContext, sig: SigNum) -> Result<()> {
    use crate::{fs::file::SyncMode, process::ResourceType};

    let creds = ctx.posix_thread.credentials();
    if !ctx.process.dumpable()
        || creds.ruid() != creds.euid()
        || creds.ruid() != creds.suid()
        || creds.ruid() != creds.fsuid()
        || creds.rgid() != creds.egid()
        || creds.rgid() != creds.sgid()
        || creds.rgid() != creds.fsgid()
    {
        return Err(Error::new(Errno::EPERM));
    }
    let limits = ctx.process.resource_limits();
    let bytes = record(user, sig, ctx.posix_thread.local_tid(&ctx.process));
    for resource in [ResourceType::RLIMIT_CORE, ResourceType::RLIMIT_FSIZE] {
        if limits.get_rlimit(resource).get_cur() < bytes.len() as u64 {
            return Err(Error::new(Errno::EFBIG));
        }
    }
    let pattern = CORE_PATTERN.lock().clone();
    let pattern = if pattern.is_empty() {
        "core.%p"
    } else {
        pattern.as_str()
    };
    let name = pattern.replace("%p", &alloc::format!("{}", ctx.process.local_pid()));
    let file = crate::syscall::create_core(ctx, &name)?;
    let n = file.write(&mut VmReader::from(&bytes[..]).to_fallible())?;
    if n != bytes.len() {
        return Err(Error::new(Errno::EIO));
    }
    file.sync(SyncMode::Full)
}

#[cfg(target_arch = "riscv64")]
fn record(user: &UserContext, sig: SigNum, tid: u32) -> [u8; 516] {
    use ostd::user::UserContextApi;
    // ELF64 header, one PT_NOTE header, padded CORE name, elf_prstatus.
    let mut out = [0; 516];
    out[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    out[16..18].copy_from_slice(&4u16.to_le_bytes());
    out[18..20].copy_from_slice(&243u16.to_le_bytes());
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[32..40].copy_from_slice(&64u64.to_le_bytes());
    out[52..54].copy_from_slice(&64u16.to_le_bytes());
    out[54..56].copy_from_slice(&56u16.to_le_bytes());
    out[56..58].copy_from_slice(&1u16.to_le_bytes());
    out[64..68].copy_from_slice(&4u32.to_le_bytes());
    out[72..80].copy_from_slice(&120u64.to_le_bytes());
    out[96..104].copy_from_slice(&396u64.to_le_bytes());
    out[112..120].copy_from_slice(&4u64.to_le_bytes());
    out[120..124].copy_from_slice(&5u32.to_le_bytes());
    out[124..128].copy_from_slice(&376u32.to_le_bytes());
    out[128..132].copy_from_slice(&1u32.to_le_bytes());
    out[132..136].copy_from_slice(b"CORE");
    let status = &mut out[140..];
    status[0] = sig.as_u8();
    status[12] = sig.as_u8();
    status[32..36].copy_from_slice(&tid.to_le_bytes());
    let r = user.general_regs();
    let regs = [
        user.instruction_pointer(),
        r.ra,
        r.sp,
        r.gp,
        r.tp,
        r.t0,
        r.t1,
        r.t2,
        r.s0,
        r.s1,
        r.a0,
        r.a1,
        r.a2,
        r.a3,
        r.a4,
        r.a5,
        r.a6,
        r.a7,
        r.s2,
        r.s3,
        r.s4,
        r.s5,
        r.s6,
        r.s7,
        r.s8,
        r.s9,
        r.s10,
        r.s11,
        r.t3,
        r.t4,
        r.t5,
        r.t6,
    ];
    for (slot, val) in status[112..368].chunks_exact_mut(8).zip(regs) {
        slot.copy_from_slice(&val.to_le_bytes());
    }
    out
}

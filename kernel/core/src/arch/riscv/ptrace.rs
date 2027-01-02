// SPDX-License-Identifier: MPL-2.0

//! RISC-V ptrace register ABI.

use ostd::{
    arch::cpu::context::{FpuContext, UserContext},
    user::UserContextApi,
};

use crate::{prelude::*, process::posix_thread::ThreadLocal};

/// Linux `struct user_regs_struct` in the `NT_PRSTATUS` regset.
///
/// Reference: <https://codebrowser.dev/linux/linux/arch/riscv/include/uapi/asm/ptrace.h.html#24>.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct GeneralRegs {
    pc: usize,
    ra: usize,
    sp: usize,
    gp: usize,
    tp: usize,
    t0: usize,
    t1: usize,
    t2: usize,
    s0: usize,
    s1: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    s2: usize,
    s3: usize,
    s4: usize,
    s5: usize,
    s6: usize,
    s7: usize,
    s8: usize,
    s9: usize,
    s10: usize,
    s11: usize,
    t3: usize,
    t4: usize,
    t5: usize,
    t6: usize,
}

impl GeneralRegs {
    /// Writes the registers back into a user context (used at resume, after a
    /// tracer may have changed them with `PTRACE_SETREGSET`).
    fn apply_to_user_context(&self, ctx: &mut UserContext) {
        ctx.set_instruction_pointer(self.pc);
        let regs = ctx.general_regs_mut();
        regs.ra = self.ra;
        regs.sp = self.sp;
        regs.gp = self.gp;
        regs.tp = self.tp;
        regs.t0 = self.t0;
        regs.t1 = self.t1;
        regs.t2 = self.t2;
        regs.s0 = self.s0;
        regs.s1 = self.s1;
        regs.a0 = self.a0;
        regs.a1 = self.a1;
        regs.a2 = self.a2;
        regs.a3 = self.a3;
        regs.a4 = self.a4;
        regs.a5 = self.a5;
        regs.a6 = self.a6;
        regs.a7 = self.a7;
        regs.s2 = self.s2;
        regs.s3 = self.s3;
        regs.s4 = self.s4;
        regs.s5 = self.s5;
        regs.s6 = self.s6;
        regs.s7 = self.s7;
        regs.s8 = self.s8;
        regs.s9 = self.s9;
        regs.s10 = self.s10;
        regs.s11 = self.s11;
        regs.t3 = self.t3;
        regs.t4 = self.t4;
        regs.t5 = self.t5;
        regs.t6 = self.t6;
    }

    /// Captures the Linux ABI register order while the tracee is stopped.
    fn from_user_context(ctx: &UserContext) -> Self {
        let regs = ctx.general_regs();
        Self {
            pc: ctx.instruction_pointer(),
            ra: regs.ra,
            sp: regs.sp,
            gp: regs.gp,
            tp: regs.tp,
            t0: regs.t0,
            t1: regs.t1,
            t2: regs.t2,
            s0: regs.s0,
            s1: regs.s1,
            a0: regs.a0,
            a1: regs.a1,
            a2: regs.a2,
            a3: regs.a3,
            a4: regs.a4,
            a5: regs.a5,
            a6: regs.a6,
            a7: regs.a7,
            s2: regs.s2,
            s3: regs.s3,
            s4: regs.s4,
            s5: regs.s5,
            s6: regs.s6,
            s7: regs.s7,
            s8: regs.s8,
            s9: regs.s9,
            s10: regs.s10,
            s11: regs.s11,
            t3: regs.t3,
            t4: regs.t4,
            t5: regs.t5,
            t6: regs.t6,
        }
    }
}

const _: () = assert!(size_of::<GeneralRegs>() == 32 * size_of::<usize>());

/// ELF note types supported by the RISC-V ptrace ABI.
#[repr(u32)]
#[derive(Clone, Copy, TryFromInt)]
pub(crate) enum Regset {
    General = 1,
    FloatingPoint = 2,
}

impl Regset {
    pub(crate) fn validate_and_truncate_len(self, len: usize) -> Result<usize> {
        if !len.is_multiple_of(size_of::<usize>()) {
            return Err(errno!(EINVAL, "unaligned ptrace regset length"));
        }
        let size = match self {
            Self::General => size_of::<GeneralRegs>(),
            Self::FloatingPoint => FP_SIZE,
        };
        Ok(len.min(size))
    }
}

// Linux exposes the D-extension layout for NT_PRFPREG. The final word
// holds the 32-bit FCSR followed by four zero bytes, even on short reads.
// See <https://github.com/torvalds/linux/blob/v6.12/arch/riscv/kernel/ptrace.c#L48-L76>.
const FP_SIZE: usize = 33 * size_of::<u64>();
const FP_DATA_END: usize = FP_SIZE - size_of::<u32>();

pub(crate) struct PtraceState {
    general: GeneralRegs,
    fpu: FpuContext,
    is_fpu_dirty: bool,
}

impl PtraceState {
    pub(crate) fn new(ctx: &UserContext, thread_local: &ThreadLocal) -> Self {
        let supp = thread_local.supp_user_context();
        Self {
            general: GeneralRegs::from_user_context(ctx),
            fpu: supp.fpu().get(),
            is_fpu_dirty: false,
        }
    }

    pub(crate) fn restore(self, ctx: &mut UserContext, thread_local: &ThreadLocal) {
        let supp = thread_local.supp_user_context();
        self.general.apply_to_user_context(ctx);
        if self.is_fpu_dirty {
            supp.fpu().set(self.fpu);
        }
    }

    fn fp_regs(&self) -> Result<[u8; FP_SIZE]> {
        let src = self.fpu.as_bytes();
        if src.len() != FP_SIZE {
            return Err(errno!(EINVAL, "expected D-extension context"));
        }
        let mut regs = [0; FP_SIZE];
        regs[..FP_DATA_END].copy_from_slice(&src[..FP_DATA_END]);
        Ok(regs)
    }

    pub(crate) fn get_regset(&self, set: Regset, writer: &mut VmWriter) -> Result<()> {
        let fp;
        let bytes = match set {
            Regset::General => self.general.as_bytes(),
            Regset::FloatingPoint => {
                fp = self.fp_regs()?;
                &fp[..]
            }
        };
        writer.write_fallible(&mut VmReader::from(bytes))?;
        Ok(())
    }

    pub(crate) fn set_regset(&mut self, set: Regset, reader: &mut VmReader) -> Result<()> {
        // Preserve registers outside the prefix and never commit a faulting copy.
        match set {
            Regset::General => {
                let mut updated = self.general;
                reader.read_fallible(&mut VmWriter::from(updated.as_mut_bytes()))?;
                self.general = updated;
            }
            Regset::FloatingPoint => {
                let mut updated = self.fp_regs()?;
                reader.read_fallible(&mut VmWriter::from(&mut updated[..]))?;
                self.fpu.as_bytes_mut()[..FP_DATA_END].copy_from_slice(&updated[..FP_DATA_END]);
                self.is_fpu_dirty = true;
            }
        }
        Ok(())
    }
}

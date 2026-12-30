// SPDX-License-Identifier: MPL-2.0

//! Architecture dependent CPU-local information utilities.

use crate::cpu::local::single_instr::{
    SingleInstructionAddAssign, SingleInstructionBitAndAssign, SingleInstructionBitOrAssign,
    SingleInstructionBitXorAssign, SingleInstructionLoad, SingleInstructionStore,
    SingleInstructionSubAssign,
};

pub(crate) fn get_base() -> u64 {
    let mut gp;
    // SAFETY: It is safe to read the register containing the CPU-local base.
    unsafe {
        core::arch::asm!(
            "mv {gp}, gp",
            gp = out(reg) gp,
            options(preserves_flags, nostack)
        );
    }
    gp
}

// SAFETY invariants for all RISC-V single-instruction CPU-local ops below:
// 1. `gp` holds the current CPU's `.cpu_local` base address throughout kernel
//    execution and is preserved across S-mode traps (`trap.S` keeps live kernel `gp`).
// 2. Asterinas never preempts or migrates a task inside an S-mode hardware
//    interrupt handler (`schedule()`/`might_preempt()` are only invoked
//    synchronously from task context). Therefore, computing `addr = gp + offset`
//    and executing a single load (`ld`/`lw`/`lh`/`lb`), store (`sd`/`sw`/`sh`/`sb`),
//    or RV64A atomic RMW (`amoadd`/`amoand`/`amoor`/`amoxor`) cannot migrate
//    across CPUs and is atomic with respect to local interrupts on the same CPU,
//    without needing to disable/re-enable IRQs via `csrrci`/`csrsi`.

macro_rules! impl_load_store_for {
    ($([$typ:ty, $load_inst:literal, $store_inst:literal])*) => {$(
        impl SingleInstructionLoad for $typ {
            #[inline(always)]
            unsafe fn load(offset: usize) -> Self {
                let val: Self;
                // SAFETY: See module-level safety invariants above.
                unsafe {
                    core::arch::asm!(
                        "add {tmp}, gp, {offset}",
                        concat!($load_inst, " {val}, 0({tmp})"),
                        tmp = out(reg) _,
                        offset = in(reg) offset,
                        val = lateout(reg) val,
                        options(nostack, readonly),
                    );
                }
                val
            }
        }

        impl SingleInstructionStore for $typ {
            #[inline(always)]
            unsafe fn store(offset: usize, val: Self) {
                // SAFETY: See module-level safety invariants above.
                unsafe {
                    core::arch::asm!(
                        "add {tmp}, gp, {offset}",
                        concat!($store_inst, " {val}, 0({tmp})"),
                        tmp = out(reg) _,
                        offset = in(reg) offset,
                        val = in(reg) val,
                        options(nostack),
                    );
                }
            }
        }
    )*};
}

macro_rules! impl_amo_rmw_for {
    ($([$typ:ty, $suffix:literal])*) => {$(
        impl SingleInstructionAddAssign<$typ> for $typ {
            #[inline(always)]
            unsafe fn add_assign(offset: usize, val: Self) {
                // SAFETY: See module-level safety invariants above.
                unsafe {
                    core::arch::asm!(
                        "add {tmp}, gp, {offset}",
                        concat!("amoadd.", $suffix, " zero, {val}, ({tmp})"),
                        tmp = out(reg) _,
                        offset = in(reg) offset,
                        val = in(reg) val,
                        options(nostack),
                    );
                }
            }
        }

        impl SingleInstructionSubAssign<$typ> for $typ {
            #[inline(always)]
            unsafe fn sub_assign(offset: usize, val: Self) {
                // SAFETY: See module-level safety invariants above.
                unsafe {
                    core::arch::asm!(
                        "neg {neg}, {val}",
                        "add {tmp}, gp, {offset}",
                        concat!("amoadd.", $suffix, " zero, {neg}, ({tmp})"),
                        neg = out(reg) _,
                        tmp = out(reg) _,
                        offset = in(reg) offset,
                        val = in(reg) val,
                        options(nostack),
                    );
                }
            }
        }

        impl SingleInstructionBitAndAssign<$typ> for $typ {
            #[inline(always)]
            unsafe fn bitand_assign(offset: usize, val: Self) {
                // SAFETY: See module-level safety invariants above.
                unsafe {
                    core::arch::asm!(
                        "add {tmp}, gp, {offset}",
                        concat!("amoand.", $suffix, " zero, {val}, ({tmp})"),
                        tmp = out(reg) _,
                        offset = in(reg) offset,
                        val = in(reg) val,
                        options(nostack),
                    );
                }
            }
        }

        impl SingleInstructionBitOrAssign<$typ> for $typ {
            #[inline(always)]
            unsafe fn bitor_assign(offset: usize, val: Self) {
                // SAFETY: See module-level safety invariants above.
                unsafe {
                    core::arch::asm!(
                        "add {tmp}, gp, {offset}",
                        concat!("amoor.", $suffix, " zero, {val}, ({tmp})"),
                        tmp = out(reg) _,
                        offset = in(reg) offset,
                        val = in(reg) val,
                        options(nostack),
                    );
                }
            }
        }

        impl SingleInstructionBitXorAssign<$typ> for $typ {
            #[inline(always)]
            unsafe fn bitxor_assign(offset: usize, val: Self) {
                // SAFETY: See module-level safety invariants above.
                unsafe {
                    core::arch::asm!(
                        "add {tmp}, gp, {offset}",
                        concat!("amoxor.", $suffix, " zero, {val}, ({tmp})"),
                        tmp = out(reg) _,
                        offset = in(reg) offset,
                        val = in(reg) val,
                        options(nostack),
                    );
                }
            }
        }
    )*};
}

impl_load_store_for!(
    [u64,   "ld",  "sd"]
    [usize, "ld",  "sd"]
    [i64,   "ld",  "sd"]
    [isize, "ld",  "sd"]
    [u32,   "lwu", "sw"]
    [i32,   "lw",  "sw"]
    [u16,   "lhu", "sh"]
    [i16,   "lh",  "sh"]
    [u8,    "lbu", "sb"]
    [i8,    "lb",  "sb"]
);

impl_amo_rmw_for!(
    [u64,   "d"]
    [usize, "d"]
    [i64,   "d"]
    [isize, "d"]
    [u32,   "w"]
    [i32,   "w"]
);

macro_rules! impl_generic_load_store_for {
    ($([<$gen_type:ident $(, $more_gen_type:ident)*>, $typ:ty])*) => {$(
        impl<$gen_type $(, $more_gen_type)*> SingleInstructionLoad for $typ {
            #[inline(always)]
            unsafe fn load(offset: usize) -> Self {
                let val: Self;
                // SAFETY: See module-level safety invariants above.
                unsafe {
                    core::arch::asm!(
                        "add {tmp}, gp, {offset}",
                        "ld {val}, 0({tmp})",
                        tmp = out(reg) _,
                        offset = in(reg) offset,
                        val = lateout(reg) val,
                        options(nostack, readonly),
                    );
                }
                val
            }
        }

        impl<$gen_type $(, $more_gen_type)*> SingleInstructionStore for $typ {
            #[inline(always)]
            unsafe fn store(offset: usize, val: Self) {
                // SAFETY: See module-level safety invariants above.
                unsafe {
                    core::arch::asm!(
                        "add {tmp}, gp, {offset}",
                        "sd {val}, 0({tmp})",
                        tmp = out(reg) _,
                        offset = in(reg) offset,
                        val = in(reg) val,
                        options(nostack),
                    );
                }
            }
        }
    )*};
}

impl_generic_load_store_for!(
    [<T>, *const T]
    [<T>, *mut T]
    [<T, R>, fn(T) -> R]
);

impl SingleInstructionLoad for bool {
    #[inline(always)]
    unsafe fn load(offset: usize) -> Self {
        let val: u8;
        // SAFETY: See module-level safety invariants above.
        unsafe {
            core::arch::asm!(
                "add {tmp}, gp, {offset}",
                "lbu {val}, 0({tmp})",
                tmp = out(reg) _,
                offset = in(reg) offset,
                val = lateout(reg) val,
                options(nostack, readonly),
            );
        }
        debug_assert!(val == 1 || val == 0);
        val == 1
    }
}

impl SingleInstructionStore for bool {
    #[inline(always)]
    unsafe fn store(offset: usize, val: Self) {
        let val: u8 = if val { 1 } else { 0 };
        // SAFETY: See module-level safety invariants above.
        unsafe {
            core::arch::asm!(
                "add {tmp}, gp, {offset}",
                "sb {val}, 0({tmp})",
                tmp = out(reg) _,
                offset = in(reg) offset,
                val = in(reg) val,
                options(nostack),
            );
        }
    }
}

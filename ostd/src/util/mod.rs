// SPDX-License-Identifier: MPL-2.0

//! Utility types and methods.

mod either;
pub mod id_set;
mod macros;
pub(crate) mod ops;
pub(crate) mod range_alloc;
#[cfg(any(debug_assertions, all(target_arch = "x86_64", feature = "cvm_guest")))]
pub(crate) mod range_counter;

pub use either::Either;

/// Collects up to `out.len()` nonzero PCs from the current kernel stack.
/// Returns the number of entries written. Do not expose raw PCs to userspace.
pub fn capture_stack(out: &mut [usize]) -> usize {
    use core::ffi::c_void;

    use unwinding::abi::{_Unwind_Backtrace, _Unwind_GetIP, UnwindContext, UnwindReasonCode};

    struct Data<'a> {
        out: &'a mut [usize],
        len: usize,
    }

    extern "C" fn callback(unwind_ctx: &UnwindContext<'_>, arg: *mut c_void) -> UnwindReasonCode {
        // SAFETY: The synchronous unwinder passes back the pointer to our
        // live Data below. Each callback has exclusive access until it returns.
        let data = unsafe { &mut *(arg as *mut Data) };
        let pc = _Unwind_GetIP(unwind_ctx);
        if pc > 0 && data.len < data.out.len() {
            data.out[data.len] = pc;
            data.len += 1;
        }
        if data.len >= data.out.len() {
            UnwindReasonCode::NORMAL_STOP
        } else {
            UnwindReasonCode::NO_REASON
        }
    }

    let mut data = Data { out, len: 0 };
    let _ = _Unwind_Backtrace(callback, &mut data as *mut _ as _);
    data.len
}

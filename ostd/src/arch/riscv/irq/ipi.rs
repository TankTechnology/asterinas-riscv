// SPDX-License-Identifier: MPL-2.0

//! Inter-processor interrupts.

use spin::Once;

use crate::{cpu::PinCurrentCpu, error::Error, irq::IrqLine, prelude::Result};

const XLEN: usize = usize::BITS as usize;
const XLEN_MASK: usize = XLEN - 1;

/// Hardware-specific, architecture-dependent CPU ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HwCpuId(u32);

impl HwCpuId {
    pub(crate) fn read_current(_guard: &dyn PinCurrentCpu) -> Self {
        // No races because of `_guard`.
        Self(crate::arch::boot::smp::get_current_hart_id())
    }
}

pub(in crate::arch) static IPI_IRQ: Once<IrqLine> = Once::new();

/// Initializes the global IPI-related state and local state on the BSP.
///
/// # Safety
///
/// This function can only be called on the BSP and before any other
/// IPI-related function is called.
pub(in crate::arch) unsafe fn init_on_bsp() {
    let mut irq = IrqLine::alloc().unwrap();
    // SAFETY: This will be called upon an inter-processor interrupt.
    irq.on_active(|f| unsafe { crate::smp::do_inter_processor_call(f) });
    IPI_IRQ.call_once(|| irq);

    // SAFETY: Enabling the software interrupts is safe here because this
    // function cannot be called when others can perform IPI-related
    // operations. And it has no side-effects.
    unsafe { riscv::register::sie::set_ssoft() };
}

/// Initializes the IPI-related state on this AP.
///
/// # Safety
///
/// This function can only be called before any other harts can send IPIs to
/// this application hart.
pub(in crate::arch) unsafe fn init_on_ap() {
    // SAFETY: Enabling the software interrupts is safe here due to the same
    // reasons mentioned in `init_on_bsp`.
    unsafe { riscv::register::sie::set_ssoft() };
}

/// Sends a general inter-processor interrupt (IPI) to the specified CPU.
pub(crate) fn send_ipi(hw_cpu_id: HwCpuId, _guard: &dyn PinCurrentCpu) -> Result<()> {
    let ret = sbi_rt::send_ipi(single_hart_mask(hw_cpu_id));

    if ret.error == 0 {
        crate::debug!("Successfully sent IPI to hart {}", hw_cpu_id.0);
        Ok(())
    } else {
        crate::error!(
            "Failed to send IPI to hart {}: error code {}",
            hw_cpu_id.0,
            ret.error
        );
        Err(Error::IoError)
    }
}

/// Flushes the instruction cache on all online harts via SBI RFENCE.
pub(crate) fn remote_fence_i_all_online_harts(hw_cpu_ids: &[HwCpuId]) -> Result<()> {
    remote_fence_i_all_online_harts_with(hw_cpu_ids, sbi_rt::remote_fence_i)
}

/// Flushes the instruction cache on the harts corresponding to `targets` via SBI RFENCE.
pub(crate) fn remote_fence_i_cpuset(
    targets: &crate::cpu::CpuSet,
    hw_cpu_ids: &[HwCpuId],
) -> Result<()> {
    use crate::util::id_set::Id;

    let mut first_word_mask = 0usize;
    let mut fits_first_word = true;
    for cpu_id in targets.iter() {
        let hw_id = hw_cpu_ids[cpu_id.as_usize()].0 as usize;
        if hw_id >= XLEN {
            fits_first_word = false;
            break;
        }
        first_word_mask |= 1 << hw_id;
    }

    if fits_first_word {
        if first_word_mask == 0 {
            return Ok(());
        }
        let ret = sbi_rt::remote_fence_i(sbi_rt::HartMask::from_mask_base(first_word_mask, 0));
        if ret.error != 0 {
            crate::error!("SBI remote fence.i failed: error code {}", ret.error);
            return Err(Error::IoError);
        }
        return Ok(());
    }

    for cpu_id in targets.iter() {
        let hw_cpu_id = hw_cpu_ids[cpu_id.as_usize()];
        let ret = sbi_rt::remote_fence_i(single_hart_mask(hw_cpu_id));
        if ret.error != 0 {
            crate::error!(
                "SBI remote fence.i to hart {} failed: error code {}",
                hw_cpu_id.0,
                ret.error
            );
            return Err(Error::IoError);
        }
    }
    Ok(())
}

fn remote_fence_i_all_online_harts_with(
    hw_cpu_ids: &[HwCpuId],
    mut remote_fence_i: impl FnMut(sbi_rt::HartMask) -> sbi_rt::SbiRet,
) -> Result<()> {
    if let Some(hart_mask) = first_word_hart_mask(hw_cpu_ids) {
        let ret = remote_fence_i(hart_mask);
        if ret.error != 0 {
            crate::error!("SBI remote fence.i failed: error code {}", ret.error);
            return Err(Error::IoError);
        }
        return Ok(());
    }

    for &hw_cpu_id in hw_cpu_ids {
        let ret = remote_fence_i(single_hart_mask(hw_cpu_id));
        if ret.error != 0 {
            crate::error!(
                "SBI remote fence.i to hart {} failed: error code {}",
                hw_cpu_id.0,
                ret.error
            );
            return Err(Error::IoError);
        }
    }

    Ok(())
}

fn single_hart_mask(hw_cpu_id: HwCpuId) -> sbi_rt::HartMask {
    let hart_id = hw_cpu_id.0 as usize;
    let hart_mask_base = hart_id & !XLEN_MASK;
    let hart_mask = 1 << (hart_id & XLEN_MASK);
    sbi_rt::HartMask::from_mask_base(hart_mask, hart_mask_base)
}

fn first_word_hart_mask(hw_cpu_ids: &[HwCpuId]) -> Option<sbi_rt::HartMask> {
    let mut hart_mask = 0usize;
    for hw_cpu_id in hw_cpu_ids {
        let hart_id = hw_cpu_id.0 as usize;
        if hart_id >= XLEN {
            return None;
        }
        hart_mask |= 1 << hart_id;
    }
    Some(sbi_rt::HartMask::from_mask_base(hart_mask, 0))
}

// SPDX-License-Identifier: MPL-2.0

//! Hardware register definitions and safe MMIO helpers for the EIC7700X
//! VeriSilicon Hantro VC8000D + VCMD + AXIFE video decoder block (`0x5010_0000`).

use ostd::{io::IoMem, mm::VmIoOnce};

pub(super) const VDEC0_DEFAULT_BASE: usize = 0x5010_0000;
pub(super) const VDEC0_MMIO_SIZE: usize = 0x2000;

// Sub-block offsets inside VDEC0 (from EIC7700X DTB `video-decoder0@50100000`)
pub(super) const VCMD_OFFSET: usize = 0x0000;
pub(super) const VCMD_IOSIZE: usize = 0x006c;
pub(super) const AXIFE_OFFSET: usize = 0x0200;
pub(super) const AXIFE_IOSIZE: usize = 0x0100;
pub(super) const VDEC_OFFSET: usize = 0x0800;
pub(super) const VDEC_IOSIZE: usize = 0x0c00;

// VCMD registers (relative to VCMD_OFFSET)
pub(super) const VCMD_REG_HW_VERSION_ID: usize = 0x00;
pub(super) const VCMD_REG_CONTROL: usize = 0x40;
pub(super) const VCMD_REG_INT_STATUS: usize = 0x44;
pub(super) const VCMD_REG_INT_CTL: usize = 0x48;
pub(super) const VCMD_REG_EXT_INT_GATE: usize = 0x64;
pub(super) const VCMD_EXPECTED_HW_ID_HI: u32 = 0x4342;

// AXIFE registers (relative to AXIFE_OFFSET)
const AXIFE_REG_PASSTHROUGH_28: usize = 0x28;
const AXIFE_REG_PASSTHROUGH_2C: usize = 0x2c;

// VC8000D core registers (relative to VDEC_OFFSET)
const VDEC_REG_ASIC_ID: usize = 0x00;
const VDEC_REG_SYNTH_CFG: usize = 50 * 4;
const VDEC_REG_SYNTH_CFG_2: usize = 54 * 4;
const VDEC_REG_SYNTH_CFG_3: usize = 56 * 4;
const VDEC_REG_HW_BUILD_ID: usize = 309 * 4;

#[derive(Clone, Copy, Debug)]
pub(super) struct VpuHwIdentity {
    pub(super) base_addr: usize,
    pub(super) vcmd_hw_id: u32,
    pub(super) asic_id: u32,
    pub(super) hw_build_id: u32,
    pub(super) synth_cfg: u32,
    pub(super) synth_cfg2: u32,
    pub(super) synth_cfg3: u32,
    pub(super) axife_cfg: u32,
}

impl VpuHwIdentity {
    pub(super) fn vcmd_detected(&self) -> bool {
        (self.vcmd_hw_id >> 16) == VCMD_EXPECTED_HW_ID_HI
    }
}

/// Enables AXIFE pass-through mode (`+0x2c = 0`, `+0x28 = 2`), matching RockOS
/// `hantro_axife.c:AXIFEEnable`.
pub(super) fn enable_axife(vdec_io: &IoMem) -> Result<(), &'static str> {
    vdec_io
        .write_once(AXIFE_OFFSET + AXIFE_REG_PASSTHROUGH_2C, &0u32)
        .map_err(|_| "vpu_axife_write_failed")?;
    vdec_io
        .write_once(AXIFE_OFFSET + AXIFE_REG_PASSTHROUGH_28, &2u32)
        .map_err(|_| "vpu_axife_write_failed")?;
    let _ = vdec_io.read_once::<u32>(AXIFE_OFFSET + AXIFE_REG_PASSTHROUGH_28);
    Ok(())
}

/// Reads the VCMD hardware version, AXIFE config, and VC8000D ASIC/Build/Synth
/// IDs from the live VDEC0 MMIO region.
pub(super) fn read_vpu_identity(
    vdec_io: &IoMem,
    base_addr: usize,
) -> Result<VpuHwIdentity, &'static str> {
    let vcmd_hw_id = vdec_io
        .read_once::<u32>(VCMD_OFFSET + VCMD_REG_HW_VERSION_ID)
        .map_err(|_| "vpu_mmio_read_failed")?;
    let axife_cfg = vdec_io
        .read_once::<u32>(AXIFE_OFFSET)
        .map_err(|_| "vpu_mmio_read_failed")?;
    let asic_id = vdec_io
        .read_once::<u32>(VDEC_OFFSET + VDEC_REG_ASIC_ID)
        .map_err(|_| "vpu_mmio_read_failed")?;
    let hw_build_id = vdec_io
        .read_once::<u32>(VDEC_OFFSET + VDEC_REG_HW_BUILD_ID)
        .map_err(|_| "vpu_mmio_read_failed")?;
    let synth_cfg = vdec_io
        .read_once::<u32>(VDEC_OFFSET + VDEC_REG_SYNTH_CFG)
        .map_err(|_| "vpu_mmio_read_failed")?;
    let synth_cfg2 = vdec_io
        .read_once::<u32>(VDEC_OFFSET + VDEC_REG_SYNTH_CFG_2)
        .map_err(|_| "vpu_mmio_read_failed")?;
    let synth_cfg3 = vdec_io
        .read_once::<u32>(VDEC_OFFSET + VDEC_REG_SYNTH_CFG_3)
        .map_err(|_| "vpu_mmio_read_failed")?;

    Ok(VpuHwIdentity {
        base_addr,
        vcmd_hw_id,
        asic_id,
        hw_build_id,
        synth_cfg,
        synth_cfg2,
        synth_cfg3,
        axife_cfg,
    })
}

/// Clears any pending VCMD interrupt status bits (write-1-to-clear at `+0x44`).
pub(super) fn read_and_clear_vcmd_irq(vdec_io: &IoMem) -> u32 {
    let status = vdec_io
        .read_once::<u32>(VCMD_OFFSET + VCMD_REG_INT_STATUS)
        .unwrap_or(0);
    if status != 0 {
        let _ = vdec_io.write_once(VCMD_OFFSET + VCMD_REG_INT_STATUS, &status);
        let _ = vdec_io.read_once::<u32>(VCMD_OFFSET + VCMD_REG_INT_STATUS);
    }
    status
}

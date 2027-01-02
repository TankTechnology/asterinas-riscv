// SPDX-License-Identifier: MPL-2.0

//! EIC7700 Synopsys DW-HDMI v2.14a (`0x502a_0000`) shared MMIO, DDC EDID
//! reader, and native 2K (`<= 2560x1600`) display modesetting.
//!
//! Coordinates `0x502a_0000..0x502c_0000` ownership between DRM/DC8000 display
//! modesetting and `eic7700_i2s` HDMI audio so both subsystems safely share
//! the same `IoMem` aperture without `EBUSY` conflicts.
//!
//! Hardware programming follows the verified ESWIN EIC7700X Linux 6.6 driver
//! (`es_dw_hdmi.c`, `dw-hdmi.c`, `es_dc.c`, `es_dc_hw.c`, `clk-eic7700.c`)
//! using 100% safe Rust `ostd::io::IoMem` accesses. Any failure during EDID
//! read or PHY PLL lock automatically restores the firmware 1080p registers.

use core::{hint::spin_loop, time::Duration};

use ostd::{
    arch::boot::DEVICE_TREE,
    boot::boot_info,
    io::IoMem,
    mm::{HasPaddr, HasSize, USegment, VmIoOnce},
};
use spin::Once;

use crate::prelude::*;

const HDMI_REG_START: usize = 0x502a_0000;
const HDMI_REG_SIZE: usize = 0x20000;

const SYSCRG_VO_PIXEL_CTRL_ADDR: usize = 0x5182_81b8;
const VPLL_FOUT1_HZ: u64 = 1_188_000_000;
const VO_PIXEL_GATE_BIT: u32 = 1 << 31;
const VO_PIXEL_DIV_SHIFT: u32 = 4;
const VO_PIXEL_DIV_MASK: u32 = 0x3f << VO_PIXEL_DIV_SHIFT;
const VO_PIXEL_MUX_MASK: u32 = 0x1;

// DC8000 registers relative to `DC_REG_START = 0x502c_1400`.
const DC_PRIMARY_ADDRESS: usize = 0x000;
const DC_PRIMARY_STRIDE: usize = 0x008;
const DC_DISPLAY_H: usize = 0x030;
const DC_DISPLAY_H_SYNC: usize = 0x038;
const DC_DISPLAY_V: usize = 0x040;
const DC_DISPLAY_V_SYNC: usize = 0x048;
const DC_DISPLAY_DPI_CONFIG: usize = 0x0b8;
const DC_PRIMARY_CONFIG: usize = 0x118;
const DC_PRIMARY_SIZE: usize = 0x410; // 0x1810 - 0x1400

const DC_SHADOW_FREEZE_BIT: u32 = 1 << 3;
const DC_OUTPUT_ENABLE_BIT: u32 = 1 << 4;
const DC_UNDERFLOW_BIT: u32 = 1 << 5;
const DC_FLIP_IN_PROGRESS_BIT: u32 = 1 << 6;
const DC_PRIMARY_ENABLE_BIT: u32 = 1 << 0;

// Synopsys DW-HDMI v2.14a registers (`reg-io-width = 4` -> byte offset = idx * 4).
const HDMI_DESIGN_ID: usize = 0x0000;
const HDMI_REVISION_ID: usize = 0x0001 * 4;
const HDMI_CONFIG2_ID: usize = 0x0006 * 4;

const HDMI_IH_I2CM_STAT0: usize = 0x0105 * 4;
const HDMI_IH_I2CMPHY_STAT0: usize = 0x0108 * 4;
const HDMI_IH_MUTE_FC_STAT2: usize = 0x0182 * 4;
const HDMI_IH_MUTE_I2CM_STAT0: usize = 0x0185 * 4;

const HDMI_TX_INVID0: usize = 0x0200 * 4;
const HDMI_VP_PR_CD: usize = 0x0801 * 4;
const HDMI_VP_CONF: usize = 0x0804 * 4;

const HDMI_FC_INVIDCONF: usize = 0x1000 * 4;
const HDMI_FC_INHACTV0: usize = 0x1001 * 4;
const HDMI_FC_INHACTV1: usize = 0x1002 * 4;
const HDMI_FC_INHBLANK0: usize = 0x1003 * 4;
const HDMI_FC_INHBLANK1: usize = 0x1004 * 4;
const HDMI_FC_INVACTV0: usize = 0x1005 * 4;
const HDMI_FC_INVACTV1: usize = 0x1006 * 4;
const HDMI_FC_INVBLANK: usize = 0x1007 * 4;
const HDMI_FC_HSYNCINDELAY0: usize = 0x1008 * 4;
const HDMI_FC_HSYNCINDELAY1: usize = 0x1009 * 4;
const HDMI_FC_HSYNCINWIDTH0: usize = 0x100a * 4;
const HDMI_FC_HSYNCINWIDTH1: usize = 0x100b * 4;
const HDMI_FC_VSYNCINDELAY: usize = 0x100c * 4;
const HDMI_FC_VSYNCINWIDTH: usize = 0x100d * 4;
const HDMI_FC_CTRLDUR: usize = 0x1011 * 4;
const HDMI_FC_EXCTRLDUR: usize = 0x1012 * 4;
const HDMI_FC_EXCTRLSPAC: usize = 0x1013 * 4;
const HDMI_FC_CH0PREAM: usize = 0x1014 * 4;
const HDMI_FC_CH1PREAM: usize = 0x1015 * 4;
const HDMI_FC_CH2PREAM: usize = 0x1016 * 4;
const HDMI_FC_AVICONF3: usize = 0x1017 * 4;
const HDMI_FC_AVICONF0: usize = 0x1019 * 4;
const HDMI_FC_AVICONF1: usize = 0x101a * 4;
const HDMI_FC_AVICONF2: usize = 0x101b * 4;
const HDMI_FC_AVIVID: usize = 0x101c * 4;
const HDMI_FC_DATAUTO3: usize = 0x10b7 * 4;
const HDMI_FC_PRCONF: usize = 0x10e0 * 4;
const HDMI_FC_SCRAMBLER_CTRL: usize = 0x10e1 * 4;

const HDMI_PHY_CONF0: usize = 0x3000 * 4;
const HDMI_PHY_TST0: usize = 0x3001 * 4;
const HDMI_PHY_STAT0: usize = 0x3004 * 4;
const HDMI_PHY_I2CM_SLAVE_ADDR: usize = 0x3020 * 4;
const HDMI_PHY_I2CM_ADDRESS_ADDR: usize = 0x3021 * 4;
const HDMI_PHY_I2CM_DATAO_1_ADDR: usize = 0x3022 * 4;
const HDMI_PHY_I2CM_DATAO_0_ADDR: usize = 0x3023 * 4;
const HDMI_PHY_I2CM_OPERATION_ADDR: usize = 0x3026 * 4;
const HDMI_PHY_I2CM_INT_ADDR: usize = 0x3027 * 4;
const HDMI_PHY_I2CM_CTLINT_ADDR: usize = 0x3028 * 4;

const HDMI_AUD_N1: usize = 0x3200 * 4;
const HDMI_AUD_N2: usize = 0x3201 * 4;
const HDMI_AUD_N3: usize = 0x3202 * 4;
const HDMI_AUD_CTS1: usize = 0x3203 * 4;
const HDMI_AUD_CTS2: usize = 0x3204 * 4;
const HDMI_AUD_CTS3: usize = 0x3205 * 4;

const HDMI_MC_CLKDIS: usize = 0x4001 * 4;
const HDMI_MC_SWRSTZ: usize = 0x4002 * 4;
const HDMI_MC_FLOWCTRL: usize = 0x4004 * 4;
const HDMI_MC_PHYRSTZ: usize = 0x4005 * 4;
const HDMI_MC_HEACPHY_RST: usize = 0x4007 * 4;

const HDMI_I2CM_SLAVE: usize = 0x7e00 * 4;
const HDMI_I2CM_ADDRESS: usize = 0x7e01 * 4;
const HDMI_I2CM_DATAI: usize = 0x7e03 * 4;
const HDMI_I2CM_OPERATION: usize = 0x7e04 * 4;
const HDMI_I2CM_INT: usize = 0x7e05 * 4;
const HDMI_I2CM_CTLINT: usize = 0x7e06 * 4;
const HDMI_I2CM_DIV: usize = 0x7e07 * 4;
const HDMI_I2CM_SOFTRSTZ: usize = 0x7e09 * 4;
const HDMI_I2CM_SS_SCL_HCNT_1: usize = 0x7e0b * 4;
const HDMI_I2CM_SS_SCL_HCNT_0: usize = 0x7e0c * 4;
const HDMI_I2CM_SS_SCL_LCNT_1: usize = 0x7e0d * 4;
const HDMI_I2CM_SS_SCL_LCNT_0: usize = 0x7e0e * 4;
const HDMI_I2CM_SDA_HOLD: usize = 0x7e13 * 4;

// DWC HDMI 2.0 / 3D TX PHY internal I2C registers (slave 0x69).
const PHY_3D_CKCALCTRL: u8 = 0x05;
const PHY_3D_CPCE_CTRL: u8 = 0x06;
const PHY_3D_CKSYMTXCTRL: u8 = 0x09;
const PHY_3D_VLEVCTRL: u8 = 0x0e;
const PHY_3D_CURRCTRL: u8 = 0x10;
const PHY_3D_DRVANACTRL: u8 = 0x11;
const PHY_3D_PLLPHBYCTRL: u8 = 0x13;
const PHY_3D_MSM_CTRL: u8 = 0x17;
const PHY_3D_TXTERM: u8 = 0x19;

const PHY_STAT0_TX_LOCK: u32 = 0x01;
const PHY_STAT0_HPD: u32 = 0x02;

const DDC_EDID_SLAVE_ADDR: u32 = 0x50;

/// Verified ESWIN EIC7700X DWC HDMI 2.0 TX PHY 8-bpp MPLL/current/tx tables
/// from `es_dw_hdmi.c`.
struct EswinPhyEntry {
    max_pclk_hz: u64,
    cpce: u16,
    gmp: u16,
    curr: u16,
}

const ESWIN_MPLL_CURR_8BPP: &[EswinPhyEntry] = &[
    EswinPhyEntry {
        max_pclk_hz: 27_000_000,
        cpce: 0x0003,
        gmp: 0x0628,
        curr: 0x0283,
    },
    EswinPhyEntry {
        max_pclk_hz: 54_000_000,
        cpce: 0x0002,
        gmp: 0x0614,
        curr: 0x1183,
    },
    EswinPhyEntry {
        max_pclk_hz: 74_250_000,
        cpce: 0x0002,
        gmp: 0x0214,
        curr: 0x1142,
    },
    EswinPhyEntry {
        max_pclk_hz: 108_000_000,
        cpce: 0x0001,
        gmp: 0x060a,
        curr: 0x20c0,
    },
    EswinPhyEntry {
        max_pclk_hz: 148_500_000,
        cpce: 0x0001,
        gmp: 0x020a,
        curr: 0x2080,
    },
    EswinPhyEntry {
        max_pclk_hz: 235_690_000,
        cpce: 0x0000,
        gmp: 0x0605,
        curr: 0x3040,
    },
    EswinPhyEntry {
        max_pclk_hz: 297_000_000,
        cpce: 0x0000,
        gmp: 0x0205,
        curr: 0x3041,
    },
    EswinPhyEntry {
        max_pclk_hz: 371_370_000,
        cpce: 0x0640,
        gmp: 0x0205,
        curr: 0x3041,
    },
];

struct EswinTxConfig {
    max_pclk_hz: u64,
    sym_ctr: u16,
    term: u16,
    vlev_ctr: u16,
}

const ESWIN_PHY_TX_CFG: &[EswinTxConfig] = &[
    EswinTxConfig {
        max_pclk_hz: 165_000_000,
        sym_ctr: 0x8088,
        term: 0x0007,
        vlev_ctr: 0x0180,
    },
    EswinTxConfig {
        max_pclk_hz: 297_000_000,
        sym_ctr: 0x80c8,
        term: 0x0004,
        vlev_ctr: 0x0180,
    },
    EswinTxConfig {
        max_pclk_hz: 594_000_000,
        sym_ctr: 0x80f3,
        term: 0x0000,
        vlev_ctr: 0x0180,
    },
];

#[derive(Clone, Copy, Debug)]
pub(super) struct HdmiTiming {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) h_total: u32,
    pub(super) h_sync_start: u32,
    pub(super) h_sync_end: u32,
    pub(super) v_total: u32,
    pub(super) v_sync_start: u32,
    pub(super) v_sync_end: u32,
    pub(super) h_sync_pos: bool,
    pub(super) v_sync_pos: bool,
    pub(super) edid_pclk_khz: u32,
    pub(super) actual_pclk_hz: u64,
    pub(super) vo_pixel_div: u32,
    pub(super) vrefresh_hz: u32,
    pub(super) sink_is_hdmi: bool,
}

static SHARED_HDMI_MMIO: Once<Option<Mutex<IoMem>>> = Once::new();

/// Returns the shared Synopsys DW-HDMI (`0x502a_0000`) register aperture if
/// enabled in the device tree. Shared safely between display modesetting and
/// `eic7700_i2s` HDMI audio.
pub(crate) fn shared_hdmi_regs() -> Option<&'static Mutex<IoMem>> {
    SHARED_HDMI_MMIO.call_once(probe_hdmi_mmio).as_ref()
}

fn probe_hdmi_mmio() -> Option<Mutex<IoMem>> {
    let fdt = DEVICE_TREE.get()?;
    let found = fdt.all_nodes().any(|node| {
        if !node.name.starts_with("hdmi@") {
            return false;
        }
        let is_dw_hdmi = node
            .compatible()
            .map(|c| c.all().any(|s| s.contains("dw-hdmi")))
            .unwrap_or(false);
        let enabled = node
            .property("status")
            .and_then(|p| p.as_str())
            .map(|s| s != "disabled")
            .unwrap_or(true);
        is_dw_hdmi && enabled
    });
    if !found {
        return None;
    }
    match IoMem::acquire(HDMI_REG_START..HDMI_REG_START + HDMI_REG_SIZE) {
        Ok(io) => Some(Mutex::new(io)),
        Err(err) => {
            ostd::warn!(
                "eic7700-hdmi: failed to acquire MMIO {:#x}: {:?}",
                HDMI_REG_START,
                err
            );
            None
        }
    }
}

fn delay_us(us: u64) {
    let target = aster_time::read_monotonic_time().saturating_add(Duration::from_micros(us));
    while aster_time::read_monotonic_time() < target {
        spin_loop();
    }
}

fn hdmi_read(hdmi: &IoMem, offset: usize) -> u8 {
    (hdmi.read_once::<u32>(offset).unwrap_or(0) & 0xff) as u8
}

fn hdmi_write(hdmi: &IoMem, offset: usize, val: u8) {
    let _ = hdmi.write_once(offset, &u32::from(val));
}

fn hdmi_mod(hdmi: &IoMem, offset: usize, mask: u8, val: u8) {
    let cur = hdmi_read(hdmi, offset);
    hdmi_write(hdmi, offset, (cur & !mask) | (val & mask));
}

fn edid_modeset_disabled() -> bool {
    boot_info()
        .kernel_cmdline
        .split_whitespace()
        .any(|w| w == "asterinas.dc_edid_mode=0" || w == "asterinas.dc_edid_mode=false")
}

/// Reads up to 256 bytes of EDID (Block 0 + optional CEA-861 Block 1) over
/// DW-HDMI's internal DDC I2C master.
fn read_edid(hdmi: &IoMem) -> Option<([u8; 256], usize)> {
    let phy_stat = hdmi_read(hdmi, HDMI_PHY_STAT0);
    if phy_stat & (PHY_STAT0_HPD as u8) == 0 {
        ostd::info!(
            "ASTERINAS_HDMI_EDID skipped=no_hpd phy_stat={:#x}",
            phy_stat
        );
        return None;
    }

    // Preserve firmware I2C SCL timing dividers if programmed, else use
    // conservative 100 kHz Standard-Mode dividers (safe for 24-50 MHz isfr_clk).
    let prev_hcnt = (u16::from(hdmi_read(hdmi, HDMI_I2CM_SS_SCL_HCNT_1)) << 8)
        | u16::from(hdmi_read(hdmi, HDMI_I2CM_SS_SCL_HCNT_0));
    let prev_lcnt = (u16::from(hdmi_read(hdmi, HDMI_I2CM_SS_SCL_LCNT_1)) << 8)
        | u16::from(hdmi_read(hdmi, HDMI_I2CM_SS_SCL_LCNT_0));

    // Reset and initialize DDC I2C master (standard mode 100 kHz, polling).
    hdmi_write(hdmi, HDMI_I2CM_SOFTRSTZ, 0x00);
    delay_us(50);
    hdmi_write(hdmi, HDMI_I2CM_DIV, 0x00);
    hdmi_write(hdmi, HDMI_I2CM_INT, 0x08); // DONE active high
    hdmi_write(hdmi, HDMI_I2CM_CTLINT, 0x88); // NAC | ARB active high
    hdmi_write(hdmi, HDMI_I2CM_SDA_HOLD, 0x48);
    if prev_hcnt == 0 || prev_lcnt == 0 {
        let div_high: u16 = 236;
        let div_low: u16 = 246;
        hdmi_write(hdmi, HDMI_I2CM_SS_SCL_HCNT_0, (div_high & 0xff) as u8);
        hdmi_write(hdmi, HDMI_I2CM_SS_SCL_HCNT_1, (div_high >> 8) as u8);
        hdmi_write(hdmi, HDMI_I2CM_SS_SCL_LCNT_0, (div_low & 0xff) as u8);
        hdmi_write(hdmi, HDMI_I2CM_SS_SCL_LCNT_1, (div_low >> 8) as u8);
    }

    let saved_mute = hdmi_read(hdmi, HDMI_IH_MUTE_I2CM_STAT0);
    hdmi_write(hdmi, HDMI_IH_I2CM_STAT0, 0x07);
    hdmi_write(hdmi, HDMI_IH_MUTE_I2CM_STAT0, 0x00);
    hdmi_write(hdmi, HDMI_I2CM_SLAVE, DDC_EDID_SLAVE_ADDR as u8);

    let read_byte = |addr: u8| -> Option<u8> {
        hdmi_write(hdmi, HDMI_IH_I2CM_STAT0, 0x03);
        hdmi_write(hdmi, HDMI_I2CM_ADDRESS, addr);
        hdmi_write(hdmi, HDMI_I2CM_OPERATION, 0x01); // READ
        let deadline = aster_time::read_monotonic_time().saturating_add(Duration::from_millis(25));
        loop {
            let stat = hdmi_read(hdmi, HDMI_IH_I2CM_STAT0);
            if stat & 0x03 != 0 {
                hdmi_write(hdmi, HDMI_IH_I2CM_STAT0, stat & 0x03);
                if stat & 0x01 != 0 {
                    return None; // I2C error / NACK
                }
                return Some(hdmi_read(hdmi, HDMI_I2CM_DATAI));
            }
            if aster_time::read_monotonic_time() >= deadline {
                return None;
            }
            spin_loop();
        }
    };

    let mut edid = [0u8; 256];
    let mut ok = true;
    for i in 0..128usize {
        match read_byte(i as u8) {
            Some(b) => edid[i] = b,
            None => {
                ok = false;
                break;
            }
        }
    }

    let mut total_len = 0usize;
    if ok {
        const EDID_HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
        let sum0 = edid[..128].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        if edid[..8] == EDID_HEADER && sum0 == 0 {
            total_len = 128;
            if edid[126] >= 1 {
                let mut ext_ok = true;
                for i in 128..256usize {
                    match read_byte(i as u8) {
                        Some(b) => edid[i] = b,
                        None => {
                            ext_ok = false;
                            break;
                        }
                    }
                }
                if ext_ok {
                    let sum1 = edid[128..256]
                        .iter()
                        .fold(0u8, |acc, &b| acc.wrapping_add(b));
                    if sum1 == 0 {
                        total_len = 256;
                    }
                }
            }
        } else {
            ostd::warn!(
                "ASTERINAS_HDMI_EDID invalid_block0 header={:02x?} sum={:#x}",
                &edid[..8],
                sum0
            );
        }
    }

    hdmi_write(hdmi, HDMI_IH_MUTE_I2CM_STAT0, saved_mute | 0x03);
    if total_len >= 128 {
        Some((edid, total_len))
    } else {
        None
    }
}

fn edid_has_hdmi_vsdb(edid: &[u8], len: usize) -> bool {
    if len < 256 || edid[128] != 0x02 {
        return true; // Default to HDMI mode (matches firmware 0x78)
    }
    let dtd_start = usize::from(edid[130]);
    if dtd_start < 4 || dtd_start > 127 {
        return true;
    }
    let mut pos = 132usize;
    let end = 128 + dtd_start;
    while pos < end {
        let header = edid[pos];
        let tag = (header >> 5) & 0x07;
        let block_len = usize::from(header & 0x1f);
        if pos + 1 + block_len > end {
            break;
        }
        // Vendor-Specific Data Block (tag 3) with HDMI Licensing LLC OUI 00-0C-03.
        if tag == 3
            && block_len >= 3
            && edid[pos + 1] == 0x03
            && edid[pos + 2] == 0x0c
            && edid[pos + 3] == 0x00
        {
            return true;
        }
        pos += 1 + block_len;
    }
    false
}

fn parse_dtd(d: &[u8], sink_is_hdmi: bool) -> Option<HdmiTiming> {
    if d.len() < 18 {
        return None;
    }
    let pixclk_10khz = u16::from_le_bytes([d[0], d[1]]);
    if pixclk_10khz == 0 {
        return None;
    }
    let edid_pclk_khz = u32::from(pixclk_10khz) * 10;
    let width = u32::from(d[2]) | (u32::from(d[4] & 0xf0) << 4);
    let h_blank = u32::from(d[3]) | (u32::from(d[4] & 0x0f) << 8);
    let height = u32::from(d[5]) | (u32::from(d[7] & 0xf0) << 4);
    let v_blank = u32::from(d[6]) | (u32::from(d[7] & 0x0f) << 8);
    let h_fp = u32::from(d[8]) | (u32::from(d[11] & 0xc0) << 2);
    let h_sync = u32::from(d[9]) | (u32::from(d[11] & 0x30) << 4);
    let v_fp = u32::from(d[10] >> 4) | (u32::from(d[11] & 0x0c) << 2);
    let v_sync = u32::from(d[10] & 0x0f) | (u32::from(d[11] & 0x03) << 4);
    let flags = d[17];
    let interlaced = (flags & 0x80) != 0;
    if interlaced || width == 0 || height == 0 || h_blank == 0 || v_blank == 0 {
        return None;
    }
    if h_fp + h_sync > h_blank || v_fp + v_sync > v_blank {
        return None;
    }
    let digital_sep = (flags & 0x18) == 0x18;
    let h_sync_pos = if digital_sep {
        (flags & 0x02) != 0
    } else {
        true
    };
    let v_sync_pos = if digital_sep {
        (flags & 0x04) != 0
    } else {
        true
    };

    let h_total = width + h_blank;
    let v_total = height + v_blank;
    let h_sync_start = width + h_fp;
    let h_sync_end = h_sync_start + h_sync;
    let v_sync_start = height + v_fp;
    let v_sync_end = v_sync_start + v_sync;

    // `es_dc.c` divides fixed `VPLL_FOUT1 = 1188 MHz` by integer `div` in `2..=63`.
    let target_hz = u64::from(edid_pclk_khz) * 1000;
    let div = ((VPLL_FOUT1_HZ + target_hz / 2) / target_hz).clamp(2, 63) as u32;
    let actual_pclk_hz = VPLL_FOUT1_HZ / u64::from(div);

    // If integer division yields a pixel clock >2% above the EDID DTD clock
    // (e.g. 2560x1600@60Hz wants 271.9 MHz while 1188/4 = 297.0 MHz), extend
    // horizontal back-porch (`h_total`) proportionally so both horizontal line
    // frequency and vertical refresh match the panel's native 60.0 Hz spec.
    let mut adj_h_total = h_total;
    if actual_pclk_hz > target_hz.saturating_mul(102) / 100 {
        let scaled = ((u64::from(h_total) * actual_pclk_hz + target_hz / 2) / target_hz) as u32;
        let even_scaled = (scaled + 1) & !1;
        if even_scaled > h_total
            && even_scaled < 0x8000
            && even_scaled.saturating_sub(width) <= 0x1fff
        {
            adj_h_total = even_scaled;
        }
    }

    let frame_pixels = u64::from(adj_h_total) * u64::from(v_total);
    let vrefresh_hz = ((actual_pclk_hz + frame_pixels / 2) / frame_pixels) as u32;

    Some(HdmiTiming {
        width,
        height,
        h_total: adj_h_total,
        h_sync_start,
        h_sync_end,
        v_total,
        v_sync_start,
        v_sync_end,
        h_sync_pos,
        v_sync_pos,
        edid_pclk_khz,
        actual_pclk_hz,
        vo_pixel_div: div,
        vrefresh_hz,
        sink_is_hdmi,
    })
}

fn select_upgrade_mode(
    edid: &[u8; 256],
    len: usize,
    fw_width: u32,
    fw_height: u32,
) -> Option<HdmiTiming> {
    let sink_is_hdmi = edid_has_hdmi_vsdb(edid, len);
    let mut candidates = Vec::new();

    // Block 0 DTDs at offsets 54, 72, 90, 108 (offset 54 is EDID preferred timing).
    for &off in &[54usize, 72, 90, 108] {
        if let Some(m) = parse_dtd(&edid[off..off + 18], sink_is_hdmi) {
            candidates.push(m);
        }
    }
    // CEA-861 Block 1 DTDs.
    if len >= 256 && edid[128] == 0x02 {
        let mut off = 128 + usize::from(edid[130]);
        while off + 18 <= 255 {
            if let Some(m) = parse_dtd(&edid[off..off + 18], sink_is_hdmi) {
                candidates.push(m);
            }
            off += 18;
        }
    }

    for (idx, m) in candidates.iter().enumerate() {
        ostd::info!(
            "ASTERINAS_HDMI_EDID dtd[{}]={}x{}@{}Hz edid_pclk={}kHz actual_pclk={}kHz div={} ht={} vt={} pol={}/{} hdmi={}",
            idx,
            m.width,
            m.height,
            m.vrefresh_hz,
            m.edid_pclk_khz,
            m.actual_pclk_hz / 1000,
            m.vo_pixel_div,
            m.h_total,
            m.v_total,
            if m.h_sync_pos { "+" } else { "-" },
            if m.v_sync_pos { "+" } else { "-" },
            m.sink_is_hdmi,
        );
    }

    let is_safe_2k_upgrade = |m: &HdmiTiming| -> bool {
        let larger_than_fw = m.width > fw_width || m.height > fw_height;
        // Up to 2560x1600 fits 4 full XRGB8888 buffers in the 64 MiB DMA pool
        // and stays <= 300 MHz TMDS (HDMI 1.4b, no SCDC scrambling needed).
        let within_2k = m.width <= 2560 && m.height <= 1600;
        let dc_pitch_aligned = (m.width * 4) % 128 == 0;
        let tmds_ok = m.actual_pclk_hz <= 300_000_000 && m.edid_pclk_khz <= 300_000;
        let refresh_ok = (48..=76).contains(&m.vrefresh_hz);
        let hw_fits = m.h_total < 0x8000 && m.v_total < 0x8000 && (m.v_total - m.height) <= 255;
        larger_than_fw && within_2k && dc_pitch_aligned && tmds_ok && refresh_ok && hw_fits
    };

    // Prefer the monitor's first (native preferred) DTD if it is a safe 2K mode;
    // otherwise pick the highest-pixel-count safe 2K mode (preferring ~60 Hz).
    if let Some(first) = candidates.first().copied()
        && is_safe_2k_upgrade(&first)
    {
        return Some(first);
    }
    candidates
        .into_iter()
        .filter(is_safe_2k_upgrade)
        .max_by_key(|m| {
            (
                m.width * m.height,
                100u32.saturating_sub(m.vrefresh_hz.abs_diff(60)),
            )
        })
}

fn phy_i2c_wait_done(hdmi: &IoMem, timeout_ms: u64) -> bool {
    let deadline =
        aster_time::read_monotonic_time().saturating_add(Duration::from_millis(timeout_ms));
    loop {
        let val = hdmi_read(hdmi, HDMI_IH_I2CMPHY_STAT0);
        if val & 0x03 != 0 {
            hdmi_write(hdmi, HDMI_IH_I2CMPHY_STAT0, val);
            return true;
        }
        if aster_time::read_monotonic_time() >= deadline {
            return false;
        }
        delay_us(50);
    }
}

fn phy_i2c_write(hdmi: &IoMem, data: u16, addr: u8) -> bool {
    hdmi_write(hdmi, HDMI_IH_I2CMPHY_STAT0, 0xff);
    hdmi_write(hdmi, HDMI_PHY_I2CM_ADDRESS_ADDR, addr);
    hdmi_write(hdmi, HDMI_PHY_I2CM_DATAO_1_ADDR, (data >> 8) as u8);
    hdmi_write(hdmi, HDMI_PHY_I2CM_DATAO_0_ADDR, (data & 0xff) as u8);
    hdmi_write(hdmi, HDMI_PHY_I2CM_OPERATION_ADDR, 0x10); // WRITE
    phy_i2c_wait_done(hdmi, 100)
}

fn phy_configure_eswin(hdmi: &IoMem, pclk_hz: u64) -> bool {
    let Some(mpll) = ESWIN_MPLL_CURR_8BPP
        .iter()
        .find(|e| pclk_hz <= e.max_pclk_hz)
    else {
        return false;
    };
    let Some(tx) = ESWIN_PHY_TX_CFG.iter().find(|e| pclk_hz <= e.max_pclk_hz) else {
        return false;
    };

    // HDMI PHY spec says to run the Gen2 PHY initialization sequence twice.
    for _ in 0..2 {
        // SELDATAENPOL = 1, SELDIPIF = 0
        hdmi_mod(hdmi, HDMI_PHY_CONF0, 0x02, 0x02);
        hdmi_mod(hdmi, HDMI_PHY_CONF0, 0x01, 0x00);

        // Power off Gen2 PHY: TXPWRON = 0, wait for TX_PHY_LOCK clear, PDDQ = 1.
        hdmi_mod(hdmi, HDMI_PHY_CONF0, 0x08, 0x00);
        for _ in 0..10 {
            if hdmi_read(hdmi, HDMI_PHY_STAT0) & (PHY_STAT0_TX_LOCK as u8) == 0 {
                break;
            }
            delay_us(1_500);
        }
        hdmi_mod(hdmi, HDMI_PHY_CONF0, 0x10, 0x10);

        // Assert SVSRET = 1 (HDMI 2.0 TX PHY `0xf3` has_svsret = true).
        hdmi_mod(hdmi, HDMI_PHY_CONF0, 0x20, 0x20);

        // Gen2 PHY reset (active high pulse).
        hdmi_write(hdmi, HDMI_MC_PHYRSTZ, 0x01);
        delay_us(10);
        hdmi_write(hdmi, HDMI_MC_PHYRSTZ, 0x00);
        hdmi_write(hdmi, HDMI_MC_HEACPHY_RST, 0x01);

        // Ensure PHY I2C interrupt polarities match dw-hdmi.c and target Gen2 PHY (0x69).
        hdmi_write(hdmi, HDMI_PHY_I2CM_INT_ADDR, 0x08);
        hdmi_write(hdmi, HDMI_PHY_I2CM_CTLINT_ADDR, 0x88);
        hdmi_mod(hdmi, HDMI_PHY_TST0, 0x20, 0x20); // TSTCLR = 1
        hdmi_write(hdmi, HDMI_PHY_I2CM_SLAVE_ADDR, 0x69);
        hdmi_mod(hdmi, HDMI_PHY_TST0, 0x20, 0x00); // TSTCLR = 0

        if !phy_i2c_write(hdmi, mpll.cpce, PHY_3D_CPCE_CTRL)
            || !phy_i2c_write(hdmi, mpll.gmp, PHY_3D_DRVANACTRL)
            || !phy_i2c_write(hdmi, mpll.curr, PHY_3D_CURRCTRL)
            || !phy_i2c_write(hdmi, 0x0000, PHY_3D_PLLPHBYCTRL)
            || !phy_i2c_write(hdmi, 0x0006, PHY_3D_MSM_CTRL) // CKO_SEL_FB_CLK
            || !phy_i2c_write(hdmi, tx.term, PHY_3D_TXTERM)
            || !phy_i2c_write(hdmi, tx.sym_ctr, PHY_3D_CKSYMTXCTRL)
            || !phy_i2c_write(hdmi, tx.vlev_ctr, PHY_3D_VLEVCTRL)
            || !phy_i2c_write(hdmi, 0x8000, PHY_3D_CKCALCTRL)
        // OVERRIDE
        {
            return false;
        }

        // Power on Gen2 PHY: TXPWRON = 1, PDDQ = 0, wait for TX_PHY_LOCK.
        hdmi_mod(hdmi, HDMI_PHY_CONF0, 0x08, 0x08);
        hdmi_mod(hdmi, HDMI_PHY_CONF0, 0x10, 0x00);

        let mut locked = false;
        for _ in 0..20 {
            if hdmi_read(hdmi, HDMI_PHY_STAT0) & (PHY_STAT0_TX_LOCK as u8) != 0 {
                locked = true;
                break;
            }
            delay_us(1_500);
        }
        if !locked {
            return false;
        }
    }
    true
}

fn program_dw_hdmi(hdmi: &IoMem, m: &HdmiTiming) -> bool {
    // Mute Frame Composer overflow interrupts during transition.
    hdmi_write(hdmi, HDMI_IH_MUTE_FC_STAT2, 0x03);

    // Step B.1: Frame Composer (`hdmi_av_composer`).
    let mut inv_val: u8 = 0x10; // DE_POL_HIGH, progressive
    if m.v_sync_pos {
        inv_val |= 0x40;
    }
    if m.h_sync_pos {
        inv_val |= 0x20;
    }
    if m.sink_is_hdmi {
        inv_val |= 0x08;
    }
    hdmi_write(hdmi, HDMI_FC_INVIDCONF, inv_val);
    hdmi_write(hdmi, HDMI_FC_SCRAMBLER_CTRL, 0x00);

    let h_blank = m.h_total - m.width;
    let h_de_hs = m.h_sync_start - m.width;
    let h_sync_len = m.h_sync_end - m.h_sync_start;
    let v_blank = m.v_total - m.height;
    let v_de_vs = m.v_sync_start - m.height;
    let v_sync_len = m.v_sync_end - m.v_sync_start;

    hdmi_write(hdmi, HDMI_FC_INHACTV1, (m.width >> 8) as u8);
    hdmi_write(hdmi, HDMI_FC_INHACTV0, (m.width & 0xff) as u8);
    hdmi_write(hdmi, HDMI_FC_INVACTV1, (m.height >> 8) as u8);
    hdmi_write(hdmi, HDMI_FC_INVACTV0, (m.height & 0xff) as u8);
    hdmi_write(hdmi, HDMI_FC_INHBLANK1, (h_blank >> 8) as u8);
    hdmi_write(hdmi, HDMI_FC_INHBLANK0, (h_blank & 0xff) as u8);
    hdmi_write(hdmi, HDMI_FC_INVBLANK, (v_blank & 0xff) as u8);
    hdmi_write(hdmi, HDMI_FC_HSYNCINDELAY1, (h_de_hs >> 8) as u8);
    hdmi_write(hdmi, HDMI_FC_HSYNCINDELAY0, (h_de_hs & 0xff) as u8);
    hdmi_write(hdmi, HDMI_FC_VSYNCINDELAY, (v_de_vs & 0xff) as u8);
    hdmi_write(hdmi, HDMI_FC_HSYNCINWIDTH1, (h_sync_len >> 8) as u8);
    hdmi_write(hdmi, HDMI_FC_HSYNCINWIDTH0, (h_sync_len & 0xff) as u8);
    hdmi_write(hdmi, HDMI_FC_VSYNCINWIDTH, (v_sync_len & 0xff) as u8);

    // Step B.2: Reconfigure DWC HDMI 2.0 TX PHY for new pixel clock.
    if !phy_configure_eswin(hdmi, m.actual_pclk_hz) {
        return false;
    }

    // Step B.3: Enable video path & pixel/TMDS/audio clocks (RGB888 bypass).
    hdmi_write(hdmi, HDMI_FC_CTRLDUR, 12);
    hdmi_write(hdmi, HDMI_FC_EXCTRLDUR, 32);
    hdmi_write(hdmi, HDMI_FC_EXCTRLSPAC, 1);
    hdmi_write(hdmi, HDMI_FC_CH0PREAM, 0x0b);
    hdmi_write(hdmi, HDMI_FC_CH1PREAM, 0x16);
    hdmi_write(hdmi, HDMI_FC_CH2PREAM, 0x21);

    let clkdis_base: u8 = 0x40 | 0x20 | 0x10 | 0x08 | 0x04; // HDCP|CEC|CSC|AUD|PREP disabled
    hdmi_write(hdmi, HDMI_MC_CLKDIS, clkdis_base | 0x02); // enable PIXEL, keep TMDS off
    hdmi_write(hdmi, HDMI_MC_CLKDIS, clkdis_base); // enable PIXEL + TMDS
    hdmi_write(hdmi, HDMI_MC_FLOWCTRL, 0x00); // CSC bypass (RGB888 -> RGB888)

    // Update HDMI audio clock regenerator (48 kHz, auto-CTS) and re-enable AUDCLK.
    let audio_n: u32 = if m.actual_pclk_hz == 297_000_000 {
        5120
    } else {
        6144
    };
    hdmi_write(hdmi, HDMI_AUD_CTS3, 0x00);
    hdmi_write(hdmi, HDMI_AUD_CTS2, 0x00);
    hdmi_write(hdmi, HDMI_AUD_CTS1, 0x00);
    hdmi_write(hdmi, HDMI_AUD_N3, ((audio_n >> 16) & 0x0f) as u8);
    hdmi_write(hdmi, HDMI_AUD_N2, ((audio_n >> 8) & 0xff) as u8);
    hdmi_write(hdmi, HDMI_AUD_N1, (audio_n & 0xff) as u8);
    hdmi_write(hdmi, HDMI_MC_CLKDIS, clkdis_base & !0x08); // enable AUDCLK

    // Step F: AVI InfoFrame (RGB full-range, 16:9, non-CEA PC mode).
    if m.sink_is_hdmi {
        hdmi_write(hdmi, HDMI_FC_AVICONF0, 0x40); // RGB + active format present
        hdmi_write(hdmi, HDMI_FC_AVICONF1, 0x28); // 16:9 coded, same active aspect
        hdmi_write(hdmi, HDMI_FC_AVICONF2, 0x08); // Full quantization range
        hdmi_write(hdmi, HDMI_FC_AVIVID, 0x00); // Non-CEA mode
        hdmi_write(hdmi, HDMI_FC_PRCONF, 0x10); // Incoming PR=1, output PR=0
        hdmi_write(hdmi, HDMI_FC_AVICONF3, 0x00);
    }

    // Video Packetizer & Input Sample (24-bit RGB888 bypass).
    hdmi_write(hdmi, HDMI_VP_PR_CD, 0x40); // 24-bit color depth (4 << 4), PR=0
    hdmi_mod(hdmi, HDMI_FC_DATAUTO3, 0x04, 0x00); // disable auto GCP
    hdmi_write(hdmi, HDMI_VP_CONF, 0x47); // BYPASS_EN | VID_PACKETIZER | OUTPUT_BYPASS
    hdmi_write(hdmi, HDMI_TX_INVID0, 0x01); // RGB 8-bit video mapping

    // Clear Frame Composer overflow (`dw_hdmi_clear_overflow`).
    hdmi_write(hdmi, HDMI_MC_SWRSTZ, !0x02u8);
    let cur_inv = hdmi_read(hdmi, HDMI_FC_INVIDCONF);
    hdmi_write(hdmi, HDMI_FC_INVIDCONF, cur_inv);
    true
}

fn program_dc8000(dc: &IoMem, m: &HdmiTiming, scanout_paddr: u32, base_cfg: u32) -> bool {
    let clean_cfg = base_cfg & !(DC_SHADOW_FREEZE_BIT | DC_UNDERFLOW_BIT | DC_FLIP_IN_PROGRESS_BIT);
    // Freeze shadow latching and disable output during timing update.
    if dc
        .write_once(
            DC_PRIMARY_CONFIG,
            &((clean_cfg | DC_SHADOW_FREEZE_BIT) & !DC_OUTPUT_ENABLE_BIT),
        )
        .is_err()
    {
        return false;
    }

    let stride = m.width * 4;
    let fb_size = m.width | (m.height << 15);
    let display_h = m.width | (m.h_total << 16);
    let display_h_sync = m.h_sync_start
        | (m.h_sync_end << 15)
        | (if m.h_sync_pos { 0 } else { 1 << 31 })
        | (1 << 30);
    let display_v = m.height | (m.v_total << 16);
    let display_v_sync = m.v_sync_start
        | (m.v_sync_end << 15)
        | (if m.v_sync_pos { 0 } else { 1 << 31 })
        | (1 << 30);

    let ok = dc.write_once(DC_PRIMARY_ADDRESS, &scanout_paddr).is_ok()
        && dc.write_once(DC_PRIMARY_STRIDE, &stride).is_ok()
        && dc.write_once(DC_PRIMARY_SIZE, &fb_size).is_ok()
        && dc.write_once(DC_DISPLAY_DPI_CONFIG, &5u32).is_ok()
        && dc.write_once(DC_DISPLAY_H, &display_h).is_ok()
        && dc.write_once(DC_DISPLAY_H_SYNC, &display_h_sync).is_ok()
        && dc.write_once(DC_DISPLAY_V, &display_v).is_ok()
        && dc.write_once(DC_DISPLAY_V_SYNC, &display_v_sync).is_ok();
    if !ok {
        return false;
    }

    // Re-enable output & primary plane and arm shadow commit.
    let active_cfg = clean_cfg | DC_OUTPUT_ENABLE_BIT | DC_PRIMARY_ENABLE_BIT;
    dc.write_once(DC_PRIMARY_CONFIG, &active_cfg).is_ok()
}

/// Probes the connected HDMI monitor's EDID and, if it advertises a safe
/// native 2K mode (`<= 2560x1600`, `<= 300 MHz` TMDS), switches `VO_PIXEL_CTRL`,
/// DC8000, and DW-HDMI v2.14a atomically to that native mode.
///
/// On any failure (no HPD, EDID error, no 2K mode, or PHY lock timeout),
/// restores all modified hardware registers to the firmware 1080p state and
/// returns `None` so boot continues seamlessly in 1080p.
pub(super) fn try_upgrade_edid_mode(
    dc: &IoMem,
    fw_width: u32,
    fw_height: u32,
    initial_scanout_segment: &USegment,
) -> Option<HdmiTiming> {
    let initial_scanout_paddr = u32::try_from(initial_scanout_segment.paddr()).ok()?;
    if edid_modeset_disabled() {
        ostd::info!("ASTERINAS_HDMI_EDID skipped=disabled_by_cmdline");
        return None;
    }

    let hdmi_lock = shared_hdmi_regs()?;
    let hdmi = hdmi_lock.lock();

    let design = hdmi_read(&hdmi, HDMI_DESIGN_ID);
    let rev = hdmi_read(&hdmi, HDMI_REVISION_ID);
    let cfg2 = hdmi_read(&hdmi, HDMI_CONFIG2_ID);
    if design != 0x21 || rev != 0x4a {
        ostd::info!(
            "ASTERINAS_HDMI_EDID skipped=unexpected_id design={:#x} rev={:#x} cfg2={:#x}",
            design,
            rev,
            cfg2
        );
        return None;
    }

    let (edid, edid_len) = read_edid(&hdmi)?;
    let target = select_upgrade_mode(&edid, edid_len, fw_width, fw_height)?;

    let vo_pixel_io = match IoMem::acquire(SYSCRG_VO_PIXEL_CTRL_ADDR..SYSCRG_VO_PIXEL_CTRL_ADDR + 4)
    {
        Ok(io) => io,
        Err(err) => {
            ostd::warn!("ASTERINAS_HDMI_MODESET skipped=vo_pixel_busy err={:?}", err);
            return None;
        }
    };

    // Snapshot firmware registers for safe rollback.
    let saved_vo_pixel = vo_pixel_io.read_once::<u32>(0).ok()?;
    let saved_dc_addr = dc.read_once::<u32>(DC_PRIMARY_ADDRESS).ok()?;
    let saved_dc_stride = dc.read_once::<u32>(DC_PRIMARY_STRIDE).ok()?;
    let saved_dc_size = dc.read_once::<u32>(DC_PRIMARY_SIZE).ok()?;
    let saved_dc_h = dc.read_once::<u32>(DC_DISPLAY_H).ok()?;
    let saved_dc_hsync = dc.read_once::<u32>(DC_DISPLAY_H_SYNC).ok()?;
    let saved_dc_v = dc.read_once::<u32>(DC_DISPLAY_V).ok()?;
    let saved_dc_vsync = dc.read_once::<u32>(DC_DISPLAY_V_SYNC).ok()?;
    let saved_dc_cfg = dc.read_once::<u32>(DC_PRIMARY_CONFIG).ok()?;

    // Ensure the clean zeroed initial 2K scanout buffer in the DMA pool is
    // flushed to Die-0 DRAM before DC8000 scans from it.
    let frame_bytes = ((target.width as usize) * (target.height as usize) * 4)
        .min(initial_scanout_segment.size());
    for chunk in (0..frame_bytes).step_by(256 * 1024) {
        let _ = ostd::mm::dma::sync_segment_to_device(
            initial_scanout_segment,
            chunk..frame_bytes.min(chunk + 256 * 1024),
        );
    }

    // 1. Update SYSCRG VO_PIXEL_CTRL (parent = VPLL_FOUT1 1188 MHz, div = target.vo_pixel_div).
    let new_vo_pixel = (saved_vo_pixel & !(VO_PIXEL_DIV_MASK | VO_PIXEL_MUX_MASK))
        | VO_PIXEL_GATE_BIT
        | ((target.vo_pixel_div & 0x3f) << VO_PIXEL_DIV_SHIFT);
    let _ = vo_pixel_io.write_once(0, &new_vo_pixel);
    delay_us(1_000);

    // 2. Program DC8000 primary plane & display timing.
    let dc_ok = program_dc8000(dc, &target, initial_scanout_paddr, saved_dc_cfg);

    // 3. Program DW-HDMI Frame Composer, Gen2 PHY, video path, and audio N/CTS.
    let hdmi_ok = dc_ok && program_dw_hdmi(&hdmi, &target);

    if !hdmi_ok {
        ostd::warn!(
            "ASTERINAS_HDMI_MODESET failed target={}x{}@{}Hz — rolling back to firmware {}x{}",
            target.width,
            target.height,
            target.vrefresh_hz,
            fw_width,
            fw_height
        );
        let _ = vo_pixel_io.write_once(0, &saved_vo_pixel);
        delay_us(1_000);
        let _ = dc.write_once(DC_PRIMARY_ADDRESS, &saved_dc_addr);
        let _ = dc.write_once(DC_PRIMARY_STRIDE, &saved_dc_stride);
        let _ = dc.write_once(DC_PRIMARY_SIZE, &saved_dc_size);
        let _ = dc.write_once(DC_DISPLAY_H, &saved_dc_h);
        let _ = dc.write_once(DC_DISPLAY_H_SYNC, &saved_dc_hsync);
        let _ = dc.write_once(DC_DISPLAY_V, &saved_dc_v);
        let _ = dc.write_once(DC_DISPLAY_V_SYNC, &saved_dc_vsync);
        let _ = dc.write_once(DC_PRIMARY_CONFIG, &(saved_dc_cfg & !DC_SHADOW_FREEZE_BIT));
        let fw_div = ((saved_vo_pixel & VO_PIXEL_DIV_MASK) >> VO_PIXEL_DIV_SHIFT).max(2);
        let fw_timing = HdmiTiming {
            width: saved_dc_h & 0xffff,
            height: saved_dc_v & 0xffff,
            h_total: saved_dc_h >> 16,
            h_sync_start: saved_dc_hsync & 0x7fff,
            h_sync_end: (saved_dc_hsync >> 15) & 0x7fff,
            v_total: saved_dc_v >> 16,
            v_sync_start: saved_dc_vsync & 0x7fff,
            v_sync_end: (saved_dc_vsync >> 15) & 0x7fff,
            h_sync_pos: saved_dc_hsync & (1 << 31) == 0,
            v_sync_pos: saved_dc_vsync & (1 << 31) == 0,
            edid_pclk_khz: (VPLL_FOUT1_HZ / u64::from(fw_div) / 1000) as u32,
            actual_pclk_hz: VPLL_FOUT1_HZ / u64::from(fw_div),
            vo_pixel_div: fw_div,
            vrefresh_hz: 60,
            sink_is_hdmi: true,
        };
        let _ = program_dw_hdmi(&hdmi, &fw_timing);
        return None;
    }

    delay_us(20_000);
    let phy_stat = hdmi_read(&hdmi, HDMI_PHY_STAT0);
    let dc_cfg_after = dc.read_once::<u32>(DC_PRIMARY_CONFIG).unwrap_or(0);
    ostd::info!(
        "ASTERINAS_HDMI_MODESET active mode={}x{}@{}Hz pclk={}kHz vo_pixel={:#x}->{:#x} phy_stat={:#x} dc_cfg={:#x} underflow={}",
        target.width,
        target.height,
        target.vrefresh_hz,
        target.actual_pclk_hz / 1000,
        saved_vo_pixel,
        new_vo_pixel,
        phy_stat,
        dc_cfg_after,
        dc_cfg_after & DC_UNDERFLOW_BIT != 0,
    );
    Some(target)
}

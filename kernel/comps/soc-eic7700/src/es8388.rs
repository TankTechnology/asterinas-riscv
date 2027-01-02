// SPDX-License-Identifier: MPL-2.0

//! Everest `ES8388` 3.5mm analog audio codec (`d0_i2c0 @ 0x10`) + EIC7700
//! Synopsys DesignWare `I2S1` (`0x5021_0000`) playback sink.
//!
//! Registers itself as a [`aster_core::device::SecondaryAudioSink`] so card 0
//! drives both HDMI (`i2s0`) and the Milk-V Megrez 3.5mm headphone jack
//! (`es8388` + `i2s1`) seamlessly, controlled independently via ALSA mixer
//! switches (`HDMI Playback Switch` / `Headphone Playback Switch`).

use alloc::sync::Arc;
use core::{fmt, hint::spin_loop};

use aster_core::device::{SecondaryAudioSink, register_secondary_audio_sink};
use aster_i2c::{I2cBus, find_bus};
use ostd::{arch::boot::DEVICE_TREE, io::IoMem, mm::VmIoOnce, sync::Mutex, task::Task};

use crate::{
    dw_i2c::BUS_ID_LSP_I2C0,
    platform::{delay_us, fdt_node_is_okay, platform},
};

const ES8388_ADDR: u16 = 0x10;
const I2S1_DEFAULT_BASE: usize = 0x5021_0000;
const I2S1_MMIO_WINDOW: usize = 0x10000;
const VO_I2S1_DIV_ADDR: usize = 0x5028_2004;
const VO_I2S_DIV_48KHZ: u32 = 3; // `MAX_SAMPLE_RATE_SUPPORT (192k) / 48k - 1 = 3` (`esw-i2s.c`)

// Synopsys DW-APB-I2S registers (`eic7700_i2s.rs` / `esw-i2s.c`)
const I2S_IER: usize = 0x000;
const I2S_ITER: usize = 0x008;
const I2S_CER: usize = 0x00c;
const I2S_CCR: usize = 0x010;
const I2S_TXFFR: usize = 0x018;
const I2S_LTHR0: usize = 0x020;
const I2S_RTHR0: usize = 0x024;
const I2S_TER0: usize = 0x02c;
const I2S_TCR0: usize = 0x034;
const I2S_ISR0: usize = 0x038;
const I2S_IMR0: usize = 0x03c;
const I2S_TFCR0: usize = 0x04c;
const I2S_TFF0: usize = 0x054;
const I2S_COMP_VERSION: usize = 0x1f8;

const I2S_ISR_TXFE: u32 = 1 << 4;
const I2S_IMR_MASK_ALL: u32 = 0x33;
const I2S_TCR_16BIT: u32 = 0x02;
// WSS = 32 sclk cycles per channel (`esw-i2s.c`: CLOCK_CYCLES_32 << 3 = 0x10)
const I2S_CCR_32CYCLE: u32 = 0x10;

const FIFO_WAIT_BUDGET: usize = 32;
const FIFO_BURST_FRAMES: usize = 8;

/// Verified ES8388 48 kHz 16-bit I2S slave -> LOUT1/ROUT1 + LOUT2/ROUT2
/// stereo headphone playback initialization sequence (`es8328.h` / datasheet).
const ES8388_INIT_SEQ: &[(u8, u8)] = &[
    (0x02, 0xf3), // CHIPPOWER: hold digital/DLL down while configuring
    (0x08, 0x00), // MASTERMODE: I2S slave (SoC I2S1 supplies BCLK/LRCK)
    (0x00, 0x16), // CONTROL1: VMIDSEL=500k | ENREF | SAMEFS
    (0x01, 0x40), // CONTROL2: analog on, overcurrent protection on
    (0x03, 0xff), // ADCPOWER: keep ADC off (playback path only)
    (0x04, 0x3c), // DACPOWER: LDAC/RDAC ON (bits 7:6=0), LOUT1/ROUT1/LOUT2/ROUT2 ON
    (0x17, 0x18), // DACCONTROL1: 16-bit standard I2S (wl=3<<3, fmt=0)
    (0x18, 0x02), // DACCONTROL2: MCLK/LRCK ratio = 256 (12.288 MHz / 48 kHz)
    (0x19, 0x00), // DACCONTROL3: unmute DAC, no soft-ramp attenuation
    (0x1a, 0x00), // LDACVOL: 0 dB digital gain
    (0x1b, 0x00), // RDACVOL: 0 dB digital gain
    (0x27, 0x90), // DACCONTROL17: route Left DAC to Left Mixer (0 dB)
    (0x2a, 0x90), // DACCONTROL20: route Right DAC to Right Mixer (0 dB)
    (0x2e, 0x1e), // LOUT1VOL: 0 dB analog output gain
    (0x2f, 0x1e), // ROUT1VOL: 0 dB analog output gain
    (0x30, 0x1e), // LOUT2VOL: 0 dB analog output gain
    (0x31, 0x1e), // ROUT2VOL: 0 dB analog output gain
    (0x02, 0x00), // CHIPPOWER: power up DAC VREF, DLL, STM, digital
];

/// EIC7700 ES8388 + DW-I2S1 3.5mm stereo audio sink.
pub(crate) struct Es8388I2s1Sink {
    i2s: Mutex<IoMem>,
    _bus: Arc<dyn I2cBus>,
}

impl fmt::Debug for Es8388I2s1Sink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Es8388I2s1Sink").finish()
    }
}

/// Probes `es8388 @ d0_i2c0:0x10` + `d0_i2s1 @ 0x5021_0000` and registers the
/// 3.5mm analog audio sink with `aster-core`.
pub(crate) fn probe_and_register() {
    let Some(bus) = find_bus(BUS_ID_LSP_I2C0) else {
        return;
    };
    let Some(tree) = DEVICE_TREE.get() else {
        return;
    };
    let Some(i2s1_node) = tree
        .all_nodes()
        .find(|n| n.name.starts_with("i2s1@") && fdt_node_is_okay(n))
    else {
        return;
    };

    // Probe ES8388 codec presence on `d0_i2c0:0x10` by reading CONTROL1 (reg 0x00).
    let Ok(ctrl1_before) = bus.read_reg_u8(ES8388_ADDR, 0x00) else {
        ostd::warn!("audio: es8388 codec not responding on d0_i2c0:0x10");
        return;
    };

    let _ = platform().enable_vo_i2s_clocks();

    // Program `VO_I2S1_DIV_NUM` for 48 kHz BCLK (div = 3 from 12.288 MHz MCLK).
    if let Ok(div_io) = IoMem::acquire(VO_I2S1_DIV_ADDR..VO_I2S1_DIV_ADDR + 4) {
        let cur = div_io.read_once::<u32>(0).unwrap_or(0);
        let _ = div_io.write_once(0, &((cur & !0x1f) | VO_I2S_DIV_48KHZ));
    }

    for &(reg, val) in ES8388_INIT_SEQ {
        if let Err(err) = bus.write_reg_u8(ES8388_ADDR, reg, val) {
            ostd::warn!(
                "audio: es8388 init write reg={:#x} val={:#x} failed: {:?}",
                reg,
                val,
                err
            );
            return;
        }
        if reg == 0x00 || reg == 0x02 {
            delay_us(500);
        }
    }

    let i2s1_base = i2s1_node
        .reg()
        .and_then(|mut r| r.next())
        .map(|r| r.starting_address as usize)
        .unwrap_or(I2S1_DEFAULT_BASE);
    let Ok(i2s_io) = IoMem::acquire(i2s1_base..i2s1_base + I2S1_MMIO_WINDOW) else {
        ostd::warn!("audio: failed to acquire i2s1 MMIO @ {:#x}", i2s1_base);
        return;
    };
    let ver = i2s_io.read_once::<u32>(I2S_COMP_VERSION).unwrap_or(0);

    let sink = Arc::new(Es8388I2s1Sink {
        i2s: Mutex::new(i2s_io),
        _bus: bus,
    });
    let _ = sink.prepare();
    register_secondary_audio_sink(sink);
    ostd::info!(
        "audio: probed es8388 (d0_i2c0:0x10, ctrl1={:#x}) + i2s1@{:#x} (ver={:#x}) -> 3.5mm jack ready",
        ctrl1_before,
        i2s1_base,
        ver
    );
}

impl SecondaryAudioSink for Es8388I2s1Sink {
    fn name(&self) -> &str {
        "es8388-i2s1"
    }

    fn prepare(&self) -> aster_core::prelude::Result<()> {
        let i2s = self.i2s.lock();
        let _ = i2s.write_once(I2S_IER, &0u32);
        let _ = i2s.write_once(I2S_ITER, &0u32);
        let _ = i2s.write_once(I2S_TER0, &0u32);
        let _ = i2s.write_once(I2S_CER, &0u32);
        let _ = i2s.write_once(I2S_TXFFR, &1u32);
        let _ = i2s.write_once(I2S_TFF0, &1u32);
        let _ = i2s.write_once(I2S_IMR0, &I2S_IMR_MASK_ALL);
        let _ = i2s.write_once(I2S_TCR0, &I2S_TCR_16BIT);
        let _ = i2s.write_once(I2S_CCR, &I2S_CCR_32CYCLE);
        let _ = i2s.write_once(I2S_TFCR0, &8u32);
        Ok(())
    }

    fn start(&self) -> aster_core::prelude::Result<()> {
        let i2s = self.i2s.lock();
        let _ = i2s.write_once(I2S_IER, &1u32);
        let _ = i2s.write_once(I2S_TER0, &1u32);
        let _ = i2s.write_once(I2S_ITER, &1u32);
        let _ = i2s.write_once(I2S_CER, &1u32);
        Ok(())
    }

    fn stop(&self) -> aster_core::prelude::Result<()> {
        let i2s = self.i2s.lock();
        let _ = i2s.write_once(I2S_CER, &0u32);
        let _ = i2s.write_once(I2S_ITER, &0u32);
        let _ = i2s.write_once(I2S_TER0, &0u32);
        let _ = i2s.write_once(I2S_IER, &0u32);
        Ok(())
    }

    fn write_bytes(&self, data: &[u8]) -> aster_core::prelude::Result<usize> {
        let frames = data.len() / 4;
        if frames == 0 {
            return Ok(0);
        }
        let i2s = self.i2s.lock();
        let mut written = 0usize;
        while written < frames {
            for attempt in 0..FIFO_WAIT_BUDGET {
                let isr: u32 = i2s.read_once(I2S_ISR0).unwrap_or(I2S_ISR_TXFE);
                if (isr & I2S_ISR_TXFE) != 0 {
                    break;
                }
                if attempt & 0x3f == 0x3f {
                    Task::yield_now();
                } else {
                    spin_loop();
                }
            }
            let burst = (frames - written).min(FIFO_BURST_FRAMES);
            for _ in 0..burst {
                let off = written * 4;
                let left = u16::from_le_bytes([data[off], data[off + 1]]);
                let right = u16::from_le_bytes([data[off + 2], data[off + 3]]);
                let _ = i2s.write_once(I2S_LTHR0, &u32::from(left));
                let _ = i2s.write_once(I2S_RTHR0, &u32::from(right));
                written += 1;
            }
        }
        Ok(written * 4)
    }
}

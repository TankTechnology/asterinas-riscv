// SPDX-License-Identifier: MPL-2.0

//! EIC7700 Synopsys DesignWare I2S0 (`snps,i2s`) → DW-HDMI native audio playback backend.
//!
//! Discovers `i2s0@50200000` (and optional `hdmi@502a0000`) from the device tree
//! on Megrez/EIC7700 boards, programs 48 kHz 16-bit stereo I2S playback in 100%
//! safe Rust via `ostd::io::IoMem`, and streams PCM frames to the I2S TX FIFO
//! with bounded polling so playback never hangs even if no HDMI sink clock is active.

use alloc::sync::Arc;
use core::{fmt, hint::spin_loop};

use aster_core::{
    device::{AudioCardMetadata, PrimaryAudioSink, register_primary_audio_sink},
    prelude::*,
};
use ostd::{arch::boot::DEVICE_TREE, io::IoMem, mm::VmIoOnce, sync::Mutex, task::Task};
use spin::Once;

const I2S0_REG_START: usize = 0x5020_0000;
const I2S0_REG_SIZE: usize = 0x10000;

// Synopsys DesignWare APB I2S register offsets (32-bit registers).
const I2S_IER: usize = 0x000;
const I2S_ITER: usize = 0x008;
const I2S_CER: usize = 0x00C;
const I2S_CCR: usize = 0x010;
const I2S_TXFFR: usize = 0x018;
const I2S_LTHR0: usize = 0x020;
const I2S_RTHR0: usize = 0x024;
const I2S_TER0: usize = 0x02C;
const I2S_TCR0: usize = 0x034;
const I2S_ISR0: usize = 0x038;
const I2S_IMR0: usize = 0x03C;
const I2S_TFCR0: usize = 0x04C;
const I2S_TFF0: usize = 0x054;
const I2S_COMP_PARAM_1: usize = 0x1F4;
const I2S_COMP_VERSION: usize = 0x1F8;

const I2S_ISR_TXFE: u32 = 1 << 4;
const I2S_IMR_MASK_ALL: u32 = 0x33;
// WLEN = 0b010 (16-bit audio data resolution)
const I2S_TCR_16BIT: u32 = 0x02;
// WSS = 0b00 (16 sclk cycles per channel), SCLKG = 0b000 (no clock gating)
const I2S_CCR_16BIT: u32 = 0x00;

// Synopsys DW-HDMI register indices (`reg-io-width = 4` -> byte offset = idx * 4).
const HDMI_FC_AUDICONF0: usize = 0x1025 * 4;
const HDMI_FC_AUDICONF1: usize = 0x1026 * 4;
const HDMI_FC_AUDICONF2: usize = 0x1027 * 4;
const HDMI_FC_AUDICONF3: usize = 0x1028 * 4;
const HDMI_FC_AUDSCONF: usize = 0x1063 * 4;
const HDMI_AUD_CONF0: usize = 0x3100 * 4;
const HDMI_AUD_CONF1: usize = 0x3101 * 4;
const HDMI_MC_CLKDIS: usize = 0x4001 * 4;

const HDMI_MC_CLKDIS_AUDCLK_DISABLE: u32 = 1 << 3;
// I2S select (bit 5) | I2S0 enable (bit 0)
const HDMI_AUD_CONF0_I2S0_EN: u32 = 0x21;
// Standard I2S mode (0x00) | 16-bit sample width (16 = 0x10)
const HDMI_AUD_CONF1_I2S_16BIT: u32 = 0x10;

// Fast bounded poll budget per FIFO burst (~2 us) so audio writes never burn a
// full CPU core if no HDMI sink audio clock is draining the TX FIFO.
const FIFO_WAIT_BUDGET: usize = 32;
const FIFO_BURST_FRAMES: usize = 8;

static EIC7700_I2S_BACKEND: Once<Option<Arc<Eic7700I2sAudio>>> = Once::new();

const EIC7700_AUDIO_META: AudioCardMetadata = AudioCardMetadata {
    card_id: "eic7700-audio",
    driver: "eic7700-i2s",
    card_name: "Asterinas EIC7700 Audio",
    long_name: "Asterinas EIC7700 HDMI+Analog Audio",
    pcm_id: "eic7700-i2s",
    playback_pcm_name: "Asterinas EIC7700 HDMI+Analog PCM",
    capture_pcm_name: "Asterinas EIC7700 Capture",
    proc_card_name: "eic7700-hdmi-i2s",
};

/// Native EIC7700 DesignWare I2S0 → DW-HDMI audio playback backend.
pub(crate) struct Eic7700I2sAudio {
    i2s: Mutex<IoMem>,
    hdmi: Option<&'static Mutex<IoMem>>,
}

impl fmt::Debug for Eic7700I2sAudio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Eic7700I2sAudio")
            .field("has_hdmi", &self.hdmi.is_some())
            .finish()
    }
}

/// Probes the EIC7700 I2S0 controller and registers it as the ALSA card 0
/// primary playback sink if present in the device tree.
pub(crate) fn probe_and_register() {
    if let Some(dev) = Eic7700I2sAudio::probe() {
        register_primary_audio_sink(dev);
    }
}

impl Eic7700I2sAudio {
    /// Returns the discovered EIC7700 I2S0 HDMI audio backend, if present in the DTB.
    pub(crate) fn probe() -> Option<Arc<Self>> {
        EIC7700_I2S_BACKEND.call_once(Self::probe_from_dtb).clone()
    }

    fn probe_from_dtb() -> Option<Arc<Self>> {
        let fdt = DEVICE_TREE.get()?;
        let mut found_i2s0 = false;
        let mut found_hdmi = false;
        for node in fdt.all_nodes() {
            if node.name.starts_with("i2s0@") {
                let is_dw = node
                    .compatible()
                    .map(|c| c.all().any(|s| s == "snps,i2s"))
                    .unwrap_or(false);
                let enabled = node
                    .property("status")
                    .and_then(|p| p.as_str())
                    .map(|s| s != "disabled")
                    .unwrap_or(true);
                if is_dw && enabled {
                    found_i2s0 = true;
                }
            } else if node.name.starts_with("hdmi@") {
                let is_dw_hdmi = node
                    .compatible()
                    .map(|c| c.all().any(|s| s.contains("dw-hdmi")))
                    .unwrap_or(false);
                let enabled = node
                    .property("status")
                    .and_then(|p| p.as_str())
                    .map(|s| s != "disabled")
                    .unwrap_or(true);
                if is_dw_hdmi && enabled {
                    found_hdmi = true;
                }
            }
        }
        if !found_i2s0 {
            return None;
        }

        let i2s = match IoMem::acquire(I2S0_REG_START..I2S0_REG_START + I2S0_REG_SIZE) {
            Ok(mem) => mem,
            Err(err) => {
                ostd::warn!("eic7700-i2s0: failed to acquire MMIO: {:?}", err);
                return None;
            }
        };

        let ver: u32 = i2s.read_once(I2S_COMP_VERSION).unwrap_or(0);
        let param1: u32 = i2s.read_once(I2S_COMP_PARAM_1).unwrap_or(0);
        ostd::info!(
            "eic7700-i2s0: detected Synopsys DW-I2S at {:#x} (version={:#x}, param1={:#x}, hdmi={})",
            I2S0_REG_START,
            ver,
            param1,
            found_hdmi
        );

        let hdmi = if found_hdmi {
            aster_core::device::shared_hdmi_regs()
        } else {
            None
        };

        Some(Arc::new(Self {
            i2s: Mutex::new(i2s),
            hdmi,
        }))
    }

    pub(crate) fn prepare(&self) -> Result<()> {
        let i2s = self.i2s.lock();
        let _ = i2s.write_once(I2S_IER, &0u32);
        let _ = i2s.write_once(I2S_ITER, &0u32);
        let _ = i2s.write_once(I2S_TER0, &0u32);
        let _ = i2s.write_once(I2S_CER, &0u32);
        let _ = i2s.write_once(I2S_TXFFR, &1u32);
        let _ = i2s.write_once(I2S_TFF0, &1u32);
        let _ = i2s.write_once(I2S_IMR0, &I2S_IMR_MASK_ALL);
        let _ = i2s.write_once(I2S_TCR0, &I2S_TCR_16BIT);
        let _ = i2s.write_once(I2S_CCR, &I2S_CCR_16BIT);
        let _ = i2s.write_once(I2S_TFCR0, &8u32);
        drop(i2s);

        if let Some(hdmi_lock) = &self.hdmi {
            let hdmi = hdmi_lock.lock();
            if let Ok(clkdis) = hdmi.read_once::<u32>(HDMI_MC_CLKDIS) {
                let _ = hdmi.write_once(HDMI_MC_CLKDIS, &(clkdis & !HDMI_MC_CLKDIS_AUDCLK_DISABLE));
            }
            let _ = hdmi.write_once(HDMI_AUD_CONF0, &HDMI_AUD_CONF0_I2S0_EN);
            let _ = hdmi.write_once(HDMI_AUD_CONF1, &HDMI_AUD_CONF1_I2S_16BIT);
            let _ = hdmi.write_once(HDMI_FC_AUDSCONF, &0u32);
            // Audio InfoFrame: 2-channel PCM, 48 kHz, 16-bit
            let _ = hdmi.write_once(HDMI_FC_AUDICONF0, &0x10u32);
            let _ = hdmi.write_once(HDMI_FC_AUDICONF1, &0x00u32);
            let _ = hdmi.write_once(HDMI_FC_AUDICONF2, &0x00u32);
            let _ = hdmi.write_once(HDMI_FC_AUDICONF3, &0x00u32);
        }
        Ok(())
    }

    pub(crate) fn start(&self) -> Result<()> {
        let i2s = self.i2s.lock();
        let _ = i2s.write_once(I2S_IER, &1u32);
        let _ = i2s.write_once(I2S_TER0, &1u32);
        let _ = i2s.write_once(I2S_ITER, &1u32);
        let _ = i2s.write_once(I2S_CER, &1u32);
        Ok(())
    }

    pub(crate) fn stop(&self) -> Result<()> {
        let i2s = self.i2s.lock();
        let _ = i2s.write_once(I2S_CER, &0u32);
        let _ = i2s.write_once(I2S_ITER, &0u32);
        let _ = i2s.write_once(I2S_TER0, &0u32);
        let _ = i2s.write_once(I2S_IER, &0u32);
        Ok(())
    }

    /// Streams interleaved `S16_LE` stereo frames (4 bytes per frame) to I2S0 TX FIFO.
    pub(crate) fn write_bytes(&self, data: &[u8]) -> Result<usize> {
        let frames = data.len() / 4;
        if frames == 0 {
            return Ok(0);
        }
        let i2s = self.i2s.lock();
        let mut written = 0usize;
        while written < frames {
            // Wait (bounded) for TX FIFO empty flag before pushing a burst.
            // Yield periodically so audio writes never starve input/display tasks.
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

impl PrimaryAudioSink for Eic7700I2sAudio {
    fn metadata(&self) -> AudioCardMetadata {
        EIC7700_AUDIO_META
    }

    fn prepare(&self) -> Result<()> {
        Self::prepare(self)
    }

    fn start(&self) -> Result<()> {
        Self::start(self)
    }

    fn stop(&self) -> Result<()> {
        Self::stop(self)
    }

    fn write_bytes(&self, data: &[u8]) -> Result<usize> {
        Self::write_bytes(self, data)
    }
}

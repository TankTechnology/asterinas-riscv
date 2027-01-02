// SPDX-License-Identifier: MPL-2.0

//! ALSA PCM ioctl ABI (playback), transcribed from `sound/asound.h`.
//!
//! The structs below are `#[repr(C)]` `Pod` types whose layout matches the
//! LP64 (riscv64/x86_64) layout of the corresponding `asound.h` structures
//! byte-for-byte. The ioctl commands are defined with
//! [`ioc`](crate::util::ioctl::ioc) using the modern `_IOR`/`_IOW`/`_IOWR`/`_IO`
//! encoding (magic `'A'`), so [`dispatch_ioctl`](crate::util::ioctl::dispatch_ioctl)
//! maps them directly onto the ABI userspace expects.
//!
//! Reference: `include/uapi/sound/asound.h` (SNDRV_PCM_VERSION 2.0.17).

use core::time::Duration;

use crate::prelude::*;

/// The ALSA PCM protocol version we report (`SNDRV_PROTOCOL_VERSION(2, 0, 17)`).
pub(crate) const SNDRV_PCM_VERSION: i32 = 0x20011;

// Stream directions (`SNDRV_PCM_STREAM_*`).
pub(crate) const SNDRV_PCM_STREAM_PLAYBACK: i32 = 0;
pub(crate) const SNDRV_PCM_STREAM_CAPTURE: i32 = 1;

// Device classes (`SNDRV_PCM_CLASS_*` / `SNDRV_PCM_SUBCLASS_*`).
pub(crate) const SNDRV_PCM_CLASS_GENERIC: i32 = 0;
pub(crate) const SNDRV_PCM_SUBCLASS_GENERIC_MIX: i32 = 0;

// Access types (`SNDRV_PCM_ACCESS_*`).
pub(crate) const SNDRV_PCM_ACCESS_MMAP_INTERLEAVED: u32 = 0;
pub(crate) const SNDRV_PCM_ACCESS_RW_INTERLEAVED: u32 = 3;

// Sample formats (`SNDRV_PCM_FORMAT_*`).
pub(crate) const SNDRV_PCM_FORMAT_S16_LE: u32 = 2;
pub(crate) const SNDRV_PCM_FORMAT_S32_LE: u32 = 10;

// Subformat (`SNDRV_PCM_SUBFORMAT_STD`).
pub(crate) const SNDRV_PCM_SUBFORMAT_STD: u32 = 0;

// Hardware info flags (`SNDRV_PCM_INFO_*`).
pub(crate) const SNDRV_PCM_INFO_MMAP: u32 = 0x1;
pub(crate) const SNDRV_PCM_INFO_MMAP_VALID: u32 = 0x2;
pub(crate) const SNDRV_PCM_INFO_INTERLEAVED: u32 = 0x100;
pub(crate) const SNDRV_PCM_INFO_PAUSE: u32 = 0x80000;

// Stream states (`SNDRV_PCM_STATE_*`).
pub(crate) const SNDRV_PCM_STATE_OPEN: i32 = 0;
pub(crate) const SNDRV_PCM_STATE_SETUP: i32 = 1;
pub(crate) const SNDRV_PCM_STATE_PREPARED: i32 = 2;
pub(crate) const SNDRV_PCM_STATE_RUNNING: i32 = 3;

// `snd_pcm_hw_param_t` indices for masks (also the `masks` array index).
pub(crate) const HW_PARAM_ACCESS: usize = 0;
pub(crate) const HW_PARAM_FORMAT: usize = 1;
pub(crate) const HW_PARAM_SUBFORMAT: usize = 2;
// Array indices into `snd_pcm_hw_params.intervals`. The `intervals` array is
// indexed by `hw_param - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL`, so these are the
// `snd_pcm_hw_param_t` values shifted down by `SAMPLE_BITS` (8).
pub(crate) const HW_PARAM_SAMPLE_BITS: usize = 0;
pub(crate) const HW_PARAM_FRAME_BITS: usize = 1;
pub(crate) const HW_PARAM_CHANNELS: usize = 2;
pub(crate) const HW_PARAM_RATE: usize = 3;
pub(crate) const HW_PARAM_PERIOD_SIZE: usize = 5;
pub(crate) const HW_PARAM_PERIOD_BYTES: usize = 6;
pub(crate) const HW_PARAM_PERIODS: usize = 7;
pub(crate) const HW_PARAM_BUFFER_SIZE: usize = 9;
pub(crate) const HW_PARAM_BUFFER_BYTES: usize = 10;

/// The single hardware configuration we support (mirrors the virtio-sound
/// driver's hardcoded `SET_PARAMS`).
pub(crate) const DEV_CHANNELS: u32 = 2;
pub(crate) const DEV_RATE: u32 = 48_000;
pub(crate) const DEV_FORMAT: u32 = SNDRV_PCM_FORMAT_S16_LE;
pub(crate) const DEV_BUFFER_BYTES: u32 = 8192;
pub(crate) const DEV_PERIOD_BYTES: u32 = 2048;
/// Bytes per frame (2 channels × 2 bytes/sample for S16).
pub(crate) const DEV_FRAME_BYTES: u32 = 4;
pub(crate) const DEV_BUFFER_FRAMES: u32 = DEV_BUFFER_BYTES / DEV_FRAME_BYTES;

/// `struct timespec` (LP64: two `long`s).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct SndTimespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

/// `struct snd_interval` — `{ unsigned int min, max; unsigned int openmin:1,
/// openmax:1, integer:1, empty:1; }` (12 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct SndInterval {
    pub min: u32,
    pub max: u32,
    /// Packed `openmin`/`openmax`/`integer`/`empty` bitfield (bit 2 = integer).
    pub flags: u32,
}

impl SndInterval {
    /// A single closed integer value `v`.
    pub(crate) fn single(v: u32) -> Self {
        Self {
            min: v,
            max: v,
            flags: 0x4, // integer = 1
        }
    }
}

/// `struct snd_mask` — `__u32 bits[8]` (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct SndMask(pub [u32; 8]);

impl SndMask {
    pub(crate) fn single(bit: u32) -> Self {
        let mut m = Self([0; 8]);
        m.0[(bit / 32) as usize] |= 1 << (bit % 32);
        m
    }
}

/// `struct snd_pcm_info` (288 bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndPcmInfo {
    pub device: u32,
    pub subdevice: u32,
    pub stream: i32,
    pub card: i32,
    pub id: [u8; 64],
    pub name: [u8; 80],
    pub subname: [u8; 32],
    pub dev_class: i32,
    pub dev_subclass: i32,
    pub subdevices_count: u32,
    pub subdevices_avail: u32,
    pub sync: [u8; 16],
    pub reserved: [u8; 64],
}

/// `struct snd_pcm_hw_params` (608 bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndPcmHwParams {
    pub flags: u32,
    pub masks: [SndMask; 3],
    pub mres: [SndMask; 5],
    pub intervals: [SndInterval; 12],
    pub ires: [SndInterval; 9],
    pub rmask: u32,
    pub cmask: u32,
    pub info: u32,
    pub msbits: u32,
    pub rate_num: u32,
    pub rate_den: u32,
    pub fifo_size: u64,
    pub reserved: [u8; 64],
}

/// `struct snd_pcm_sw_params` (136 bytes on LP64).
#[padding_struct]
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndPcmSwParams {
    pub tstamp_mode: i32,
    pub period_step: u32,
    pub sleep_min: u32,
    pub avail_min: u64,
    pub xfer_align: u64,
    pub start_threshold: u64,
    pub stop_threshold: u64,
    pub silence_threshold: u64,
    pub silence_size: u64,
    pub boundary: u64,
    pub proto: u32,
    pub tstamp_type: u32,
    pub reserved: [u8; 56],
}

/// `struct snd_pcm_status` (152 bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndPcmStatus {
    pub state: i32,
    pub pad1: u32,
    pub trigger_tstamp: SndTimespec,
    pub tstamp: SndTimespec,
    pub appl_ptr: u64,
    pub hw_ptr: u64,
    pub delay: i64,
    pub avail: u64,
    pub avail_max: u64,
    pub overrange: u64,
    pub suspended_state: i32,
    pub audio_tstamp_data: u32,
    pub audio_tstamp: SndTimespec,
    pub driver_tstamp: SndTimespec,
    pub audio_tstamp_accuracy: u32,
    pub reserved: [u8; 20],
}

/// `struct snd_pcm_channel_info` (24 bytes on LP64).
#[padding_struct]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct SndPcmChannelInfo {
    pub channel: u32,
    pub offset: u64,
    pub first: u32,
    pub step: u32,
}

/// `struct snd_xferi` — the `SNDRV_PCM_IOCTL_WRITEI_FRAMES` argument (24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndXferi {
    pub result: i64,
    pub buf: u64,
    pub frames: u64,
}

/// `struct snd_pcm_mmap_status64` (56 bytes on LP64) — the status half of the
/// `SNDRV_PCM_IOCTL_SYNC_PTR` argument (also the mmap'd status page).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndPcmMmapStatus {
    pub state: i32,
    pub pad1: u32,
    pub hw_ptr: u64,
    pub tstamp: SndTimespec,
    pub suspended_state: i32,
    pub pad3: u32,
    pub audio_tstamp: SndTimespec,
}

/// `struct snd_pcm_mmap_control64` (16 bytes on LP64) — the control half of the
/// `SNDRV_PCM_IOCTL_SYNC_PTR` argument.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndPcmMmapControl {
    pub appl_ptr: u64,
    pub avail_min: u64,
}

/// `struct snd_pcm_sync_ptr64` (136 bytes on LP64) — the
/// `SNDRV_PCM_IOCTL_SYNC_PTR` argument: `flags` plus a 64-byte status union and
/// a 64-byte control union. `libasound` issues this even on the writei path to
/// push its `appl_ptr` and pull back `state`/`hw_ptr`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndPcmSyncPtr {
    pub flags: u32,
    pub pad1: u32,
    pub status: SndPcmMmapStatus,
    pub status_pad: [u8; 8],
    pub control: SndPcmMmapControl,
    pub control_pad: [u8; 48],
}

pub(crate) mod ioctl_defs {
    use super::{
        SndPcmChannelInfo, SndPcmHwParams, SndPcmInfo, SndPcmStatus, SndPcmSwParams, SndPcmSyncPtr,
        SndXferi,
    };
    use crate::{
        ioc,
        util::ioctl::{InData, InOutData, NoData, OutData},
    };

    // Reference: <https://elixir.bootlin.com/linux/v6.17/source/include/uapi/sound/asound.h#L666-L695>
    pub(crate) type Pversion = ioc!(SNDRV_PCM_IOCTL_PVERSION, b'A', 0x00, OutData<i32>);
    pub(crate) type Info = ioc!(SNDRV_PCM_IOCTL_INFO, b'A', 0x01, OutData<SndPcmInfo>);
    pub(crate) type Tstamp = ioc!(SNDRV_PCM_IOCTL_TSTAMP, b'A', 0x02, InData<i32>);
    pub(crate) type Ttstamp = ioc!(SNDRV_PCM_IOCTL_TTSTAMP, b'A', 0x03, InData<i32>);
    pub(crate) type UserPversion = ioc!(SNDRV_PCM_IOCTL_USER_PVERSION, b'A', 0x04, InData<i32>);
    pub(crate) type HwRefine = ioc!(SNDRV_PCM_IOCTL_HW_REFINE, b'A', 0x10, InOutData<SndPcmHwParams>);
    pub(crate) type HwParams = ioc!(SNDRV_PCM_IOCTL_HW_PARAMS, b'A', 0x11, InOutData<SndPcmHwParams>);
    pub(crate) type HwFree = ioc!(SNDRV_PCM_IOCTL_HW_FREE, b'A', 0x12, NoData);
    pub(crate) type SwParams = ioc!(SNDRV_PCM_IOCTL_SW_PARAMS, b'A', 0x13, InOutData<SndPcmSwParams>);
    pub(crate) type Status = ioc!(SNDRV_PCM_IOCTL_STATUS, b'A', 0x20, OutData<SndPcmStatus>);
    pub(crate) type Delay = ioc!(SNDRV_PCM_IOCTL_DELAY, b'A', 0x21, OutData<i64>);
    pub(crate) type Hwsync = ioc!(SNDRV_PCM_IOCTL_HWSYNC, b'A', 0x22, NoData);
    pub(crate) type SyncPtr = ioc!(SNDRV_PCM_IOCTL_SYNC_PTR, b'A', 0x23, InOutData<SndPcmSyncPtr>);
    pub(crate) type StatusExt = ioc!(SNDRV_PCM_IOCTL_STATUS_EXT, b'A', 0x24, InOutData<SndPcmStatus>);
    pub(crate) type ChannelInfo = ioc!(SNDRV_PCM_IOCTL_CHANNEL_INFO, b'A', 0x32, OutData<SndPcmChannelInfo>);
    pub(crate) type Prepare = ioc!(SNDRV_PCM_IOCTL_PREPARE, b'A', 0x40, NoData);
    pub(crate) type Reset = ioc!(SNDRV_PCM_IOCTL_RESET, b'A', 0x41, NoData);
    pub(crate) type Start = ioc!(SNDRV_PCM_IOCTL_START, b'A', 0x42, NoData);
    pub(crate) type Drop = ioc!(SNDRV_PCM_IOCTL_DROP, b'A', 0x43, NoData);
    pub(crate) type Drain = ioc!(SNDRV_PCM_IOCTL_DRAIN, b'A', 0x44, NoData);
    pub(crate) type Pause = ioc!(SNDRV_PCM_IOCTL_PAUSE, b'A', 0x45, InData<i32>);
    pub(crate) type Rewind = ioc!(SNDRV_PCM_IOCTL_REWIND, b'A', 0x46, InData<u64>);
    pub(crate) type Resume = ioc!(SNDRV_PCM_IOCTL_RESUME, b'A', 0x47, NoData);
    pub(crate) type Xrun = ioc!(SNDRV_PCM_IOCTL_XRUN, b'A', 0x48, NoData);
    pub(crate) type Forward = ioc!(SNDRV_PCM_IOCTL_FORWARD, b'A', 0x49, InData<u64>);
    pub(crate) type WriteiFrames = ioc!(SNDRV_PCM_IOCTL_WRITEI_FRAMES, b'A', 0x50, InData<SndXferi>);
    pub(crate) type ReadiFrames = ioc!(SNDRV_PCM_IOCTL_READI_FRAMES, b'A', 0x51, OutData<SndXferi>);
}

/// Negotiated hardware parameters for the PCM stream.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PcmParams {
    pub format: u32,
    pub channels: u32,
    pub buffer_frames: u32,
}

impl PcmParams {
    pub(crate) fn sample_bytes(&self) -> usize {
        if self.format == SNDRV_PCM_FORMAT_S32_LE {
            4
        } else {
            2
        }
    }

    pub(crate) fn frame_bytes(&self) -> usize {
        self.channels as usize * self.sample_bytes()
    }
}

/// Converts user PCM bytes (S16_LE or S32_LE, mono or stereo) into native
/// hardware stereo S16_LE frames.
/// Converts interleaved PCM samples (`S16_LE` or `S32_LE`, mono or stereo)
/// into native `S16_LE` stereo frames, reusing `src` without allocating when
/// the input is already `S16_LE` stereo.
pub(crate) fn convert_to_s16le_stereo(src: Vec<u8>, format: u32, channels: u32) -> Vec<u8> {
    if format == SNDRV_PCM_FORMAT_S16_LE && channels == 2 {
        return src;
    }
    let sample_bytes = if format == SNDRV_PCM_FORMAT_S32_LE {
        4
    } else {
        2
    };
    let frame_bytes = sample_bytes * (channels as usize).max(1);
    let frames = src.len() / frame_bytes;
    let mut out = Vec::with_capacity(frames * 4);
    for f in 0..frames {
        let base = f * frame_bytes;
        let read_s16 = |off: usize| -> i16 {
            if format == SNDRV_PCM_FORMAT_S32_LE {
                let s32 = i32::from_le_bytes([src[off], src[off + 1], src[off + 2], src[off + 3]]);
                (s32 >> 16) as i16
            } else {
                i16::from_le_bytes([src[off], src[off + 1]])
            }
        };
        let l = read_s16(base);
        let r = if channels >= 2 {
            read_s16(base + sample_bytes)
        } else {
            l
        };
        out.extend_from_slice(&l.to_le_bytes());
        out.extend_from_slice(&r.to_le_bytes());
    }
    out
}

/// Per-open ALSA PCM stream state (mirrors the `SNDRV_PCM_STATE_*` machine).
#[derive(Debug)]
pub(crate) struct PcmStream {
    state: i32,
    params: Option<PcmParams>,
    hw_ptr: u64,
    appl_ptr: u64,
    drained_ptr: u64,
    start_time: Option<Duration>,
    hw_ptr_at_start: u64,
    started: bool,
}

impl PcmStream {
    pub(crate) fn new() -> Self {
        Self {
            state: SNDRV_PCM_STATE_OPEN,
            params: None,
            hw_ptr: 0,
            appl_ptr: 0,
            drained_ptr: 0,
            start_time: None,
            hw_ptr_at_start: 0,
            started: false,
        }
    }

    pub(crate) fn appl_ptr(&self) -> u64 {
        self.appl_ptr
    }

    pub(crate) fn set_appl_ptr(&mut self, ptr: u64) {
        self.appl_ptr = ptr;
    }

    pub(crate) fn drained_ptr(&self) -> u64 {
        self.drained_ptr
    }

    pub(crate) fn advance_drained(&mut self, frames: u64) {
        self.drained_ptr = self.drained_ptr.wrapping_add(frames);
    }

    pub(crate) fn on_writei_frames(&mut self, frames: u64) {
        self.appl_ptr = self.appl_ptr.wrapping_add(frames);
        self.drained_ptr = self.drained_ptr.wrapping_add(frames);
        self.update_hw_ptr_from_clock();
    }

    /// Advances `hw_ptr` according to elapsed wall-clock time at `DEV_RATE` (48 kHz),
    /// keeping at least 1 frame queued while the application is actively feeding so
    /// `libasound` sees realistic buffer delay and never hits spurious `XRUN` (`EPIPE`).
    pub(crate) fn update_hw_ptr_from_clock(&mut self) {
        if !self.started {
            return;
        }
        let Some(start) = self.start_time else {
            return;
        };
        let elapsed_ns = aster_time::read_monotonic_time()
            .saturating_sub(start)
            .as_nanos();
        let elapsed_frames = (elapsed_ns.saturating_mul(DEV_RATE as u128) / 1_000_000_000) as u64;
        let clock_hw = self.hw_ptr_at_start.saturating_add(elapsed_frames);
        let max_hw = self.appl_ptr.saturating_sub(1);
        if clock_hw > self.hw_ptr {
            self.hw_ptr = clock_hw.min(max_hw).max(self.hw_ptr);
        }
    }

    pub(crate) fn delay_frames(&self) -> i64 {
        self.appl_ptr.saturating_sub(self.hw_ptr) as i64
    }

    pub(crate) fn params(&self) -> Option<PcmParams> {
        self.params
    }

    /// Builds the `SNDRV_PCM_IOCTL_INFO` reply for playback or capture.
    pub(crate) fn build_info_for_stream(
        &self,
        stream: i32,
        meta: &crate::device::AudioCardMetadata,
    ) -> SndPcmInfo {
        let mut info = SndPcmInfo::new_zeroed();
        info.device = 0;
        info.subdevice = 0;
        info.stream = stream;
        info.card = 0;
        info.dev_class = SNDRV_PCM_CLASS_GENERIC;
        info.dev_subclass = SNDRV_PCM_SUBCLASS_GENERIC_MIX;
        info.subdevices_count = if stream == SNDRV_PCM_STREAM_PLAYBACK {
            8
        } else {
            1
        };
        info.subdevices_avail = info.subdevices_count;
        let id = meta.pcm_id.as_bytes();
        let id_len = id.len().min(info.id.len().saturating_sub(1));
        info.id[..id_len].copy_from_slice(&id[..id_len]);
        let (name_str, subname): (&str, &[u8]) = if stream == SNDRV_PCM_STREAM_CAPTURE {
            (meta.capture_pcm_name, b"pcmC0D0c")
        } else {
            (meta.playback_pcm_name, b"pcmC0D0p")
        };
        let name = name_str.as_bytes();
        let name_len = name.len().min(info.name.len().saturating_sub(1));
        info.name[..name_len].copy_from_slice(&name[..name_len]);
        info.subname[..subname.len()].copy_from_slice(subname);
        info
    }

    /// Builds the `SNDRV_PCM_IOCTL_INFO` reply.
    pub(crate) fn build_info(&self, meta: &crate::device::AudioCardMetadata) -> SndPcmInfo {
        self.build_info_for_stream(SNDRV_PCM_STREAM_PLAYBACK, meta)
    }

    pub(crate) fn hw_ptr(&self) -> u64 {
        self.hw_ptr
    }

    /// Refines a `HW_REFINE` request, intersecting the caller's masks/intervals
    /// with hardware capabilities while preserving multiple supported choices
    /// (such as both `RW_INTERLEAVED` and `MMAP_INTERLEAVED`, which ALSA `dmix`
    /// queries during refine).
    pub(crate) fn refine_hw_params(&self, p: &SndPcmHwParams) -> Result<SndPcmHwParams> {
        let mask_has =
            |m: &SndMask, bit: u32| -> bool { (m.0[(bit / 32) as usize] & (1 << (bit % 32))) != 0 };

        let mut access_mask = SndMask::default();
        if mask_has(&p.masks[HW_PARAM_ACCESS], SNDRV_PCM_ACCESS_MMAP_INTERLEAVED) {
            access_mask.0[0] |= 1 << SNDRV_PCM_ACCESS_MMAP_INTERLEAVED;
        }
        if mask_has(&p.masks[HW_PARAM_ACCESS], SNDRV_PCM_ACCESS_RW_INTERLEAVED) {
            access_mask.0[0] |= 1 << SNDRV_PCM_ACCESS_RW_INTERLEAVED;
        }
        if access_mask.0.iter().all(|&w| w == 0) {
            return Err(Error::new(Errno::EINVAL));
        }

        let mut format_mask = SndMask::default();
        if mask_has(&p.masks[HW_PARAM_FORMAT], SNDRV_PCM_FORMAT_S16_LE) {
            format_mask.0[0] |= 1 << SNDRV_PCM_FORMAT_S16_LE;
        }
        if mask_has(&p.masks[HW_PARAM_FORMAT], SNDRV_PCM_FORMAT_S32_LE) {
            format_mask.0[0] |= 1 << SNDRV_PCM_FORMAT_S32_LE;
        }
        if format_mask.0.iter().all(|&w| w == 0) {
            return Err(Error::new(Errno::EINVAL));
        }

        let ch_range = p.intervals[HW_PARAM_CHANNELS];
        let min_ch = ch_range.min.max(1);
        let max_ch = ch_range.max.min(2);
        if min_ch > max_ch {
            return Err(Error::new(Errno::EINVAL));
        }
        let channels = if max_ch >= 2 { 2 } else { 1 };
        let sample_bits = if mask_has(&format_mask, SNDRV_PCM_FORMAT_S16_LE) {
            16
        } else {
            32
        };
        let frame_bits = sample_bits * channels;
        let frame_bytes = frame_bits / 8;
        let buffer_frames = DEV_BUFFER_BYTES / frame_bytes;
        let period_frames = DEV_PERIOD_BYTES / frame_bytes;

        let mut out = *p;
        out.masks[HW_PARAM_ACCESS] = access_mask;
        out.masks[HW_PARAM_FORMAT] = format_mask;
        out.masks[HW_PARAM_SUBFORMAT] = SndMask::single(SNDRV_PCM_SUBFORMAT_STD);
        out.intervals[HW_PARAM_SAMPLE_BITS] = SndInterval::single(sample_bits);
        out.intervals[HW_PARAM_FRAME_BITS] = SndInterval::single(frame_bits);
        out.intervals[HW_PARAM_CHANNELS] = SndInterval {
            min: min_ch,
            max: max_ch,
            flags: 1 << 4, // INTEGER
        };
        out.intervals[HW_PARAM_RATE] = SndInterval::single(DEV_RATE);
        out.intervals[HW_PARAM_PERIOD_SIZE] = SndInterval::single(period_frames);
        out.intervals[HW_PARAM_PERIOD_BYTES] = SndInterval::single(DEV_PERIOD_BYTES);
        out.intervals[HW_PARAM_PERIODS] = SndInterval::single(DEV_BUFFER_BYTES / DEV_PERIOD_BYTES);
        out.intervals[HW_PARAM_BUFFER_SIZE] = SndInterval::single(buffer_frames);
        out.intervals[HW_PARAM_BUFFER_BYTES] = SndInterval::single(DEV_BUFFER_BYTES);
        out.info = SNDRV_PCM_INFO_MMAP
            | SNDRV_PCM_INFO_MMAP_VALID
            | SNDRV_PCM_INFO_INTERLEAVED
            | SNDRV_PCM_INFO_PAUSE;
        out.msbits = sample_bits;
        out.rate_num = DEV_RATE;
        out.rate_den = 1;
        out.fifo_size = 0;
        out.cmask = u32::MAX;
        out.rmask = 0;
        Ok(out)
    }

    /// Applies (and constrains) a `HW_PARAMS` request, returning the
    /// constrained copy to hand back to userspace.
    ///
    /// Accepts `RW_INTERLEAVED` or `MMAP_INTERLEAVED`, `S16_LE` or `S32_LE`,
    /// and 1 or 2 channels (software-converted to hardware stereo S16_LE).
    pub(crate) fn apply_hw_params(&mut self, p: &SndPcmHwParams) -> Result<SndPcmHwParams> {
        let mask_has =
            |m: &SndMask, bit: u32| -> bool { (m.0[(bit / 32) as usize] & (1 << (bit % 32))) != 0 };
        let access = if mask_has(&p.masks[HW_PARAM_ACCESS], SNDRV_PCM_ACCESS_RW_INTERLEAVED) {
            SNDRV_PCM_ACCESS_RW_INTERLEAVED
        } else if mask_has(&p.masks[HW_PARAM_ACCESS], SNDRV_PCM_ACCESS_MMAP_INTERLEAVED) {
            SNDRV_PCM_ACCESS_MMAP_INTERLEAVED
        } else {
            return Err(Error::new(Errno::EINVAL));
        };
        let format = if mask_has(&p.masks[HW_PARAM_FORMAT], SNDRV_PCM_FORMAT_S16_LE) {
            SNDRV_PCM_FORMAT_S16_LE
        } else if mask_has(&p.masks[HW_PARAM_FORMAT], SNDRV_PCM_FORMAT_S32_LE) {
            SNDRV_PCM_FORMAT_S32_LE
        } else {
            return Err(Error::new(Errno::EINVAL));
        };
        let ch_range = p.intervals[HW_PARAM_CHANNELS];
        let channels = if ch_range.min <= 2 && ch_range.max >= 2 {
            2
        } else if ch_range.min <= 1 && ch_range.max >= 1 {
            1
        } else {
            return Err(Error::new(Errno::EINVAL));
        };
        let sample_bits = if format == SNDRV_PCM_FORMAT_S32_LE {
            32
        } else {
            16
        };
        let frame_bits = sample_bits * channels;
        let frame_bytes = frame_bits / 8;
        let buffer_frames = DEV_BUFFER_BYTES / frame_bytes;
        let period_frames = DEV_PERIOD_BYTES / frame_bytes;

        let mut out = *p;
        out.masks[HW_PARAM_ACCESS] = SndMask::single(access);
        out.masks[HW_PARAM_FORMAT] = SndMask::single(format);
        out.masks[HW_PARAM_SUBFORMAT] = SndMask::single(SNDRV_PCM_SUBFORMAT_STD);
        out.intervals[HW_PARAM_SAMPLE_BITS] = SndInterval::single(sample_bits);
        out.intervals[HW_PARAM_FRAME_BITS] = SndInterval::single(frame_bits);
        out.intervals[HW_PARAM_CHANNELS] = SndInterval::single(channels);
        out.intervals[HW_PARAM_RATE] = SndInterval::single(DEV_RATE);
        out.intervals[HW_PARAM_PERIOD_SIZE] = SndInterval::single(period_frames);
        out.intervals[HW_PARAM_PERIOD_BYTES] = SndInterval::single(DEV_PERIOD_BYTES);
        out.intervals[HW_PARAM_PERIODS] = SndInterval::single(DEV_BUFFER_BYTES / DEV_PERIOD_BYTES);
        out.intervals[HW_PARAM_BUFFER_SIZE] = SndInterval::single(buffer_frames);
        out.intervals[HW_PARAM_BUFFER_BYTES] = SndInterval::single(DEV_BUFFER_BYTES);
        out.info = SNDRV_PCM_INFO_MMAP
            | SNDRV_PCM_INFO_MMAP_VALID
            | SNDRV_PCM_INFO_INTERLEAVED
            | SNDRV_PCM_INFO_PAUSE;
        out.msbits = sample_bits;
        out.rate_num = DEV_RATE;
        out.rate_den = 1;
        out.fifo_size = 0;
        out.cmask = u32::MAX;
        out.rmask = 0;

        for (mask, required) in p.masks.iter().zip(out.masks.iter()) {
            if !mask
                .0
                .iter()
                .zip(required.0.iter())
                .any(|(m, r)| m & r != 0)
            {
                return Err(Error::new(Errno::EINVAL));
            }
        }
        for (range, required) in p.intervals.iter().zip(out.intervals.iter()) {
            if required.min != required.max || required.min == 0 {
                continue;
            }
            let value = required.min;
            if range.flags & 8 != 0
                || value < range.min
                || value > range.max
                || (value == range.min && range.flags & 1 != 0)
                || (value == range.max && range.flags & 2 != 0)
            {
                return Err(Error::new(Errno::EINVAL));
            }
        }
        self.params = Some(PcmParams {
            format,
            channels,
            buffer_frames,
        });
        self.state = SNDRV_PCM_STATE_SETUP;
        Ok(out)
    }

    /// Handles `HW_FREE`: drops the negotiated params and returns to `OPEN`.
    pub(crate) fn hw_free(&mut self) {
        self.params = None;
        self.state = SNDRV_PCM_STATE_OPEN;
    }

    /// Handles `PREPARE` state transition.
    pub(crate) fn on_prepare(&mut self) {
        self.state = SNDRV_PCM_STATE_PREPARED;
        self.hw_ptr = 0;
        self.appl_ptr = 0;
        self.drained_ptr = 0;
        self.start_time = None;
        self.hw_ptr_at_start = 0;
        self.started = false;
    }

    /// Handles `START` state transition.
    pub(crate) fn on_start(&mut self) {
        self.state = SNDRV_PCM_STATE_RUNNING;
        self.start_time = Some(aster_time::read_monotonic_time());
        self.hw_ptr_at_start = self.hw_ptr;
        self.started = true;
    }

    /// Handles `DROP`/`DRAIN` state transition.
    pub(crate) fn on_stop(&mut self) {
        self.update_hw_ptr_from_clock();
        self.state = SNDRV_PCM_STATE_SETUP;
        self.start_time = None;
        self.started = false;
    }

    /// Handles `XRUN` state transition (`SNDRV_PCM_STATE_XRUN = 4`).
    pub(crate) fn on_xrun(&mut self) {
        const SNDRV_PCM_STATE_XRUN: i32 = 4;
        self.update_hw_ptr_from_clock();
        self.state = SNDRV_PCM_STATE_XRUN;
        self.start_time = None;
        self.started = false;
    }

    /// Handles `RESET`: zeroes the hardware pointer.
    pub(crate) fn on_reset(&mut self) {
        self.hw_ptr = 0;
        self.appl_ptr = 0;
        self.drained_ptr = 0;
        self.hw_ptr_at_start = 0;
        if self.started {
            self.start_time = Some(aster_time::read_monotonic_time());
        }
    }

    /// Handles `PAUSE`: transitions between `PAUSED` (6) and `RUNNING`.
    pub(crate) fn on_pause(&mut self, paused: bool) {
        const SNDRV_PCM_STATE_PAUSED: i32 = 6;
        if paused {
            self.update_hw_ptr_from_clock();
            self.state = SNDRV_PCM_STATE_PAUSED;
            self.start_time = None;
            self.started = false;
        } else {
            self.state = SNDRV_PCM_STATE_RUNNING;
            self.start_time = Some(aster_time::read_monotonic_time());
            self.hw_ptr_at_start = self.hw_ptr;
            self.started = true;
        }
    }

    /// Whether the stream has been started.
    pub(crate) fn is_started(&self) -> bool {
        self.started
    }

    /// Advances the hardware pointer after `frames` frames were written.
    pub(crate) fn advance(&mut self, frames: u64) {
        self.hw_ptr = self.hw_ptr.wrapping_add(frames);
    }

    /// Builds the `snd_pcm_mmap_status` reply for `SNDRV_PCM_IOCTL_SYNC_PTR`.
    pub(crate) fn build_mmap_status(&self) -> SndPcmMmapStatus {
        SndPcmMmapStatus {
            state: self.state,
            pad1: 0,
            hw_ptr: self.hw_ptr,
            tstamp: SndTimespec::default(),
            suspended_state: SNDRV_PCM_STATE_OPEN,
            pad3: 0,
            audio_tstamp: SndTimespec::default(),
        }
    }

    /// Builds the `SNDRV_PCM_IOCTL_STATUS` reply.
    pub(crate) fn build_status(&self) -> SndPcmStatus {
        let params = self.params.unwrap_or(PcmParams {
            format: DEV_FORMAT,
            channels: DEV_CHANNELS,
            buffer_frames: DEV_BUFFER_FRAMES,
        });
        let pending = self.appl_ptr.saturating_sub(self.hw_ptr);
        let avail = (params.buffer_frames as u64).saturating_sub(pending);
        SndPcmStatus {
            state: self.state,
            pad1: 0,
            trigger_tstamp: SndTimespec::default(),
            tstamp: SndTimespec::default(),
            appl_ptr: self.appl_ptr,
            hw_ptr: self.hw_ptr,
            delay: pending as i64,
            avail,
            avail_max: params.buffer_frames as u64,
            overrange: 0,
            suspended_state: SNDRV_PCM_STATE_OPEN,
            audio_tstamp_data: 0,
            audio_tstamp: SndTimespec::default(),
            driver_tstamp: SndTimespec::default(),
            audio_tstamp_accuracy: 0,
            reserved: [0; 20],
        }
    }
}

impl Default for PcmStream {
    fn default() -> Self {
        Self::new()
    }
}

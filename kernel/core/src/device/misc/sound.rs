// SPDX-License-Identifier: MPL-2.0

//! Virtio-sound PCM misc-device support.
//!
//! The device exposes a playback node, `/dev/snd/pcmC0D0p`, backed by the first
//! discovered [`SoundDevice`]. It speaks the ALSA PCM ioctl ABI (see
//! [`crate::device::snd`]) so unmodified ALSA clients such as `aplay` run
//! against it, and additionally accepts raw PCM `write()`s (the original
//! direct-node path kept for the AUDIO-M1 smoke test).

use core::sync::atomic::{AtomicBool, Ordering};

use aster_device::{
    class::{self, Class, ClassDevice},
    common::{Attr, DevNode, DevNum},
    uevent::UeventVars,
};
use aster_virtio::device::sound::{self, device::SoundDevice};
use device_id::{DeviceId, MinorId};
use ostd::mm::VmIo;

use crate::{
    context::current_userspace,
    device::{
        Device, DeviceType,
        registry::char,
        snd::{
            control,
            pcm::{
                DEV_BUFFER_BYTES, DEV_BUFFER_FRAMES, DEV_CHANNELS, DEV_FORMAT, DEV_PERIOD_BYTES,
                PcmStream, SNDRV_PCM_STREAM_CAPTURE, SNDRV_PCM_STREAM_PLAYBACK, SNDRV_PCM_VERSION,
                SndPcmChannelInfo, SndXferi, convert_to_s16le_stereo, ioctl_defs,
            },
        },
    },
    dispatch_ioctl,
    events::IoEvents,
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{MappableObject, PerOpenFileOps, StatusFlags, mkmod},
        vfs::{inode::FileOps, path::Path},
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    util::ioctl::RawIoctl,
    vm::{
        page_cache::{VmoHandle, VmoOptions},
        vmar::FileMmapRequest,
    },
};

const MAX_PLAYBACK_STREAMS: usize = 8;
const MAX_MIXER_QUEUE_BYTES: usize = (DEV_BUFFER_BYTES as usize) * 2;

static CAPTURE_IN_USE: AtomicBool = AtomicBool::new(false);
static PRIMARY_SINK: Mutex<Option<Arc<dyn PrimaryAudioSink>>> = Mutex::new(None);
static SECONDARY_SINK: Mutex<Option<Arc<dyn SecondaryAudioSink>>> = Mutex::new(None);
static PLAYBACK_MIXER: Mutex<PlaybackMixer> = Mutex::new(PlaybackMixer::new());
static PLAYBACK_HW_IO: Mutex<()> = Mutex::new(());

struct PlaybackMixer {
    slots: [Option<VecDeque<u8>>; MAX_PLAYBACK_STREAMS],
    configured_count: usize,
    started_count: usize,
}

impl PlaybackMixer {
    const fn new() -> Self {
        Self {
            slots: [const { None }; MAX_PLAYBACK_STREAMS],
            configured_count: 0,
            started_count: 0,
        }
    }

    fn alloc_slot(&mut self) -> Option<usize> {
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(VecDeque::new());
                return Some(idx);
            }
        }
        None
    }

    fn free_slot(&mut self, slot_id: usize) {
        if let Some(slot) = self.slots.get_mut(slot_id) {
            *slot = None;
        }
    }

    fn active_open_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// Pushes interleaved stereo `S16_LE` bytes into `slot_id` and extracts a
    /// saturating-mixed stereo `S16_LE` buffer ready for the hardware backend.
    fn push_and_mix(&mut self, slot_id: usize, pcm_s16le: &[u8]) -> Vec<u8> {
        let aligned_len = pcm_s16le.len() & !3;
        if aligned_len == 0 {
            return Vec::new();
        }
        if let Some(Some(q)) = self.slots.get_mut(slot_id) {
            if q.len() + aligned_len > MAX_MIXER_QUEUE_BYTES {
                let drop_bytes = (q.len() + aligned_len - MAX_MIXER_QUEUE_BYTES) & !3;
                q.drain(..drop_bytes.min(q.len()));
            }
            q.extend(&pcm_s16le[..aligned_len]);
        }

        // Drain up to the calling stream's queued bytes while mixing in any
        // simultaneously queued audio from sibling streams. This guarantees
        // concurrent apps mix cleanly and a paused sibling never stalls audio.
        let mut drain_bytes = self
            .slots
            .get(slot_id)
            .and_then(|s| s.as_ref())
            .map(|q| q.len() & !3)
            .unwrap_or(0);
        if drain_bytes == 0 {
            return Vec::new();
        }
        drain_bytes = drain_bytes.min(DEV_BUFFER_BYTES as usize) & !3;

        let mut acc = vec![0i32; drain_bytes / 2];
        for q in self.slots.iter_mut().flatten() {
            let take = (q.len() & !3).min(drain_bytes);
            if take == 0 {
                continue;
            }
            for i in 0..(take / 2) {
                let lo = q.pop_front().unwrap_or(0);
                let hi = q.pop_front().unwrap_or(0);
                acc[i] += i16::from_le_bytes([lo, hi]) as i32;
            }
        }
        mix_i32_to_s16le(&acc)
    }
}

/// Clamps accumulated `i32` stereo samples into interleaved `S16_LE` bytes.
fn mix_i32_to_s16le(acc: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(acc.len() * 2);
    for &sample in acc {
        let clamped = sample.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    out
}
const PCM_PLAYBACK_MINOR: u32 = 116;
const PCM_CAPTURE_MINOR: u32 = 117;
const CONTROL_MINOR: u32 = 0;

/// Hardware-agnostic ALSA card and PCM naming metadata for a primary playback
/// backend (e.g., `virtio-sound` on QEMU or a SoC I2S/HDMI audio driver).
#[derive(Clone, Copy, Debug)]
pub struct AudioCardMetadata {
    pub card_id: &'static str,
    pub driver: &'static str,
    pub card_name: &'static str,
    pub long_name: &'static str,
    pub pcm_id: &'static str,
    pub playback_pcm_name: &'static str,
    pub capture_pcm_name: &'static str,
    pub proc_card_name: &'static str,
}

const VIRTIO_AUDIO_META: AudioCardMetadata = AudioCardMetadata {
    card_id: "virtio-sound",
    driver: "virtio-sound",
    card_name: "Asterinas Virtio Sound",
    long_name: "Asterinas virtio-sound",
    pcm_id: "virtio-sound",
    playback_pcm_name: "Asterinas virtio-sound playback",
    capture_pcm_name: "Asterinas virtio-sound capture",
    proc_card_name: "virtio-sound",
};

/// Hardware-agnostic primary stereo `S16_LE` 48 kHz playback sink registered by
/// Layer 2 platform crates (e.g., SoC I2S / HDMI audio controllers).
pub trait PrimaryAudioSink: Send + Sync + Debug + 'static {
    /// Returns the ALSA card and PCM metadata for this backend.
    fn metadata(&self) -> AudioCardMetadata;

    /// Prepares the sink for 48 kHz 16-bit stereo PCM playback.
    fn prepare(&self) -> Result<()>;

    /// Starts streaming on the sink.
    fn start(&self) -> Result<()>;

    /// Stops streaming on the sink.
    fn stop(&self) -> Result<()>;

    /// Writes interleaved `S16_LE` stereo frames (4 bytes per frame).
    fn write_bytes(&self, data: &[u8]) -> Result<usize>;
}

/// Registers the platform primary playback sink for ALSA card 0.
pub fn register_primary_audio_sink(sink: Arc<dyn PrimaryAudioSink>) {
    info!(
        "sound: registered primary audio sink '{}'",
        sink.metadata().card_id
    );
    *PRIMARY_SINK.lock() = Some(sink);
}

fn primary_sink() -> Option<Arc<dyn PrimaryAudioSink>> {
    PRIMARY_SINK.lock().clone()
}

/// Hardware-agnostic secondary stereo `S16_LE` 48 kHz playback sink registered
/// by Layer 2 platform crates (e.g., EIC7700 ES8388 3.5mm analog headphone jack).
pub trait SecondaryAudioSink: Send + Sync + Debug + 'static {
    /// Human-readable sink name (e.g., `"es8388-i2s1"`).
    fn name(&self) -> &str;

    /// Prepares the sink for 48 kHz 16-bit stereo PCM playback.
    fn prepare(&self) -> Result<()>;

    /// Starts streaming on the sink.
    fn start(&self) -> Result<()>;

    /// Stops streaming on the sink.
    fn stop(&self) -> Result<()>;

    /// Writes interleaved `S16_LE` stereo frames (4 bytes per frame).
    fn write_bytes(&self, data: &[u8]) -> Result<usize>;
}

/// Registers a secondary playback sink (e.g., 3.5mm analog jack) that mirrors
/// card 0 playback alongside HDMI when `Headphone Playback Switch` is enabled.
pub fn register_secondary_audio_sink(sink: Arc<dyn SecondaryAudioSink>) {
    info!("sound: registered secondary audio sink '{}'", sink.name());
    *SECONDARY_SINK.lock() = Some(sink);
}

fn secondary_sink() -> Option<Arc<dyn SecondaryAudioSink>> {
    SECONDARY_SINK.lock().clone()
}

/// The `/dev/snd/pcmC0D0p` playback device.
#[derive(Debug)]
struct SoundPcmDevice {
    id: DeviceId,
}

impl SoundPcmDevice {
    fn new() -> Arc<Self> {
        let major = super::MISC_MAJOR.get().unwrap().get();
        let minor = MinorId::new(PCM_PLAYBACK_MINOR);
        let id = DeviceId::new(major, minor);
        Arc::new(Self { id })
    }
}

impl Device for SoundPcmDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::with_mode("snd/pcmC0D0p", mkmod!(a+rw)).ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        let device = match current_device() {
            Some(device) => device,
            None => return Err(errno!(ENODEV, "no virtio-sound device")),
        };
        let slot_id = PLAYBACK_MIXER
            .lock()
            .alloc_slot()
            .ok_or_else(|| Error::new(Errno::EBUSY))?;
        let mmap_buf = match VmoOptions::new(DEV_BUFFER_BYTES as usize).alloc() {
            Ok(vmo) => vmo,
            Err(err) => {
                PLAYBACK_MIXER.lock().free_slot(slot_id);
                return Err(err);
            }
        };
        Ok(Box::new(SoundPcmFile {
            slot_id,
            io: Mutex::new(()),
            configured: AtomicBool::new(false),
            hw_started: AtomicBool::new(false),
            device,
            pcm: Mutex::new(PcmStream::new()),
            mmap_buf,
        }))
    }
}

#[derive(Clone)]
enum PlaybackBackend {
    Virtio(Arc<SoundDevice>),
    Platform(Arc<dyn PrimaryAudioSink>),
}

impl PlaybackBackend {
    fn metadata(&self) -> AudioCardMetadata {
        match self {
            Self::Virtio(_) => VIRTIO_AUDIO_META,
            Self::Platform(dev) => dev.metadata(),
        }
    }

    fn set_params_and_prepare(&self) -> Result<()> {
        match self {
            Self::Virtio(dev) => {
                dev.set_params(
                    DEV_CHANNELS as u8,
                    sound::FMT_S16,
                    sound::RATE_48000,
                    DEV_BUFFER_BYTES,
                    DEV_PERIOD_BYTES,
                )?;
                dev.prepare()?;
            }
            Self::Platform(dev) => {
                dev.prepare()?;
            }
        }
        if let Some(sec) = secondary_sink() {
            let _ = sec.prepare();
        }
        Ok(())
    }

    fn start(&self) -> Result<()> {
        match self {
            Self::Virtio(dev) => dev.start()?,
            Self::Platform(dev) => dev.start()?,
        }
        if let Some(sec) = secondary_sink() {
            let _ = sec.start();
        }
        Ok(())
    }

    fn stop(&self) -> Result<()> {
        match self {
            Self::Virtio(dev) => dev.stop()?,
            Self::Platform(dev) => dev.stop()?,
        }
        if let Some(sec) = secondary_sink() {
            let _ = sec.stop();
        }
        Ok(())
    }

    fn release(&self) -> Result<()> {
        match self {
            Self::Virtio(dev) => dev.release()?,
            Self::Platform(dev) => dev.stop()?,
        }
        if let Some(sec) = secondary_sink() {
            let _ = sec.stop();
        }
        Ok(())
    }

    fn write_bytes(&self, data: &[u8]) -> Result<usize> {
        let written = match self {
            Self::Virtio(dev) => dev.write_bytes(data)?,
            Self::Platform(dev) => {
                if control::hdmi_enabled() {
                    dev.write_bytes(data)?
                } else {
                    data.len()
                }
            }
        };
        if control::headphone_enabled()
            && let Some(sec) = secondary_sink()
        {
            let _ = sec.write_bytes(data);
        }
        Ok(written)
    }

    fn write_frames(&self, reader: &mut VmReader) -> Result<usize> {
        match self {
            Self::Virtio(dev) => Ok(dev.write_frames(reader)?),
            Self::Platform(_) => {
                let len = reader.remain().min(DEV_BUFFER_BYTES as usize) & !3;
                if len == 0 {
                    return Ok(0);
                }
                let mut buf = vec![0u8; len];
                let mut writer = VmWriter::from(&mut buf[..]).to_fallible();
                reader.read_fallible(&mut writer)?;
                self.write_bytes(&buf)
            }
        }
    }
}

/// A file handle opened from `/dev/snd/pcmC0D0p`.
struct SoundPcmFile {
    slot_id: usize,
    device: PlaybackBackend,
    pcm: Mutex<PcmStream>,
    io: Mutex<()>,
    configured: AtomicBool,
    hw_started: AtomicBool,
    mmap_buf: VmoHandle,
}

impl Drop for SoundPcmFile {
    fn drop(&mut self) {
        let _ = self.release();
        PLAYBACK_MIXER.lock().free_slot(self.slot_id);
    }
}
impl SoundPcmFile {
    fn release(&self) -> Result<()> {
        if self.configured.swap(false, Ordering::AcqRel) {
            let _ = self.stop_device();
            let should_release = {
                let mut mixer = PLAYBACK_MIXER.lock();
                mixer.configured_count = mixer.configured_count.saturating_sub(1);
                mixer.configured_count == 0
            };
            if should_release {
                let _hw = PLAYBACK_HW_IO.lock();
                self.device.release()?;
            }
        }
        Ok(())
    }
    /// Runs the `PREPARE` handshake: parameterize + prepare the stream.
    fn prepare_device(&self) -> Result<()> {
        self.release()?;
        let should_prepare = {
            let mut mixer = PLAYBACK_MIXER.lock();
            let first = mixer.configured_count == 0;
            mixer.configured_count += 1;
            first
        };
        if should_prepare {
            let _hw = PLAYBACK_HW_IO.lock();
            if let Err(err) = self.device.set_params_and_prepare() {
                let mut mixer = PLAYBACK_MIXER.lock();
                mixer.configured_count = mixer.configured_count.saturating_sub(1);
                return Err(err);
            }
        }
        self.configured.store(true, Ordering::Release);
        self.pcm.lock().on_prepare();
        Ok(())
    }

    /// Runs the `START` handshake (idempotent; auto-prepares if not yet prepared).
    fn start_device(&self) -> Result<()> {
        if !self.configured.load(Ordering::Acquire) {
            self.prepare_device()?;
        }
        let mut pcm = self.pcm.lock();
        if pcm.is_started() {
            return Ok(());
        }
        if !self.hw_started.swap(true, Ordering::AcqRel) {
            let should_start = {
                let mut mixer = PLAYBACK_MIXER.lock();
                let first = mixer.started_count == 0;
                mixer.started_count += 1;
                first
            };
            if should_start {
                let _hw = PLAYBACK_HW_IO.lock();
                if let Err(err) = self.device.start() {
                    let mut mixer = PLAYBACK_MIXER.lock();
                    mixer.started_count = mixer.started_count.saturating_sub(1);
                    self.hw_started.store(false, Ordering::Release);
                    return Err(err);
                }
            }
        }
        pcm.on_start();
        Ok(())
    }

    /// Runs the `DROP`/`DRAIN` handshake (idempotent).
    fn stop_device(&self) -> Result<()> {
        let mut pcm = self.pcm.lock();
        if !pcm.is_started() {
            pcm.on_stop();
            return Ok(());
        }
        if self.hw_started.swap(false, Ordering::AcqRel) {
            let should_stop = {
                let mut mixer = PLAYBACK_MIXER.lock();
                mixer.started_count = mixer.started_count.saturating_sub(1);
                mixer.started_count == 0
            };
            if should_stop {
                let _hw = PLAYBACK_HW_IO.lock();
                self.device.stop()?;
            }
        }
        pcm.on_stop();
        Ok(())
    }

    /// Submits converted `S16_LE` stereo PCM bytes, using zero-overhead direct
    /// submission when only one client is open or saturating software mixing
    /// when multiple clients play audio concurrently.
    fn submit_mixed_s16le(&self, mut data: Vec<u8>) -> Result<usize> {
        let submitted_bytes = data.len() & !3;
        if submitted_bytes == 0 {
            return Ok(0);
        }
        let mut out = {
            let mut mixer = PLAYBACK_MIXER.lock();
            if mixer.active_open_count() <= 1 {
                data.truncate(submitted_bytes);
                data
            } else {
                mixer.push_and_mix(self.slot_id, &data[..submitted_bytes])
            }
        };
        if out.is_empty() {
            return Ok(submitted_bytes);
        }
        control::apply_volume_s16le(&mut out);

        let _hw = PLAYBACK_HW_IO.lock();
        let mut total_bytes = 0usize;
        while total_bytes < out.len() {
            let copied = self.device.write_bytes(&out[total_bytes..])?;
            if copied == 0 {
                break;
            }
            total_bytes += copied;
        }
        Ok(submitted_bytes.min(total_bytes))
    }

    /// Handles `SNDRV_PCM_IOCTL_WRITEI_FRAMES`: copies interleaved frames from
    /// userspace into the virtio-sound TX queue and writes the frame count back
    /// into the user's `snd_xferi.result`.
    fn writei(&self, mut xferi: SndXferi, arg: usize) -> Result<()> {
        // Auto-start a prepared stream before the first write, mirroring the
        // kernel's `snd_pcm_lib_write1`. `aplay` calls `snd_pcm_prepare` then
        // `snd_pcm_writei` without an explicit START, so without this the TX
        // frames would go to a prepared-but-not-started stream.
        if !self.configured.load(Ordering::Acquire) {
            return Err(Error::new(Errno::EBADFD));
        }
        self.start_device()?;
        let (format, channels, frame_bytes, buffer_frames) = {
            let pcm = self.pcm.lock();
            let params = pcm.params();
            let fmt = params.map(|p| p.format).unwrap_or(DEV_FORMAT);
            let ch = params.map(|p| p.channels).unwrap_or(DEV_CHANNELS);
            let fb = params
                .map(|p| p.frame_bytes())
                .unwrap_or((DEV_CHANNELS * 2) as usize);
            let bf = params
                .map(|p| p.buffer_frames as usize)
                .unwrap_or(DEV_BUFFER_FRAMES as usize);
            (fmt, ch, fb, bf)
        };
        let effective_frames = (xferi.frames as usize).min(buffer_frames);
        let len = effective_frames
            .checked_mul(frame_bytes)
            .ok_or_else(|| errno!(EINVAL, "writei frame size overflows"))?;
        if len == 0 {
            xferi.result = 0;
            current_userspace!().write_val(arg, &xferi.result)?;
            return Ok(());
        }

        // Copy the whole PCM buffer out of user space in one shot; the
        // `current_userspace!()` temporary cannot outlive a single statement.
        let mut raw_data = vec![0u8; len];
        current_userspace!().read_bytes(xferi.buf as usize, &mut raw_data)?;
        let data = convert_to_s16le_stereo(raw_data, format, channels);
        let total_bytes = self.submit_mixed_s16le(data)?;

        let frames_written = total_bytes / 4;
        self.pcm.lock().on_writei_frames(frames_written as u64);
        xferi.result = frames_written as i64;
        current_userspace!().write_val(arg, &xferi.result)?;
        Ok(())
    }

    /// Drains newly written MMAP ring-buffer frames up to `appl_ptr`.
    fn drain_mmap_frames(&self, appl_ptr: u64) -> Result<()> {
        if !self.configured.load(Ordering::Acquire) {
            return Ok(());
        }
        let (drained_ptr, format, channels, frame_bytes, buffer_frames) = {
            let pcm = self.pcm.lock();
            let params = pcm.params();
            let fmt = params.map(|p| p.format).unwrap_or(DEV_FORMAT);
            let ch = params.map(|p| p.channels).unwrap_or(DEV_CHANNELS);
            let fb = params
                .map(|p| p.frame_bytes())
                .unwrap_or((DEV_CHANNELS * 2) as usize);
            let bf = params
                .map(|p| p.buffer_frames as usize)
                .unwrap_or(DEV_BUFFER_FRAMES as usize);
            (pcm.drained_ptr(), fmt, ch, fb, bf)
        };
        let pending = appl_ptr.saturating_sub(drained_ptr) as usize;
        if pending == 0 || buffer_frames == 0 {
            return Ok(());
        }
        let frames_to_drain = pending.min(buffer_frames);
        let ring_bytes = buffer_frames * frame_bytes;
        let mut raw = vec![0u8; frames_to_drain * frame_bytes];
        let start_byte = ((drained_ptr as usize) % buffer_frames) * frame_bytes;
        let first_len = (ring_bytes - start_byte).min(raw.len());
        self.mmap_buf.read(
            start_byte,
            &mut VmWriter::from(&mut raw[..first_len]).to_fallible(),
            None,
        )?;
        if first_len < raw.len() {
            self.mmap_buf.read(
                0,
                &mut VmWriter::from(&mut raw[first_len..]).to_fallible(),
                None,
            )?;
        }
        let data = convert_to_s16le_stereo(raw, format, channels);
        let total = self.submit_mixed_s16le(data)?;
        let mut pcm = self.pcm.lock();
        pcm.advance_drained((total / 4) as u64);
        pcm.update_hw_ptr_from_clock();
        Ok(())
    }
}

impl Pollable for SoundPcmFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        // Playback is writable; report readiness for writes.
        mask & IoEvents::OUT
    }
}

impl FileOps for SoundPcmFile {
    fn read_at(
        &self,
        _offset: usize,
        _writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        // Capture is not implemented yet.
        return Err(errno!(EOPNOTSUPP, "PCM capture is not implemented"));
    }

    fn write_at(
        &self,
        _offset: usize,
        reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let _guard = self.io.lock();
        if reader.remain() == 0 {
            return Ok(0);
        }
        if reader.remain() % 4 != 0 {
            return Err(Error::new(Errno::EINVAL));
        }
        if !self.configured.load(Ordering::Acquire) {
            self.prepare_device()?;
        }
        self.start_device()?;
        let mut total: usize = 0;
        while reader.has_remain() {
            let copied = self.device.write_frames(reader)?;
            if copied == 0 {
                break;
            }
            total += copied;
        }
        Ok(total)
    }
}

impl PerOpenFileOps for SoundPcmFile {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn mappable(&self, request: FileMmapRequest) -> Result<MappableObject<'_>> {
        // Only the PCM ring buffer at offset 0..DEV_BUFFER_BYTES is mappable.
        // Reject ALSA status/control mmap offsets (0x8000_0000 / 0x8100_0000)
        // with ENXIO so libasound falls back cleanly to SNDRV_PCM_IOCTL_SYNC_PTR
        // instead of faulting with SIGBUS past the VMO end.
        if request.offset() >= DEV_BUFFER_BYTES as usize
            || request.offset().saturating_add(request.size()) > DEV_BUFFER_BYTES as usize
        {
            return Err(errno!(ENXIO, "ALSA status/control mmap not supported"));
        }
        Ok(MappableObject::Vmo(self.mmap_buf.clone_handle()))
    }

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        use ioctl_defs::*;

        let _guard = self.io.lock();
        dispatch_ioctl!(match raw_ioctl {
            cmd @ Pversion => {
                cmd.write(&SNDRV_PCM_VERSION)?;
                Ok(0)
            }
            cmd @ Info => {
                let meta = self.device.metadata();
                let info = self.pcm.lock().build_info(&meta);
                cmd.write(&info)?;
                Ok(0)
            }
            Tstamp | Ttstamp | UserPversion => {
                // Timestamp / protocol-version handshakes are accepted and
                // ignored (writei-only playback does not use them).
                Ok(0)
            }
            cmd @ HwRefine => {
                let input = cmd.read()?;
                let out = PcmStream::new().refine_hw_params(&input)?;
                cmd.write(&out)?;
                Ok(0)
            }
            cmd @ HwParams => {
                let input = cmd.read()?;
                let out = self.pcm.lock().apply_hw_params(&input)?;
                cmd.write(&out)?;
                Ok(0)
            }
            _cmd @ HwFree => {
                self.release()?;
                self.pcm.lock().hw_free();
                Ok(0)
            }
            cmd @ SwParams => {
                let sw = cmd.read()?;
                cmd.write(&sw)?;
                Ok(0)
            }
            cmd @ Status => {
                let status = self.pcm.lock().build_status();
                cmd.write(&status)?;
                Ok(0)
            }
            cmd @ StatusExt => {
                let _ = cmd.read()?;
                let status = {
                    let mut pcm = self.pcm.lock();
                    pcm.update_hw_ptr_from_clock();
                    pcm.build_status()
                };
                cmd.write(&status)?;
                Ok(0)
            }
            _cmd @ Hwsync => {
                self.pcm.lock().update_hw_ptr_from_clock();
                Ok(0)
            }
            cmd @ Delay => {
                let delay = {
                    let mut pcm = self.pcm.lock();
                    pcm.update_hw_ptr_from_clock();
                    pcm.delay_frames()
                };
                cmd.write(&delay)?;
                Ok(0)
            }
            cmd @ ChannelInfo => {
                let ci = SndPcmChannelInfo {
                    channel: 0,
                    offset: 0,
                    first: 0,
                    step: 32,
                    ..Default::default()
                };
                cmd.write(&ci)?;
                Ok(0)
            }
            _cmd @ Prepare => {
                self.prepare_device()?;
                Ok(0)
            }
            _cmd @ Reset => {
                self.pcm.lock().on_reset();
                Ok(0)
            }
            _cmd @ Start => {
                self.start_device()?;
                let appl_ptr = self.pcm.lock().appl_ptr();
                let _ = self.drain_mmap_frames(appl_ptr);
                Ok(0)
            }
            _cmd @ Pause => {
                // Linux encodes `SNDRV_PCM_IOCTL_PAUSE` as `_IOW('A', 0x45, int)`
                // (0x40044145) but passes the push flag by value in `arg`.
                let pause = raw_ioctl.arg() != 0;
                if pause {
                    self.stop_device()?;
                    self.pcm.lock().on_pause(true);
                } else {
                    self.start_device()?;
                    self.pcm.lock().on_pause(false);
                }
                Ok(0)
            }
            Drop | Drain => {
                self.stop_device()?;
                Ok(0)
            }
            _cmd @ Xrun => {
                self.stop_device()?;
                self.pcm.lock().on_xrun();
                Ok(0)
            }
            _cmd @ Resume => {
                self.start_device()?;
                Ok(0)
            }
            Rewind | Forward => {
                Ok(0)
            }
            cmd @ WriteiFrames => {
                let xferi = cmd.read()?;
                self.writei(xferi, raw_ioctl.arg())?;
                Ok(0)
            }
            cmd @ SyncPtr => {
                const SNDRV_PCM_SYNC_PTR_APPL: u32 = 1 << 1;
                let mut sync_ptr = cmd.read()?;
                let (started, appl_ptr) = {
                    let mut pcm = self.pcm.lock();
                    if (sync_ptr.flags & SNDRV_PCM_SYNC_PTR_APPL) == 0 {
                        pcm.set_appl_ptr(sync_ptr.control.appl_ptr);
                    } else {
                        sync_ptr.control.appl_ptr = pcm.appl_ptr();
                    }
                    (pcm.is_started(), pcm.appl_ptr())
                };
                if started {
                    let _ = self.drain_mmap_frames(appl_ptr);
                }
                sync_ptr.status = {
                    let mut pcm = self.pcm.lock();
                    pcm.update_hw_ptr_from_clock();
                    pcm.build_mmap_status()
                };
                cmd.write(&sync_ptr)?;
                Ok(0)
            }
            _ => {
                return Err(errno!(ENOTTY, "unknown ALSA PCM ioctl"));
            }
        })
    }
}

/// The `/dev/snd/controlC0` control device. It only answers
/// `SNDRV_CTL_IOCTL_CARD_INFO`, which is all `libasound` needs to resolve the
/// card (`snd_card_load2`), and returns `ENOTTY` for everything else.
#[derive(Debug)]
struct SoundControlDevice {
    id: DeviceId,
}

impl SoundControlDevice {
    fn new() -> Arc<Self> {
        let major = super::MISC_MAJOR.get().unwrap().get();
        let minor = MinorId::new(CONTROL_MINOR);
        let id = DeviceId::new(major, minor);
        Arc::new(Self { id })
    }
}

impl Device for SoundControlDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::with_mode("snd/controlC0", mkmod!(a+rw)).ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(SoundControlFile))
    }
}

/// A file handle opened from `/dev/snd/controlC0`.
struct SoundControlFile;

impl Pollable for SoundControlFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & IoEvents::IN
    }
}

impl FileOps for SoundControlFile {
    fn read_at(
        &self,
        _offset: usize,
        _writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        return Err(errno!(EOPNOTSUPP, "control read is not supported"));
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        return Err(errno!(EOPNOTSUPP, "control write is not supported"));
    }
}

impl PerOpenFileOps for SoundControlFile {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        use control::ioctl_defs::*;

        dispatch_ioctl!(match raw_ioctl {
            cmd @ Pversion => {
                cmd.write(&control::SNDRV_CTL_VERSION)?;
                Ok(0)
            }
            cmd @ CardInfo => {
                let meta = current_card_metadata();
                cmd.write(&control::build_card_info(&meta))?;
                Ok(0)
            }
            cmd @ ElemList => {
                let mut list = cmd.read()?;
                list.count = control::ELEM_COUNT;
                let start = list.offset;
                let avail = control::ELEM_COUNT.saturating_sub(start);
                let to_copy = list.space.min(avail);
                list.used = to_copy;
                if to_copy > 0 && list.pids != 0 {
                    let elem_size = size_of::<control::SndCtlElemId>();
                    for i in 0..to_copy {
                        if let Some(id) = control::elem_id_for(start + i + 1) {
                            current_userspace!()
                                .write_val(list.pids as usize + (i as usize) * elem_size, &id)?;
                        }
                    }
                }
                cmd.write(&list)?;
                Ok(0)
            }
            cmd @ ElemInfo => {
                let req = cmd.read()?;
                let numid = control::resolve_numid(&req.id)
                    .ok_or_else(|| errno!(ENOENT, "unknown ALSA mixer element"))?;
                let info = control::build_elem_info(numid)
                    .ok_or_else(|| errno!(ENOENT, "unknown ALSA mixer element"))?;
                cmd.write(&info)?;
                Ok(0)
            }
            cmd @ ElemRead => {
                let req = cmd.read()?;
                let numid = control::resolve_numid(&req.id)
                    .ok_or_else(|| errno!(ENOENT, "unknown ALSA mixer element"))?;
                let val = control::read_elem_value(numid)
                    .ok_or_else(|| errno!(ENOENT, "unknown ALSA mixer element"))?;
                cmd.write(&val)?;
                Ok(0)
            }
            cmd @ ElemWrite => {
                let req = cmd.read()?;
                let numid = control::resolve_numid(&req.id)
                    .ok_or_else(|| errno!(ENOENT, "unknown ALSA mixer element"))?;
                let changed = control::write_elem_value(numid, &req)?;
                let updated = control::read_elem_value(numid)
                    .ok_or_else(|| errno!(ENOENT, "unknown ALSA mixer element"))?;
                cmd.write(&updated)?;
                Ok(changed)
            }
            cmd @ PcmNextDevice => {
                let cur: i32 = current_userspace!().read_val(raw_ioctl.arg())?;
                let next = if cur < 0 { 0 } else { -1 };
                cmd.write(&next)?;
                Ok(0)
            }
            cmd @ PcmInfo => {
                let req = cmd.read()?;
                if req.device != 0 {
                    return Err(errno!(ENOENT, "no matching ALSA PCM subdevice"));
                }
                if req.stream == SNDRV_PCM_STREAM_PLAYBACK {
                    let meta = current_card_metadata();
                    let info = PcmStream::new()
                        .build_info_for_stream(SNDRV_PCM_STREAM_PLAYBACK, &meta);
                    cmd.write(&info)?;
                    Ok(0)
                } else if req.stream == SNDRV_PCM_STREAM_CAPTURE && has_capture_stream() {
                    let info = PcmStream::new()
                        .build_info_for_stream(SNDRV_PCM_STREAM_CAPTURE, &VIRTIO_AUDIO_META);
                    cmd.write(&info)?;
                    Ok(0)
                } else {
                    Err(errno!(ENOENT, "no matching ALSA PCM subdevice"))
                }
            }
            cmd @ SubscribeEvents => {
                // Accept event subscription toggle and echo back the current flag.
                let flag = cmd.read()?;
                cmd.write(&flag)?;
                Ok(0)
            }
            cmd @ PcmPreferSubdevice => {
                let _subdev = cmd.read()?;
                Ok(0)
            }
            _ => return Err(errno!(ENOTTY, "unknown ALSA control ioctl")),
        })
    }
}

fn current_device() -> Option<PlaybackBackend> {
    if let Some(dev) = sound::first_device() {
        if dev.playback_stream().is_some() {
            return Some(PlaybackBackend::Virtio(dev));
        }
    }
    if let Some(dev) = primary_sink() {
        return Some(PlaybackBackend::Platform(dev));
    }
    None
}

fn current_card_metadata() -> AudioCardMetadata {
    current_device()
        .map(|dev| dev.metadata())
        .unwrap_or(VIRTIO_AUDIO_META)
}

/// The `/dev/snd/pcmC0D0c` capture device.
#[derive(Debug)]
struct SoundCaptureDevice {
    id: DeviceId,
}

impl SoundCaptureDevice {
    fn new() -> Arc<Self> {
        let major = super::MISC_MAJOR.get().unwrap().get();
        let minor = MinorId::new(PCM_CAPTURE_MINOR);
        let id = DeviceId::new(major, minor);
        Arc::new(Self { id })
    }
}

impl Device for SoundCaptureDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::with_mode("snd/pcmC0D0c", mkmod!(a+rw)).ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        let device = match sound::first_device() {
            Some(device) if device.capture_stream().is_some() => device,
            _ => return Err(errno!(ENODEV, "no virtio-sound capture stream")),
        };
        if CAPTURE_IN_USE.swap(true, Ordering::AcqRel) {
            return Err(Error::new(Errno::EBUSY));
        }
        Ok(Box::new(SoundCaptureFile {
            io: Mutex::new(()),
            configured: AtomicBool::new(false),
            device,
            pcm: Mutex::new(PcmStream::new()),
        }))
    }
}

struct SoundCaptureFile {
    device: Arc<SoundDevice>,
    pcm: Mutex<PcmStream>,
    io: Mutex<()>,
    configured: AtomicBool,
}

impl Drop for SoundCaptureFile {
    fn drop(&mut self) {
        let _ = self.release();
        CAPTURE_IN_USE.store(false, Ordering::Release);
    }
}

impl SoundCaptureFile {
    fn stream_id(&self) -> Result<u32> {
        self.device
            .capture_stream()
            .ok_or_else(|| errno!(ENODEV, "no capture stream"))
    }

    fn release(&self) -> Result<()> {
        if self.configured.swap(false, Ordering::AcqRel) {
            let sid = self.stream_id()?;
            let _ = self.stop_device();
            self.device.stream_cmd(sid, sound::R_PCM_RELEASE)?;
        }
        Ok(())
    }

    fn prepare_device(&self) -> Result<()> {
        self.release()?;
        let sid = self.stream_id()?;
        self.device.set_stream_params(
            sid,
            DEV_CHANNELS as u8,
            sound::FMT_S16,
            sound::RATE_48000,
            DEV_BUFFER_BYTES,
            DEV_PERIOD_BYTES,
        )?;
        self.configured.store(true, Ordering::Release);
        self.device.stream_cmd(sid, sound::R_PCM_PREPARE)?;
        self.pcm.lock().on_prepare();
        Ok(())
    }

    fn start_device(&self) -> Result<()> {
        if !self.configured.load(Ordering::Acquire) {
            return Err(Error::new(Errno::EBADFD));
        }
        let sid = self.stream_id()?;
        let mut pcm = self.pcm.lock();
        if pcm.is_started() {
            return Ok(());
        }
        self.device.stream_cmd(sid, sound::R_PCM_START)?;
        pcm.on_start();
        Ok(())
    }

    fn stop_device(&self) -> Result<()> {
        let sid = self.stream_id()?;
        let mut pcm = self.pcm.lock();
        if !pcm.is_started() {
            pcm.on_stop();
            return Ok(());
        }
        self.device.stream_cmd(sid, sound::R_PCM_STOP)?;
        pcm.on_stop();
        Ok(())
    }

    fn readi(&self, mut xferi: SndXferi, arg: usize) -> Result<()> {
        if !self.configured.load(Ordering::Acquire) {
            return Err(Error::new(Errno::EBADFD));
        }
        self.start_device()?;
        let frames = (xferi.frames as usize).min(DEV_BUFFER_FRAMES as usize);
        let len = frames * 4;
        if len == 0 {
            xferi.result = 0;
            current_userspace!().write_val(arg, &xferi.result)?;
            return Ok(());
        }
        let mut data = vec![0u8; len];
        let mut total = 0usize;
        while total < len {
            let n = self.device.read_bytes(&mut data[total..])?;
            if n == 0 {
                break;
            }
            total += n;
        }
        current_userspace!().write_bytes(xferi.buf as usize, &data[..total])?;
        let frames_read = total / 4;
        self.pcm.lock().advance(frames_read as u64);
        xferi.result = frames_read as i64;
        current_userspace!().write_val(arg, &xferi.result)?;
        Ok(())
    }
}

impl Pollable for SoundCaptureFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & IoEvents::IN
    }
}

impl FileOps for SoundCaptureFile {
    fn read_at(
        &self,
        _offset: usize,
        writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let _guard = self.io.lock();
        let len = writer.avail() & !3;
        if len == 0 {
            return Ok(0);
        }
        if !self.configured.load(Ordering::Acquire) {
            self.prepare_device()?;
        }
        self.start_device()?;
        let mut buf = vec![0u8; len.min(DEV_BUFFER_BYTES as usize)];
        let n = self.device.read_bytes(&mut buf)?;
        writer.write_fallible(&mut VmReader::from(&buf[..n]))?;
        self.pcm.lock().advance((n / 4) as u64);
        Ok(n)
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EOPNOTSUPP, "cannot write to PCM capture stream"))
    }
}

impl PerOpenFileOps for SoundCaptureFile {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        use ioctl_defs::*;

        let _guard = self.io.lock();
        dispatch_ioctl!(match raw_ioctl {
            cmd @ Pversion => {
                cmd.write(&SNDRV_PCM_VERSION)?;
                Ok(0)
            }
            cmd @ Info => {
                let info = self
                    .pcm
                    .lock()
                    .build_info_for_stream(SNDRV_PCM_STREAM_CAPTURE, &VIRTIO_AUDIO_META);
                cmd.write(&info)?;
                Ok(0)
            }
            Tstamp | Ttstamp | UserPversion => {
                Ok(0)
            }
            cmd @ HwRefine => {
                let input = cmd.read()?;
                let out = PcmStream::new().refine_hw_params(&input)?;
                cmd.write(&out)?;
                Ok(0)
            }
            cmd @ HwParams => {
                let input = cmd.read()?;
                let out = self.pcm.lock().apply_hw_params(&input)?;
                cmd.write(&out)?;
                Ok(0)
            }
            _cmd @ HwFree => {
                self.release()?;
                self.pcm.lock().hw_free();
                Ok(0)
            }
            cmd @ SwParams => {
                let sw = cmd.read()?;
                cmd.write(&sw)?;
                Ok(0)
            }
            cmd @ Status => {
                let status = self.pcm.lock().build_status();
                cmd.write(&status)?;
                Ok(0)
            }
            cmd @ StatusExt => {
                let _ = cmd.read()?;
                let status = {
                    let mut pcm = self.pcm.lock();
                    pcm.update_hw_ptr_from_clock();
                    pcm.build_status()
                };
                cmd.write(&status)?;
                Ok(0)
            }
            _cmd @ Hwsync => {
                self.pcm.lock().update_hw_ptr_from_clock();
                Ok(0)
            }
            cmd @ Delay => {
                let delay = {
                    let mut pcm = self.pcm.lock();
                    pcm.update_hw_ptr_from_clock();
                    pcm.delay_frames()
                };
                cmd.write(&delay)?;
                Ok(0)
            }
            _cmd @ Prepare => {
                self.prepare_device()?;
                Ok(0)
            }
            _cmd @ Reset => {
                self.pcm.lock().on_reset();
                Ok(0)
            }
            _cmd @ Start => {
                self.start_device()?;
                Ok(0)
            }
            Drop | Drain => {
                self.stop_device()?;
                Ok(0)
            }
            _cmd @ ReadiFrames => {
                let xferi: SndXferi = current_userspace!().read_val(raw_ioctl.arg())?;
                self.readi(xferi, raw_ioctl.arg())?;
                Ok(0)
            }
            cmd @ SyncPtr => {
                let mut sync_ptr = cmd.read()?;
                sync_ptr.status = self.pcm.lock().build_mmap_status();
                cmd.write(&sync_ptr)?;
                Ok(0)
            }
            _ => {
                Err(errno!(ENOTTY, "unknown ALSA PCM capture ioctl"))
            }
        })
    }
}

/// Returns `true` when the ALSA playback card (`card 0`) is present.
pub(crate) fn has_sound_card() -> bool {
    current_device().is_some()
}

/// Returns the short ALSA card identifier for `/proc/asound/cards`.
pub(crate) fn sound_card_name() -> &'static str {
    current_card_metadata().proc_card_name
}

/// Returns `true` when the ALSA capture stream (`pcmC0D0c`) is present.
pub(crate) fn has_capture_stream() -> bool {
    sound::first_device()
        .and_then(|d| d.capture_stream())
        .is_some()
}

struct SoundClass;

impl Class for SoundClass {
    const NAME: &'static str = "sound";
    type Device = &'static str;

    fn devnode(&self, _dev: &ClassDevice<Self>) -> Option<DevNode> {
        None
    }

    fn dev_attrs(&self) -> &'static [Attr<ClassDevice<Self>>] {
        &[]
    }

    fn append_uevent_vars(
        &self,
        dev: &ClassDevice<Self>,
        vars: &mut UeventVars,
    ) -> aster_device::common::Result<()> {
        vars.add("DEVNAME", dev.payload())
    }
}

pub(super) fn init_in_first_kthread() {
    if has_sound_card() {
        let pcm = SoundPcmDevice::new();
        let ctl = SoundControlDevice::new();
        let pcm_id = pcm.id();
        let ctl_id = ctl.id();
        char::register(pcm).unwrap();
        char::register(ctl).unwrap();

        if let Ok(sound_class) = class::register(SoundClass) {
            let ctl_sys = ClassDevice::builder(&sound_class, "controlC0", "snd/controlC0")
                .devnum(DevNum::char(ctl_id))
                .build();
            let _ = aster_device::add_device(&ctl_sys);

            let pcm_sys = ClassDevice::builder(&sound_class, "pcmC0D0p", "snd/pcmC0D0p")
                .devnum(DevNum::char(pcm_id))
                .build();
            let _ = aster_device::add_device(&pcm_sys);

            if has_capture_stream() {
                let cap = SoundCaptureDevice::new();
                let cap_id = cap.id();
                char::register(cap).unwrap();
                let cap_sys = ClassDevice::builder(&sound_class, "pcmC0D0c", "snd/pcmC0D0c")
                    .devnum(DevNum::char(cap_id))
                    .build();
                let _ = aster_device::add_device(&cap_sys);
            }
        }
    }
}

#[cfg(ktest)]
mod mixer_tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn playback_mixer_concurrent_saturating_mix() {
        let mut mixer = PlaybackMixer::new();
        let s0 = mixer.alloc_slot().unwrap();
        let s1 = mixer.alloc_slot().unwrap();
        assert_eq!(mixer.active_open_count(), 2);

        // Pre-queue one stereo frame on stream 0: L=+20000, R=-25000.
        let mut f0 = [0u8; 4];
        f0[0..2].copy_from_slice(&20_000i16.to_le_bytes());
        f0[2..4].copy_from_slice(&(-25_000i16).to_le_bytes());
        mixer.slots[s0].as_mut().unwrap().extend(&f0);

        // Submit one stereo frame on stream 1: L=+20000 (saturates to 32767),
        // R=-20000 (saturates to -32768).
        let mut f1 = [0u8; 4];
        f1[0..2].copy_from_slice(&20_000i16.to_le_bytes());
        f1[2..4].copy_from_slice(&(-20_000i16).to_le_bytes());
        let mixed = mixer.push_and_mix(s1, &f1);
        assert_eq!(mixed.len(), 4);
        assert_eq!(i16::from_le_bytes([mixed[0], mixed[1]]), i16::MAX);
        assert_eq!(i16::from_le_bytes([mixed[2], mixed[3]]), i16::MIN);

        mixer.free_slot(s0);
        mixer.free_slot(s1);
        assert_eq!(mixer.active_open_count(), 0);
    }
}

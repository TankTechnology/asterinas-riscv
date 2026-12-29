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
                DEV_BUFFER_BYTES, DEV_BUFFER_FRAMES, DEV_CHANNELS, DEV_PERIOD_BYTES, PcmStream,
                SNDRV_PCM_VERSION, SndPcmChannelInfo, SndXferi, ioctl_defs,
            },
        },
    },
    dispatch_ioctl,
    events::IoEvents,
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{PerOpenFileOps, StatusFlags},
        vfs::{inode::FileOps, path::Path},
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    util::ioctl::RawIoctl,
};

static IN_USE: AtomicBool = AtomicBool::new(false);
const PCM_PLAYBACK_MINOR: u32 = 116;
const CONTROL_MINOR: u32 = 0;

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
        DevtmpfsNodeMeta::new("snd/pcmC0D0p").ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        let device = match current_device() {
            Some(device) => device,
            None => return Err(errno!(ENODEV, "no virtio-sound device")),
        };
        if IN_USE.swap(true, Ordering::AcqRel) {
            return Err(Error::new(Errno::EBUSY));
        }
        Ok(Box::new(SoundPcmFile {
            io: Mutex::new(()),
            configured: AtomicBool::new(false),
            device,
            pcm: Mutex::new(PcmStream::new()),
        }))
    }
}

/// A file handle opened from `/dev/snd/pcmC0D0p`.
struct SoundPcmFile {
    device: Arc<SoundDevice>,
    pcm: Mutex<PcmStream>,
    io: Mutex<()>,
    configured: AtomicBool,
}

impl Drop for SoundPcmFile {
    fn drop(&mut self) {
        let _ = self.release();
        IN_USE.store(false, Ordering::Release);
    }
}
impl SoundPcmFile {
    fn release(&self) -> Result<()> {
        if self.configured.swap(false, Ordering::AcqRel) {
            let _ = self.stop_device();
            self.device.release()?;
        }
        Ok(())
    }
    /// Runs the `PREPARE` handshake: parameterize + prepare the stream.
    fn prepare_device(&self) -> Result<()> {
        self.release()?;
        self.device.set_params(
            DEV_CHANNELS as u8,
            sound::FMT_S16,
            sound::RATE_48000,
            DEV_BUFFER_BYTES,
            DEV_PERIOD_BYTES,
        )?;
        self.configured.store(true, Ordering::Release);
        self.device.prepare()?;
        self.pcm.lock().on_prepare();
        Ok(())
    }

    /// Runs the `START` handshake (idempotent).
    fn start_device(&self) -> Result<()> {
        if !self.configured.load(Ordering::Acquire) {
            return Err(Error::new(Errno::EBADFD));
        }
        let mut pcm = self.pcm.lock();
        if pcm.is_started() {
            return Ok(());
        }
        self.device.start()?;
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
        self.device.stop()?;
        pcm.on_stop();
        Ok(())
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
        let (frame_bytes, buffer_frames) = {
            let pcm = self.pcm.lock();
            let params = pcm.params();
            let fb = params
                .map(|p| (p.channels * 2) as usize) // S16 = 2 bytes/sample
                .unwrap_or((DEV_CHANNELS * 2) as usize);
            let bf = params
                .map(|p| p.buffer_frames as usize)
                .unwrap_or(DEV_BUFFER_FRAMES as usize);
            (fb, bf)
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
        let mut data = vec![0u8; len];
        current_userspace!().read_bytes(xferi.buf as usize, &mut data)?;
        control::apply_volume_s16le(&mut data);

        let mut total_bytes = 0usize;
        while total_bytes < len {
            let copied = self.device.write_bytes(&data[total_bytes..])?;
            if copied == 0 {
                break;
            }
            total_bytes += copied;
        }

        let frames_written = total_bytes / frame_bytes;
        self.pcm.lock().advance(frames_written as u64);
        xferi.result = frames_written as i64;
        current_userspace!().write_val(arg, &xferi.result)?;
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

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        use ioctl_defs::*;

        let _guard = self.io.lock();
        dispatch_ioctl!(match raw_ioctl {
            cmd @ Pversion => {
                cmd.write(&SNDRV_PCM_VERSION)?;
                Ok(0)
            }
            cmd @ Info => {
                let info = self.pcm.lock().build_info();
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
                let out = PcmStream::new().apply_hw_params(&input)?;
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
                let status = self.pcm.lock().build_status();
                cmd.write(&status)?;
                Ok(0)
            }
            _cmd @ Hwsync => {
                Ok(0)
            }
            cmd @ Delay => {
                cmd.write(&0i64)?;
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
            cmd @ WriteiFrames => {
                let xferi = cmd.read()?;
                self.writei(xferi, raw_ioctl.arg())?;
                Ok(0)
            }
            cmd @ SyncPtr => {
                // libasound pushes its `appl_ptr` and pulls back `state`/`hw_ptr`.
                // Playback is synchronous (hw_ptr advances in `writei`), so the
                // app's `appl_ptr` is informational; we just report our tracked
                // position.
                let mut sync_ptr = cmd.read()?;
                sync_ptr.status = self.pcm.lock().build_mmap_status();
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
        DevtmpfsNodeMeta::new("snd/controlC0").ok()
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
                cmd.write(&control::build_card_info())?;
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
                if req.device != 0
                    || req.stream != crate::device::snd::pcm::SNDRV_PCM_STREAM_PLAYBACK
                {
                    return Err(errno!(ENOENT, "no matching ALSA PCM subdevice"));
                }
                let info = PcmStream::new().build_info();
                cmd.write(&info)?;
                Ok(0)
            }
            _cmd @ SubscribeEvents => {
                // We generate no events; accept the subscription as a no-op.
                Ok(0)
            }
            _ => return Err(errno!(ENOTTY, "unknown ALSA control ioctl")),
        })
    }
}

fn current_device() -> Option<Arc<SoundDevice>> {
    sound::first_device()
}

/// Returns `true` when the ALSA playback card (`card 0`) is present.
pub(crate) fn has_sound_card() -> bool {
    sound::first_device()
        .and_then(|d| d.playback_stream())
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
    if sound::first_device()
        .and_then(|d| d.playback_stream())
        .is_some()
    {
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
        }
    }
}

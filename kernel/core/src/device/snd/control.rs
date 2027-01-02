// SPDX-License-Identifier: MPL-2.0

//! ALSA control & software mixer ioctl ABI.
//!
//! Exposes `CARD_INFO`, `PCM_NEXT_DEVICE`, `PCM_INFO`, and a stereo software
//! mixer (`Master Playback Volume` 0..100 + `Master Playback Switch` mute) so
//! `aplay -l`, `amixer`, PulseAudio, PipeWire, and desktop applications can
//! discover and control audio playback seamlessly.

use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::prelude::*;

pub(crate) const SNDRV_CTL_ELEM_IFACE_MIXER: i32 = 2;
pub(crate) const SNDRV_CTL_ELEM_TYPE_BOOLEAN: i32 = 1;
pub(crate) const SNDRV_CTL_ELEM_TYPE_INTEGER: i32 = 2;
pub(crate) const SNDRV_CTL_ELEM_ACCESS_READWRITE: u32 = 0x3;

pub(crate) const ELEM_NUMID_MASTER_VOLUME: u32 = 1;
pub(crate) const ELEM_NUMID_MASTER_SWITCH: u32 = 2;
pub(crate) const ELEM_NUMID_HDMI_SWITCH: u32 = 3;
pub(crate) const ELEM_NUMID_HEADPHONE_SWITCH: u32 = 4;
pub(crate) const ELEM_COUNT: u32 = 4;

const MASTER_VOLUME_NAME: &[u8] = b"Master Playback Volume";
const MASTER_SWITCH_NAME: &[u8] = b"Master Playback Switch";
const HDMI_SWITCH_NAME: &[u8] = b"HDMI Playback Switch";
const HEADPHONE_SWITCH_NAME: &[u8] = b"Headphone Playback Switch";

static MASTER_VOL_L: AtomicU8 = AtomicU8::new(100);
static MASTER_VOL_R: AtomicU8 = AtomicU8::new(100);
static MASTER_UNMUTED: AtomicBool = AtomicBool::new(true);
static HDMI_ENABLED: AtomicBool = AtomicBool::new(true);
static HEADPHONE_ENABLED: AtomicBool = AtomicBool::new(true);

/// Returns whether HDMI audio playback routing is enabled.
#[cfg_attr(not(target_arch = "riscv64"), allow(dead_code))]
pub(crate) fn hdmi_enabled() -> bool {
    HDMI_ENABLED.load(Ordering::Relaxed)
}

/// Returns whether 3.5mm headphone / analog playback routing is enabled.
pub(crate) fn headphone_enabled() -> bool {
    HEADPHONE_ENABLED.load(Ordering::Relaxed)
}

/// Applies the current stereo Master Volume and Mute state to interleaved
/// S16_LE stereo PCM bytes in place.
pub(crate) fn apply_volume_s16le(pcm_bytes: &mut [u8]) {
    if !MASTER_UNMUTED.load(Ordering::Relaxed) {
        pcm_bytes.fill(0);
        return;
    }
    let vl = MASTER_VOL_L.load(Ordering::Relaxed) as i32;
    let vr = MASTER_VOL_R.load(Ordering::Relaxed) as i32;
    if vl == 100 && vr == 100 {
        return;
    }
    for frame in pcm_bytes.chunks_exact_mut(4) {
        let l = i16::from_le_bytes([frame[0], frame[1]]) as i32;
        let r = i16::from_le_bytes([frame[2], frame[3]]) as i32;
        let sl = ((l * vl) / 100).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let sr = ((r * vr) / 100).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        frame[0..2].copy_from_slice(&sl.to_le_bytes());
        frame[2..4].copy_from_slice(&sr.to_le_bytes());
    }
}

/// `struct snd_ctl_elem_id` (64 bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndCtlElemId {
    pub numid: u32,
    pub iface: i32,
    pub device: u32,
    pub subdevice: u32,
    pub name: [u8; 44],
    pub index: u32,
}

/// `struct snd_ctl_elem_list` (80 bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndCtlElemList {
    pub offset: u32,
    pub space: u32,
    pub used: u32,
    pub count: u32,
    pub pids: u64,
    pub reserved: [u8; 50],
    pub _pad: [u8; 6],
}

/// `struct snd_ctl_elem_info` (272 bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndCtlElemInfo {
    pub id: SndCtlElemId,
    pub type_: i32,
    pub access: u32,
    pub count: u32,
    pub owner: i32,
    pub value: [u8; 128],
    pub dimen: [u16; 4],
    pub reserved: [u8; 56],
}

/// `struct snd_ctl_elem_value` (1224 bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndCtlElemValue {
    pub id: SndCtlElemId,
    pub indirect: u32,
    pub _pad: u32,
    pub value: [i64; 128],
    pub reserved: [u8; 128],
}

const _: () = {
    assert!(size_of::<SndCtlElemId>() == 64);
    assert!(size_of::<SndCtlElemList>() == 80);
    assert!(size_of::<SndCtlElemInfo>() == 272);
    assert!(size_of::<SndCtlElemValue>() == 1224);
};

pub(crate) fn elem_id_for(numid: u32) -> Option<SndCtlElemId> {
    let name_bytes = match numid {
        ELEM_NUMID_MASTER_VOLUME => MASTER_VOLUME_NAME,
        ELEM_NUMID_MASTER_SWITCH => MASTER_SWITCH_NAME,
        ELEM_NUMID_HDMI_SWITCH => HDMI_SWITCH_NAME,
        ELEM_NUMID_HEADPHONE_SWITCH => HEADPHONE_SWITCH_NAME,
        _ => return None,
    };
    let mut id = SndCtlElemId::new_zeroed();
    id.numid = numid;
    id.iface = SNDRV_CTL_ELEM_IFACE_MIXER;
    id.name[..name_bytes.len()].copy_from_slice(name_bytes);
    Some(id)
}

pub(crate) fn resolve_numid(id: &SndCtlElemId) -> Option<u32> {
    if id.numid != 0 {
        return match id.numid {
            ELEM_NUMID_MASTER_VOLUME
            | ELEM_NUMID_MASTER_SWITCH
            | ELEM_NUMID_HDMI_SWITCH
            | ELEM_NUMID_HEADPHONE_SWITCH => Some(id.numid),
            _ => None,
        };
    }
    let nul = id
        .name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(id.name.len());
    let name = &id.name[..nul];
    if name == MASTER_VOLUME_NAME {
        Some(ELEM_NUMID_MASTER_VOLUME)
    } else if name == MASTER_SWITCH_NAME {
        Some(ELEM_NUMID_MASTER_SWITCH)
    } else if name == HDMI_SWITCH_NAME {
        Some(ELEM_NUMID_HDMI_SWITCH)
    } else if name == HEADPHONE_SWITCH_NAME {
        Some(ELEM_NUMID_HEADPHONE_SWITCH)
    } else {
        None
    }
}

pub(crate) fn build_elem_info(numid: u32) -> Option<SndCtlElemInfo> {
    let id = elem_id_for(numid)?;
    let mut info = SndCtlElemInfo::new_zeroed();
    info.id = id;
    info.access = SNDRV_CTL_ELEM_ACCESS_READWRITE;
    info.owner = -1;
    match numid {
        ELEM_NUMID_MASTER_VOLUME => {
            info.type_ = SNDRV_CTL_ELEM_TYPE_INTEGER;
            info.count = 2;
            info.value[0..8].copy_from_slice(&0i64.to_le_bytes()); // min = 0
            info.value[8..16].copy_from_slice(&100i64.to_le_bytes()); // max = 100
            info.value[16..24].copy_from_slice(&1i64.to_le_bytes()); // step = 1
        }
        ELEM_NUMID_MASTER_SWITCH | ELEM_NUMID_HDMI_SWITCH | ELEM_NUMID_HEADPHONE_SWITCH => {
            info.type_ = SNDRV_CTL_ELEM_TYPE_BOOLEAN;
            info.count = 1;
        }
        _ => return None,
    }
    Some(info)
}

pub(crate) fn read_elem_value(numid: u32) -> Option<SndCtlElemValue> {
    let id = elem_id_for(numid)?;
    let mut val = SndCtlElemValue::new_zeroed();
    val.id = id;
    match numid {
        ELEM_NUMID_MASTER_VOLUME => {
            val.value[0] = MASTER_VOL_L.load(Ordering::Relaxed) as i64;
            val.value[1] = MASTER_VOL_R.load(Ordering::Relaxed) as i64;
        }
        ELEM_NUMID_MASTER_SWITCH => {
            val.value[0] = i64::from(MASTER_UNMUTED.load(Ordering::Relaxed));
        }
        ELEM_NUMID_HDMI_SWITCH => {
            val.value[0] = i64::from(HDMI_ENABLED.load(Ordering::Relaxed));
        }
        ELEM_NUMID_HEADPHONE_SWITCH => {
            val.value[0] = i64::from(HEADPHONE_ENABLED.load(Ordering::Relaxed));
        }
        _ => return None,
    }
    Some(val)
}

/// Applies an `ELEM_WRITE` update. Returns `Ok(1)` if state changed, `Ok(0)` if unchanged.
pub(crate) fn write_elem_value(numid: u32, val: &SndCtlElemValue) -> Result<i32> {
    match numid {
        ELEM_NUMID_MASTER_VOLUME => {
            let l = val.value[0];
            let r = val.value[1];
            if !(0..=100).contains(&l) || !(0..=100).contains(&r) {
                return Err(errno!(
                    EINVAL,
                    "Master Playback Volume out of 0..=100 range"
                ));
            }
            let old_l = MASTER_VOL_L.swap(l as u8, Ordering::AcqRel);
            let old_r = MASTER_VOL_R.swap(r as u8, Ordering::AcqRel);
            Ok(i32::from(old_l != l as u8 || old_r != r as u8))
        }
        ELEM_NUMID_MASTER_SWITCH => {
            let on = val.value[0] != 0;
            let old = MASTER_UNMUTED.swap(on, Ordering::AcqRel);
            Ok(i32::from(old != on))
        }
        ELEM_NUMID_HDMI_SWITCH => {
            let on = val.value[0] != 0;
            let old = HDMI_ENABLED.swap(on, Ordering::AcqRel);
            Ok(i32::from(old != on))
        }
        ELEM_NUMID_HEADPHONE_SWITCH => {
            let on = val.value[0] != 0;
            let old = HEADPHONE_ENABLED.swap(on, Ordering::AcqRel);
            Ok(i32::from(old != on))
        }
        _ => Err(errno!(ENOENT, "unknown ALSA mixer element")),
    }
}

/// `struct snd_ctl_card_info` (376 bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct SndCtlCardInfo {
    pub card: i32,
    pub pad: i32,
    pub id: [u8; 16],
    pub driver: [u8; 16],
    pub name: [u8; 32],
    pub longname: [u8; 80],
    pub reserved_: [u8; 16],
    pub mixername: [u8; 80],
    pub components: [u8; 128],
}

/// The ALSA control protocol version we report (`SNDRV_PROTOCOL_VERSION(2, 0, 9)`).
pub(crate) const SNDRV_CTL_VERSION: i32 = 0x20009;

pub(crate) mod ioctl_defs {
    use super::{SndCtlCardInfo, SndCtlElemInfo, SndCtlElemList, SndCtlElemValue};
    use crate::{
        device::snd::pcm::SndPcmInfo,
        ioc,
        util::ioctl::{InData, InOutData, OutData},
    };

    // Reference: <https://elixir.bootlin.com/linux/v6.17/source/include/uapi/sound/asound.h#L1165-L1185>
    pub(crate) type Pversion = ioc!(SNDRV_CTL_IOCTL_PVERSION, b'U', 0x00, OutData<i32>);
    pub(crate) type CardInfo = ioc!(SNDRV_CTL_IOCTL_CARD_INFO, b'U', 0x01, OutData<SndCtlCardInfo>);
    pub(crate) type ElemList = ioc!(SNDRV_CTL_IOCTL_ELEM_LIST, b'U', 0x10, InOutData<SndCtlElemList>);
    pub(crate) type ElemInfo = ioc!(SNDRV_CTL_IOCTL_ELEM_INFO, b'U', 0x11, InOutData<SndCtlElemInfo>);
    pub(crate) type ElemRead = ioc!(SNDRV_CTL_IOCTL_ELEM_READ, b'U', 0x12, InOutData<SndCtlElemValue>);
    pub(crate) type ElemWrite = ioc!(SNDRV_CTL_IOCTL_ELEM_WRITE, b'U', 0x13, InOutData<SndCtlElemValue>);
    pub(crate) type PcmNextDevice = ioc!(SNDRV_CTL_IOCTL_PCM_NEXT_DEVICE, b'U', 0x30, OutData<i32>);
    pub(crate) type PcmInfo = ioc!(SNDRV_CTL_IOCTL_PCM_INFO, b'U', 0x31, InOutData<SndPcmInfo>);
    pub(crate) type PcmPreferSubdevice = ioc!(SNDRV_CTL_IOCTL_PCM_PREFER_SUBDEVICE, b'U', 0x32, InData<i32>);
    pub(crate) type SubscribeEvents = ioc!(SNDRV_CTL_IOCTL_SUBSCRIBE_EVENTS, b'U', 0x16, InOutData<i32>);
}

/// Builds the `SNDRV_CTL_IOCTL_CARD_INFO` reply for card 0 using the active
/// platform backend name (e.g., `virtio-sound` on QEMU or `eic7700-audio` on Megrez).
pub(crate) fn build_card_info(is_virtio: bool) -> SndCtlCardInfo {
    let mut info = SndCtlCardInfo::new_zeroed();
    info.card = 0;
    let (id, driver, name, longname): (&[u8], &[u8], &[u8], &[u8]) = if is_virtio {
        (
            b"virtio-sound",
            b"virtio-sound",
            b"Asterinas Virtio Sound",
            b"Asterinas virtio-sound",
        )
    } else {
        (
            b"eic7700-audio",
            b"eic7700-i2s",
            b"Asterinas EIC7700 Audio",
            b"Asterinas EIC7700 HDMI+Analog Audio",
        )
    };
    info.id[..id.len()].copy_from_slice(id);
    info.driver[..driver.len()].copy_from_slice(driver);
    info.name[..name.len()].copy_from_slice(name);
    info.longname[..longname.len()].copy_from_slice(longname);
    info
}

#[cfg(ktest)]
mod test {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn alsa_mixer_volume_and_mute() {
        // Save and restore global mixer state so tests stay hermetic.
        let saved_l = MASTER_VOL_L.load(Ordering::Relaxed);
        let saved_r = MASTER_VOL_R.load(Ordering::Relaxed);
        let saved_unmuted = MASTER_UNMUTED.load(Ordering::Relaxed);

        let mut val = SndCtlElemValue::new_zeroed();
        val.value[0] = 50;
        val.value[1] = 25;
        assert!(write_elem_value(ELEM_NUMID_MASTER_VOLUME, &val).is_ok());
        let readback = read_elem_value(ELEM_NUMID_MASTER_VOLUME).unwrap();
        assert_eq!(readback.value[0], 50);
        assert_eq!(readback.value[1], 25);

        // Out-of-range volume must fail with EINVAL.
        let mut bad = SndCtlElemValue::new_zeroed();
        bad.value[0] = 101;
        bad.value[1] = 50;
        assert!(write_elem_value(ELEM_NUMID_MASTER_VOLUME, &bad).is_err());

        // Stereo S16_LE scaling: L=50%, R=25%.
        let mut unmute = SndCtlElemValue::new_zeroed();
        unmute.value[0] = 1;
        assert!(write_elem_value(ELEM_NUMID_MASTER_SWITCH, &unmute).is_ok());

        let mut pcm = [0u8; 4];
        pcm[0..2].copy_from_slice(&1000i16.to_le_bytes());
        pcm[2..4].copy_from_slice(&(-2000i16).to_le_bytes());
        apply_volume_s16le(&mut pcm);
        assert_eq!(i16::from_le_bytes([pcm[0], pcm[1]]), 500);
        assert_eq!(i16::from_le_bytes([pcm[2], pcm[3]]), -500);

        // Mute zeroes all samples.
        let mut mute = SndCtlElemValue::new_zeroed();
        mute.value[0] = 0;
        assert!(write_elem_value(ELEM_NUMID_MASTER_SWITCH, &mute).is_ok());
        apply_volume_s16le(&mut pcm);
        assert_eq!(pcm, [0u8; 4]);

        // Name-based element resolution.
        let mut by_name = SndCtlElemId::new_zeroed();
        by_name.name[..MASTER_VOLUME_NAME.len()].copy_from_slice(MASTER_VOLUME_NAME);
        assert_eq!(resolve_numid(&by_name), Some(ELEM_NUMID_MASTER_VOLUME));

        // Restore state.
        MASTER_VOL_L.store(saved_l, Ordering::Relaxed);
        MASTER_VOL_R.store(saved_r, Ordering::Relaxed);
        MASTER_UNMUTED.store(saved_unmuted, Ordering::Relaxed);
    }
}

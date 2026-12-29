// SPDX-License-Identifier: MPL-2.0

//! Linux `/dev/net/tun` misc character device (`10:200`).

use aster_bigtcp::iface::InterfaceName;
use device_id::{DeviceId, MinorId};
use ostd::mm::VmIo;

use crate::{
    context::current_userspace,
    device::{Device, DeviceType, registry::char},
    events::IoEvents,
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{PerOpenFileOps, StatusFlags, mkmod},
        vfs::{inode::FileOps, path::Path},
    },
    net::tun::{self, TunDevice, TunMode},
    prelude::*,
    process::{
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable, Pollee},
    },
    util::{MultiRead, MultiWrite, VmReaderArray, VmWriterArray, ioctl::RawIoctl},
};

const TUN_MINOR: u32 = 200;

// Linux `include/uapi/linux/if_tun.h` flags.
const IFF_TUN: u16 = 0x0001;
const IFF_TAP: u16 = 0x0002;
const IFF_NO_PI: u16 = 0x1000;
const IFF_ONE_QUEUE: u16 = 0x2000;
const IFF_VNET_HDR: u16 = 0x4000;

const TUN_SUPPORTED_FEATURES: u32 = (IFF_TUN | IFF_TAP | IFF_NO_PI | IFF_ONE_QUEUE) as u32;

// Linux `include/uapi/linux/if_tun.h` ioctl command numbers.
const TUNSETIFF: u32 = 0x4004_54ca;
const TUNSETPERSIST: u32 = 0x4004_54cb;
const TUNSETOWNER: u32 = 0x4004_54cc;
const TUNSETGROUP: u32 = 0x4004_54ce;
const TUNGETFEATURES: u32 = 0x8004_54cf;
const TUNSETOFFLOAD: u32 = 0x4004_54d0;
const TUNGETIFF: u32 = 0x8004_54d2;
const TUNGETVNETHDRSZ: u32 = 0x8004_54d7;
const TUNSETVNETHDRSZ: u32 = 0x4004_54d8;
const TUNSETQUEUE: u32 = 0x4004_54d9;
const TUNSETVNETLE: u32 = 0x4004_54dc;
const TUNGETVNETLE: u32 = 0x8004_54dd;
const SIOCGIFHWADDR: u32 = 0x8927;
const SIOCSIFHWADDR: u32 = 0x8924;

const IFNAMSIZ: usize = 16;
const DEFAULT_VNET_HDR_SZ: usize = 10;
const MAX_VNET_HDR_SZ: usize = 64;
const PI_HDR_LEN: usize = 4;

#[repr(C)]
#[derive(Clone, Copy, Pod)]
struct TunIfReq {
    ifr_name: [u8; IFNAMSIZ],
    ifr_flags: u16,
    _pad: [u8; 22],
}

#[derive(Debug)]
struct TunCharDevice {
    id: DeviceId,
}

impl TunCharDevice {
    fn new() -> Arc<Self> {
        let major = super::MISC_MAJOR.get().unwrap().get();
        let minor = MinorId::new(TUN_MINOR);
        Arc::new(Self {
            id: DeviceId::new(major, minor),
        })
    }
}

impl Device for TunCharDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::with_mode("net/tun", mkmod!(a+rw)).ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(TunFile::new()))
    }
}

struct TunFileState {
    dev: Option<Arc<TunDevice>>,
    flags: u16,
    vnet_hdr_sz: usize,
    vnet_le: i32,
}

pub(crate) struct TunFile {
    pollee: Arc<Pollee>,
    state: Mutex<TunFileState>,
}

impl TunFile {
    fn new() -> Self {
        Self {
            pollee: Arc::new(Pollee::new()),
            state: Mutex::new(TunFileState {
                dev: None,
                flags: 0,
                vnet_hdr_sz: DEFAULT_VNET_HDR_SZ,
                vnet_le: 1,
            }),
        }
    }

    fn check_io_events(&self) -> IoEvents {
        let state = self.state.lock();
        let Some(dev) = &state.dev else {
            return IoEvents::ERR;
        };
        let mut events = IoEvents::OUT;
        if dev.can_read() {
            events |= IoEvents::IN;
        }
        events
    }

    fn try_read_once(&self, writer: &mut VmWriter) -> Result<usize> {
        let (dev, flags, vnet_hdr_sz) = {
            let state = self.state.lock();
            let dev = state
                .dev
                .clone()
                .ok_or_else(|| errno!(EBADFD, "TUN/TAP file is not attached"))?;
            (dev, state.flags, state.vnet_hdr_sz)
        };

        let Some(pkt) = dev.try_read_packet() else {
            return Err(errno!(EAGAIN, "no TUN/TAP packet available"));
        };

        let mut out = Vec::with_capacity(PI_HDR_LEN + vnet_hdr_sz + pkt.len());
        if (flags & IFF_NO_PI) == 0 {
            let proto: u16 = match dev.mode() {
                TunMode::Tap => {
                    if pkt.len() >= 14 {
                        u16::from_be_bytes([pkt[12], pkt[13]])
                    } else {
                        0x0800
                    }
                }
                TunMode::Tun => {
                    if !pkt.is_empty() && (pkt[0] >> 4) == 6 {
                        0x86dd
                    } else {
                        0x0800
                    }
                }
            };
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&proto.to_be_bytes());
        }
        if (flags & IFF_VNET_HDR) != 0 {
            out.resize(out.len() + vnet_hdr_sz, 0);
        }
        out.extend_from_slice(&pkt);

        let to_copy = out.len().min(writer.avail());
        writer.write_fallible(&mut VmReader::from(&out[..to_copy]))?;
        Ok(to_copy)
    }

    fn try_read_multi(&self, writers: &mut VmWriterArray<'_>) -> Result<usize> {
        let (dev, flags, vnet_hdr_sz) = {
            let state = self.state.lock();
            let dev = state
                .dev
                .clone()
                .ok_or_else(|| errno!(EBADFD, "TUN/TAP file is not attached"))?;
            (dev, state.flags, state.vnet_hdr_sz)
        };

        let Some(pkt) = dev.try_read_packet() else {
            return Err(errno!(EAGAIN, "no TUN/TAP packet available"));
        };

        let mut out = Vec::with_capacity(PI_HDR_LEN + vnet_hdr_sz + pkt.len());
        if (flags & IFF_NO_PI) == 0 {
            let proto: u16 = match dev.mode() {
                TunMode::Tap if pkt.len() >= 14 => u16::from_be_bytes([pkt[12], pkt[13]]),
                TunMode::Tun if !pkt.is_empty() && (pkt[0] >> 4) == 6 => 0x86dd,
                _ => 0x0800,
            };
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&proto.to_be_bytes());
        }
        if (flags & IFF_VNET_HDR) != 0 {
            out.resize(out.len() + vnet_hdr_sz, 0);
        }
        out.extend_from_slice(&pkt);

        let copied = writers.write(&mut VmReader::from(out.as_slice()))?;
        Ok(copied)
    }

    /// Reads one indivisible packet across scatter-gather iovecs (`readv`).
    pub(crate) fn read_multi(
        &self,
        writers: &mut VmWriterArray<'_>,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        if status_flags.contains(StatusFlags::O_NONBLOCK) {
            return self.try_read_multi(writers);
        }
        self.wait_events(IoEvents::IN, None, || self.try_read_multi(writers))
    }

    /// Writes one indivisible packet gathered from scatter-gather iovecs (`writev`).
    pub(crate) fn write_multi(&self, readers: &mut VmReaderArray<'_>) -> Result<usize> {
        let (dev, flags, vnet_hdr_sz) = {
            let state = self.state.lock();
            let dev = state
                .dev
                .clone()
                .ok_or_else(|| errno!(EBADFD, "TUN/TAP file is not attached"))?;
            (dev, state.flags, state.vnet_hdr_sz)
        };

        let total_len = readers.sum_lens();
        if total_len == 0 {
            return Ok(0);
        }
        let mut raw = vec![0u8; total_len];
        readers.read(&mut VmWriter::from(raw.as_mut_slice()))?;

        let mut offset = 0usize;
        if (flags & IFF_NO_PI) == 0 {
            if raw.len() < PI_HDR_LEN {
                return Err(errno!(EINVAL, "TUN/TAP packet shorter than PI header"));
            }
            offset += PI_HDR_LEN;
        }
        if (flags & IFF_VNET_HDR) != 0 {
            if raw.len() < offset + vnet_hdr_sz {
                return Err(errno!(EINVAL, "TUN/TAP packet shorter than vnet header"));
            }
            offset += vnet_hdr_sz;
        }

        let payload = &raw[offset..];
        if payload.is_empty() {
            return Err(errno!(EINVAL, "empty TUN/TAP packet payload"));
        }
        dev.inject_packet(payload)?;
        Ok(total_len)
    }
}

impl Drop for TunFile {
    fn drop(&mut self) {
        if let Some(dev) = self.state.lock().dev.take() {
            tun::detach(&dev);
        }
    }
}

impl Pollable for TunFile {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        self.pollee
            .poll_with(mask, poller, || self.check_io_events())
    }
}

impl FileOps for TunFile {
    fn read_at(
        &self,
        _offset: usize,
        writer: &mut VmWriter,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        if status_flags.contains(StatusFlags::O_NONBLOCK) {
            return self.try_read_once(writer);
        }
        self.wait_events(IoEvents::IN, None, || self.try_read_once(writer))
    }

    fn write_at(
        &self,
        _offset: usize,
        reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        let (dev, flags, vnet_hdr_sz) = {
            let state = self.state.lock();
            let dev = state
                .dev
                .clone()
                .ok_or_else(|| errno!(EBADFD, "TUN/TAP file is not attached"))?;
            (dev, state.flags, state.vnet_hdr_sz)
        };

        let total_len = reader.remain();
        if total_len == 0 {
            return Ok(0);
        }
        let mut raw = vec![0u8; total_len];
        reader.read_fallible(&mut VmWriter::from(raw.as_mut_slice()))?;

        let mut offset = 0usize;
        if (flags & IFF_NO_PI) == 0 {
            if raw.len() < PI_HDR_LEN {
                return Err(errno!(EINVAL, "TUN/TAP packet shorter than PI header"));
            }
            offset += PI_HDR_LEN;
        }
        if (flags & IFF_VNET_HDR) != 0 {
            if raw.len() < offset + vnet_hdr_sz {
                return Err(errno!(EINVAL, "TUN/TAP packet shorter than vnet header"));
            }
            offset += vnet_hdr_sz;
        }

        let payload = &raw[offset..];
        if payload.is_empty() {
            return Err(errno!(EINVAL, "empty TUN/TAP packet payload"));
        }
        dev.inject_packet(payload)?;
        Ok(total_len)
    }
}

impl PerOpenFileOps for TunFile {
    fn check_seekable(&self) -> Result<()> {
        Err(errno!(ESPIPE, "TUN/TAP device is not seekable"))
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        let cmd = raw_ioctl.cmd();
        let arg = raw_ioctl.arg();

        match cmd {
            TUNSETIFF => {
                let mut req = current_userspace!().read_val::<TunIfReq>(arg)?;
                let mode = match req.ifr_flags & (IFF_TUN | IFF_TAP) {
                    IFF_TUN => TunMode::Tun,
                    IFF_TAP => TunMode::Tap,
                    _ => return Err(errno!(EINVAL, "TUNSETIFF requires IFF_TUN or IFF_TAP")),
                };

                let req_name = parse_ifname(&req.ifr_name)?;
                let current_thread = current_thread!();
                let posix_thread = current_thread
                    .as_posix_thread()
                    .ok_or_else(|| errno!(EINVAL, "current thread is not a POSIX thread"))?;
                let net_ns = posix_thread
                    .ns_proxy()
                    .lock()
                    .as_ref()
                    .ok_or_else(|| errno!(EINVAL, "no network namespace"))?
                    .net_ns()
                    .clone();

                let mut state = self.state.lock();
                if state.dev.is_some() {
                    return Err(errno!(EINVAL, "TUN/TAP fd is already attached"));
                }

                let dev = tun::create_or_attach(&net_ns, req_name, mode, self.pollee.clone())?;
                write_ifname(&mut req.ifr_name, dev.name());
                state.dev = Some(dev);
                state.flags = req.ifr_flags;
                drop(state);

                current_userspace!().write_val(arg, &req)?;
                self.pollee.notify(IoEvents::OUT);
                Ok(0)
            }
            TUNGETIFF => {
                let state = self.state.lock();
                let dev = state
                    .dev
                    .as_ref()
                    .ok_or_else(|| errno!(EBADFD, "TUN/TAP file is not attached"))?;
                let mut req = TunIfReq {
                    ifr_name: [0; IFNAMSIZ],
                    ifr_flags: state.flags,
                    _pad: [0; 22],
                };
                write_ifname(&mut req.ifr_name, dev.name());
                drop(state);
                current_userspace!().write_val(arg, &req)?;
                Ok(0)
            }
            TUNSETPERSIST => {
                let state = self.state.lock();
                let dev = state
                    .dev
                    .as_ref()
                    .ok_or_else(|| errno!(EBADFD, "TUN/TAP file is not attached"))?;
                dev.set_persist(arg != 0);
                Ok(0)
            }
            TUNSETOWNER | TUNSETGROUP | TUNSETQUEUE => Ok(0),
            TUNSETOFFLOAD => {
                if arg == 0 {
                    Ok(0)
                } else {
                    Err(errno!(EINVAL, "TUN/TAP hardware offload is not supported"))
                }
            }
            TUNGETFEATURES => {
                current_userspace!().write_val(arg, &TUN_SUPPORTED_FEATURES)?;
                Ok(0)
            }
            TUNGETVNETHDRSZ => {
                let sz = self.state.lock().vnet_hdr_sz as i32;
                current_userspace!().write_val(arg, &sz)?;
                Ok(0)
            }
            TUNSETVNETHDRSZ => {
                let sz = current_userspace!().read_val::<i32>(arg)? as usize;
                if !(DEFAULT_VNET_HDR_SZ..=MAX_VNET_HDR_SZ).contains(&sz) {
                    return Err(errno!(EINVAL, "invalid vnet header size"));
                }
                self.state.lock().vnet_hdr_sz = sz;
                Ok(0)
            }
            TUNGETVNETLE => {
                let le = self.state.lock().vnet_le;
                current_userspace!().write_val(arg, &le)?;
                Ok(0)
            }
            TUNSETVNETLE => {
                let le = current_userspace!().read_val::<i32>(arg)?;
                self.state.lock().vnet_le = le;
                Ok(0)
            }
            SIOCGIFHWADDR => {
                let state = self.state.lock();
                let dev = state
                    .dev
                    .as_ref()
                    .ok_or_else(|| errno!(EBADFD, "TUN/TAP file is not attached"))?;
                let mac = dev.mac_addr().map(|m| m.0).unwrap_or([0; 6]);
                let mut req = current_userspace!().read_val::<TunIfReq>(arg)?;
                // `ifr_hwaddr`: sa_family = ARPHRD_ETHER (1), sa_data[0..6] = mac
                req.ifr_flags = 1;
                req._pad[0..6].copy_from_slice(&mac);
                drop(state);
                current_userspace!().write_val(arg, &req)?;
                Ok(0)
            }
            SIOCSIFHWADDR => Ok(0),
            _ => Err(errno!(ENOTTY, "unsupported TUN/TAP ioctl")),
        }
    }
}

fn parse_ifname(raw: &[u8; IFNAMSIZ]) -> Result<Option<InterfaceName>> {
    let nul_pos = raw.iter().position(|&b| b == 0).unwrap_or(IFNAMSIZ);
    if nul_pos == 0 {
        return Ok(None);
    }
    let name_str = core::str::from_utf8(&raw[..nul_pos])
        .map_err(|_| errno!(EINVAL, "invalid UTF-8 interface name"))?;
    if name_str.contains('%') {
        // Template like "tap%d" or "tun%d": auto-allocate.
        return Ok(None);
    }
    Ok(Some(InterfaceName::from_str_truncated(name_str)))
}

fn write_ifname(dst: &mut [u8; IFNAMSIZ], name: InterfaceName) {
    dst.fill(0);
    let bytes = name.as_bytes_with_nul();
    let len = bytes.len().min(IFNAMSIZ);
    dst[..len].copy_from_slice(&bytes[..len]);
}

pub(super) fn init_in_first_kthread() {
    let tun = TunCharDevice::new();
    char::register(tun).unwrap();
}

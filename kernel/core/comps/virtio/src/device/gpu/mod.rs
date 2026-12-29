// SPDX-License-Identifier: MPL-2.0

//! Virtio-GPU 2D device driver (VirtIO device ID 16).

pub mod device;

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};

use ostd::sync::SpinLock;
use spin::Once;

use self::device::GpuDevice;

pub(crate) const VQ_CONTROL: u16 = 0;

// Control command types (VirtIO 1.2, Section 5.7.6.7).
pub(crate) const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub(crate) const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub(crate) const CMD_RESOURCE_UNREF: u32 = 0x0102;
pub(crate) const CMD_SET_SCANOUT: u32 = 0x0103;
pub(crate) const CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub(crate) const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub(crate) const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;

// Response types.
pub(crate) const RESP_OK_NODATA: u32 = 0x1100;
pub(crate) const RESP_OK_DISPLAY_INFO: u32 = 0x1101;

// Pixel formats.
pub(crate) const FORMAT_B8G8R8X8_UNORM: u32 = 2;

pub(crate) const MAX_SCANOUTS: usize = 16;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct CtrlHdr {
    pub type_: u32,
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u8,
    pub padding: [u8; 3],
}

impl CtrlHdr {
    pub(crate) const fn with_type(type_: u32) -> Self {
        Self {
            type_,
            flags: 0,
            fence_id: 0,
            ctx_id: 0,
            ring_idx: 0,
            padding: [0; 3],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct DisplayOne {
    pub r: Rect,
    pub enabled: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct RespDisplayInfo {
    pub hdr: CtrlHdr,
    pub pmodes: [DisplayOne; MAX_SCANOUTS],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct ResourceCreate2d {
    pub hdr: CtrlHdr,
    pub resource_id: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct ResourceUnref {
    pub hdr: CtrlHdr,
    pub resource_id: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct SetScanout {
    pub hdr: CtrlHdr,
    pub r: Rect,
    pub scanout_id: u32,
    pub resource_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct ResourceFlush {
    pub hdr: CtrlHdr,
    pub r: Rect,
    pub resource_id: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct TransferToHost2d {
    pub hdr: CtrlHdr,
    pub r: Rect,
    pub offset: u64,
    pub resource_id: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct MemEntry {
    pub addr: u64,
    pub length: u32,
    pub padding: u32,
}

/// Combined `RESOURCE_ATTACH_BACKING` request with 1 contiguous `MemEntry`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct ResourceAttachBackingOne {
    pub hdr: CtrlHdr,
    pub resource_id: u32,
    pub nr_entries: u32,
    pub entry: MemEntry,
}

const _: () = {
    assert!(size_of::<CtrlHdr>() == 24);
    assert!(size_of::<RespDisplayInfo>() == 24 + 16 * 24);
    assert!(size_of::<ResourceAttachBackingOne>() == 24 + 8 + 16);
};

static GPU_DEVICES: Once<SpinLock<BTreeMap<String, Arc<GpuDevice>>>> = Once::new();

pub(crate) fn init() {
    GPU_DEVICES.call_once(|| SpinLock::new(BTreeMap::new()));
}

pub(crate) fn register_device(name: String, device: Arc<GpuDevice>) {
    GPU_DEVICES.get().unwrap().lock().insert(name, device);
}

/// Returns all registered virtio-gpu devices.
pub fn all_devices() -> Vec<(String, Arc<GpuDevice>)> {
    match GPU_DEVICES.get() {
        Some(map) => map
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        None => Vec::new(),
    }
}

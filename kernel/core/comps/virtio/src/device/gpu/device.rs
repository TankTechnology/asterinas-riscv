// SPDX-License-Identifier: MPL-2.0

//! VirtIO-GPU 2D device implementation.

use alloc::{format, sync::Arc, vec::Vec};
use core::{
    hint::spin_loop,
    sync::atomic::{AtomicUsize, Ordering},
};

use aster_util::mem_obj_slice::Slice;
use ostd::{
    Error,
    mm::{VmIo, dma::DmaStream},
    sync::SpinLock,
};

use super::{
    CMD_GET_DISPLAY_INFO, CMD_RESOURCE_ATTACH_BACKING, CMD_RESOURCE_CREATE_2D, CMD_RESOURCE_FLUSH,
    CMD_RESOURCE_UNREF, CMD_SET_SCANOUT, CMD_TRANSFER_TO_HOST_2D, CtrlHdr, FORMAT_B8G8R8X8_UNORM,
    MemEntry, RESP_OK_DISPLAY_INFO, RESP_OK_NODATA, Rect, ResourceAttachBackingOne,
    ResourceCreate2d, ResourceFlush, ResourceUnref, RespDisplayInfo, SetScanout, TransferToHost2d,
    VQ_CONTROL, register_device,
};
use crate::{device::VirtioDeviceError, queue::VirtQueue, transport::DeviceTransport};

const QUEUE_SIZE: u16 = 64;
const POLL_BUDGET: usize = 8_000_000;
const CTRL_REQ_OFFSET: usize = 0;
const CTRL_RESP_OFFSET: usize = 512;
const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 800;
const MAX_CACHED_RESOURCES: usize = 8;

static GPU_DEVICE_ID: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CachedResource {
    resource_id: u32,
    paddr: u64,
    size_bytes: u32,
    width: u32,
    height: u32,
}

struct GpuState {
    control_queue: VirtQueue,
    next_resource_id: u32,
    resources: Vec<CachedResource>,
    scanout_resource_id: Option<u32>,
}

/// A VirtIO-GPU 2D device instance.
pub struct GpuDevice {
    #[expect(dead_code)]
    transport: SpinLock<DeviceTransport>,
    state: SpinLock<GpuState>,
    control_buf: Arc<DmaStream>,
    width: u32,
    height: u32,
}

impl GpuDevice {
    pub(crate) fn negotiate_features(_features: u64) -> u64 {
        // 2D-only MVP: do not negotiate VIRGL or EDID yet.
        0
    }

    pub(crate) fn init(mut device_transport: DeviceTransport) -> Result<(), VirtioDeviceError> {
        let mut control_queue = VirtQueue::new(VQ_CONTROL, QUEUE_SIZE, device_transport.as_mut())?;
        let control_buf =
            Arc::new(DmaStream::alloc(1, false).map_err(VirtioDeviceError::ResourceAlloc)?);

        control_queue.disable_callback();
        device_transport.finish_init();

        let (width, height) = match query_display_info(&mut control_queue, &control_buf) {
            Ok((w, h)) if w > 0 && h > 0 => (w, h),
            _ => (DEFAULT_WIDTH, DEFAULT_HEIGHT),
        };

        ostd::info!("virtio-gpu: initialized 2D scanout {}x{}", width, height);

        let device = Arc::new(Self {
            transport: SpinLock::new(device_transport),
            state: SpinLock::new(GpuState {
                control_queue,
                next_resource_id: 1,
                resources: Vec::with_capacity(MAX_CACHED_RESOURCES),
                scanout_resource_id: None,
            }),
            control_buf,
            width,
            height,
        });

        register_device(
            format!(
                "virtio_gpu.{}",
                GPU_DEVICE_ID.fetch_add(1, Ordering::Relaxed)
            ),
            device,
        );
        Ok(())
    }

    /// Returns the primary scanout dimensions in pixels.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Presents a contiguous linear XRGB8888/BGRX8888 framebuffer on scanout 0.
    pub fn present_2d(
        &self,
        paddr: u64,
        size_bytes: u32,
        width: u32,
        height: u32,
    ) -> Result<(), Error> {
        self.present_2d_rect(paddr, size_bytes, width, height, 0, 0, width, height)
    }

    /// Presents a sub-rectangle of a contiguous linear XRGB8888/BGRX8888 framebuffer on scanout 0.
    ///
    /// Caches up to `MAX_CACHED_RESOURCES` host 2D resources keyed by `(paddr, size_bytes, width, height)`
    /// so double/triple-buffered page flips avoid recreating host resources on every frame, and only
    /// transfers/flushes the damaged rectangle.
    #[expect(clippy::too_many_arguments)]
    pub fn present_2d_rect(
        &self,
        paddr: u64,
        size_bytes: u32,
        width: u32,
        height: u32,
        rect_x: u32,
        rect_y: u32,
        rect_w: u32,
        rect_h: u32,
    ) -> Result<(), Error> {
        let mut state = self.state.lock();
        let full_rect = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let dirty_rect = Rect {
            x: rect_x,
            y: rect_y,
            width: rect_w,
            height: rect_h,
        };

        let resource_id = if let Some(pos) = state.resources.iter().position(|r| {
            r.paddr == paddr && r.size_bytes == size_bytes && r.width == width && r.height == height
        }) {
            let entry = state.resources.remove(pos);
            state.resources.push(entry);
            entry.resource_id
        } else {
            if state.resources.len() >= MAX_CACHED_RESOURCES {
                let evicted = state.resources.remove(0);
                if state.scanout_resource_id == Some(evicted.resource_id) {
                    state.scanout_resource_id = None;
                }
                let unref = ResourceUnref {
                    hdr: CtrlHdr::with_type(CMD_RESOURCE_UNREF),
                    resource_id: evicted.resource_id,
                    padding: 0,
                };
                let _ = send_nodata(&mut state.control_queue, &self.control_buf, &unref);
            }

            let new_id = state.next_resource_id;
            state.next_resource_id = state.next_resource_id.wrapping_add(1).max(1);

            let create = ResourceCreate2d {
                hdr: CtrlHdr::with_type(CMD_RESOURCE_CREATE_2D),
                resource_id: new_id,
                format: FORMAT_B8G8R8X8_UNORM,
                width,
                height,
            };
            send_nodata(&mut state.control_queue, &self.control_buf, &create)?;

            let attach = ResourceAttachBackingOne {
                hdr: CtrlHdr::with_type(CMD_RESOURCE_ATTACH_BACKING),
                resource_id: new_id,
                nr_entries: 1,
                entry: MemEntry {
                    addr: paddr,
                    length: size_bytes,
                    padding: 0,
                },
            };
            send_nodata(&mut state.control_queue, &self.control_buf, &attach)?;

            state.resources.push(CachedResource {
                resource_id: new_id,
                paddr,
                size_bytes,
                width,
                height,
            });
            new_id
        };

        if state.scanout_resource_id != Some(resource_id) {
            let scanout = SetScanout {
                hdr: CtrlHdr::with_type(CMD_SET_SCANOUT),
                r: full_rect,
                scanout_id: 0,
                resource_id,
            };
            send_nodata(&mut state.control_queue, &self.control_buf, &scanout)?;
            state.scanout_resource_id = Some(resource_id);
        }

        let offset = u64::from(rect_y) * u64::from(width) * 4 + u64::from(rect_x) * 4;
        let xfer = TransferToHost2d {
            hdr: CtrlHdr::with_type(CMD_TRANSFER_TO_HOST_2D),
            r: dirty_rect,
            offset,
            resource_id,
            padding: 0,
        };
        send_nodata(&mut state.control_queue, &self.control_buf, &xfer)?;

        let flush = ResourceFlush {
            hdr: CtrlHdr::with_type(CMD_RESOURCE_FLUSH),
            r: dirty_rect,
            resource_id,
            padding: 0,
        };
        send_nodata(&mut state.control_queue, &self.control_buf, &flush)?;
        Ok(())
    }
}

fn query_display_info(
    queue: &mut VirtQueue,
    buf: &Arc<DmaStream>,
) -> Result<(u32, u32), VirtioDeviceError> {
    let req = CtrlHdr::with_type(CMD_GET_DISPLAY_INFO);
    let resp: RespDisplayInfo = control_cmd(queue, buf, &req)?;
    if resp.hdr.type_ != RESP_OK_DISPLAY_INFO {
        return Err(VirtioDeviceError::UnsupportedConfig);
    }
    for pm in &resp.pmodes {
        if pm.enabled != 0 && pm.r.width > 0 && pm.r.height > 0 {
            return Ok((pm.r.width, pm.r.height));
        }
    }
    Ok((DEFAULT_WIDTH, DEFAULT_HEIGHT))
}

fn send_nodata<Req: ostd_pod::Pod>(
    queue: &mut VirtQueue,
    buf: &Arc<DmaStream>,
    req: &Req,
) -> Result<(), Error> {
    let resp: CtrlHdr = control_cmd(queue, buf, req).map_err(|_| Error::IoError)?;
    if resp.type_ != RESP_OK_NODATA {
        ostd::warn!("virtio-gpu command failed: resp type={:#x}", resp.type_);
        return Err(Error::IoError);
    }
    Ok(())
}

fn control_cmd<Req: ostd_pod::Pod, Resp: ostd_pod::Pod>(
    queue: &mut VirtQueue,
    buf: &Arc<DmaStream>,
    req: &Req,
) -> Result<Resp, VirtioDeviceError> {
    let req_len = size_of::<Req>();
    let resp_len = size_of::<Resp>();
    let req_slice = Slice::new(buf.clone(), CTRL_REQ_OFFSET..CTRL_REQ_OFFSET + req_len);
    req_slice.write_val(0, req).unwrap();
    req_slice.sync_to_device().unwrap();

    let resp_slice = Slice::new(buf.clone(), CTRL_RESP_OFFSET..CTRL_RESP_OFFSET + resp_len);
    queue
        .add_dma_bufs(&[&req_slice], &[&resp_slice])
        .map_err(|_| VirtioDeviceError::InvalidQueueArgs)?;
    if queue.should_notify() {
        queue.notify();
    }

    for _ in 0..POLL_BUDGET {
        if queue.can_pop() {
            let _ = queue.pop_used();
            resp_slice.sync_from_device().unwrap();
            let resp: Resp = resp_slice.read_val(0).unwrap();
            return Ok(resp);
        }
        spin_loop();
    }
    Err(VirtioDeviceError::UnsupportedConfig)
}

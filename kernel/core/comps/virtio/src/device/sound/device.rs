// SPDX-License-Identifier: MPL-2.0

//! Implements virtio-sound device instances (device ID 25).
//!
//! This MVP targets PCM playback: the control queue drives the PCM handshake
//! (`SET_PARAMS`/`PREPARE`/`START`), and the TX queue carries PCM frames to the
//! host audio backend. Capture (RX queue) and the event queue are left dormant
//! for now, mirroring the initial scope of the NixOS bring-up.

use alloc::{format, string::ToString, sync::Arc, vec::Vec};
use core::{
    hint::spin_loop,
    sync::atomic::{AtomicUsize, Ordering},
};

use aster_util::mem_obj_slice::Slice;
use ostd::{
    Error,
    mm::{
        Fallible, FallibleVmWrite, PAGE_SIZE, VmIo, VmReader, dma::DmaStream,
        io::util::HasVmReaderWriter,
    },
    sync::SpinLock,
};

use super::{
    D_INPUT, D_OUTPUT, R_PCM_INFO, R_PCM_PREPARE, R_PCM_SET_PARAMS, R_PCM_START, R_PCM_STOP, S_OK,
    VQ_CONTROL, VQ_RX, VQ_TX, VirtioSndHdr, VirtioSndPcmHdr, VirtioSndPcmInfo,
    VirtioSndPcmSetParams, VirtioSndPcmStatus, VirtioSndPcmXfer, VirtioSndQueryInfo,
    config::{SoundFeatures, VirtioSoundConfig},
};
use crate::{
    device::{VirtioDeviceError, sound::register_device},
    queue::VirtQueue,
    transport::DeviceTransport,
};

/// Number of descriptors per virtqueue.
const QUEUE_SIZE: u16 = 64;
// Even early boot (before timer interrupts) must have a finite polling budget.
const POLL_BUDGET: usize = 8_000_000;

/// Control-buffer layout: the request is written at the start of the page and
/// the response is read from a fixed offset, keeping the two areas disjoint.
const CTRL_REQ_OFFSET: usize = 0;
const CTRL_RESP_OFFSET: usize = 256;

/// TX-buffer layout (single page): `[xfer header][PCM data ... status]`.
const TX_XFER_OFFSET: usize = 0;
const TX_DATA_OFFSET: usize = size_of::<VirtioSndPcmXfer>();
const TX_STATUS_OFFSET: usize = PAGE_SIZE - size_of::<VirtioSndPcmStatus>();
const TX_DATA_CAP: usize = TX_STATUS_OFFSET - TX_DATA_OFFSET;

/// Metadata for a single PCM stream, discovered via `PCM_INFO`.
#[derive(Clone, Copy, Debug)]
pub struct StreamInfo {
    pub direction: u8,
    pub features: u32,
    pub formats: u64,
    pub rates: u64,
    pub channels_min: u8,
    pub channels_max: u8,
}

/// A virtio-sound device.
pub struct SoundDevice {
    /// Keeps the virtio transport alive for the device's lifetime. The control
    /// and TX queues borrow it during `init` and hold their own handles after
    /// `finish_init`, so this field is never read directly.
    #[expect(dead_code)]
    transport: SpinLock<DeviceTransport>,
    control_queue: SpinLock<VirtQueue>,
    tx_queue: SpinLock<VirtQueue>,
    rx_queue: SpinLock<VirtQueue>,
    control_buf: Arc<DmaStream>,
    tx_buf: Arc<DmaStream>,
    rx_buf: Arc<DmaStream>,
    streams: Vec<StreamInfo>,
    /// The stream id used for playback (`u32::MAX` when no output stream exists).
    playback_stream: u32,
    /// The stream id used for capture (`u32::MAX` when no input stream exists).
    capture_stream: u32,
}

impl SoundDevice {
    pub(crate) fn negotiate_features(features: u64) -> u64 {
        // We do not drive control elements, so clear `VIRTIO_SND_F_CTLS`.
        features & !SoundFeatures::VIRTIO_SND_F_CTLS.bits()
    }

    pub(crate) fn init(mut device_transport: DeviceTransport) -> Result<(), VirtioDeviceError> {
        let config_manager = VirtioSoundConfig::new_manager(device_transport.as_ref());
        let config = config_manager.read_config();
        ostd::debug!("virtio_snd_config = {:?}", config);

        let mut control_queue = VirtQueue::new(VQ_CONTROL, QUEUE_SIZE, device_transport.as_mut())?;
        let mut tx_queue = VirtQueue::new(VQ_TX, QUEUE_SIZE, device_transport.as_mut())?;
        let mut rx_queue = VirtQueue::new(VQ_RX, QUEUE_SIZE, device_transport.as_mut())?;

        let control_buf =
            Arc::new(DmaStream::alloc(1, false).map_err(VirtioDeviceError::ResourceAlloc)?);
        let tx_buf =
            Arc::new(DmaStream::alloc(1, false).map_err(VirtioDeviceError::ResourceAlloc)?);
        let rx_buf =
            Arc::new(DmaStream::alloc(1, false).map_err(VirtioDeviceError::ResourceAlloc)?);

        // Mark the device ready before issuing the first control request.
        control_queue.disable_callback();
        tx_queue.disable_callback();
        rx_queue.disable_callback();
        device_transport.finish_init();

        let streams = match query_streams(&mut control_queue, &control_buf, config.streams) {
            Ok(streams) => streams,
            Err(err) => {
                // DRIVER_OK was set. Do not return pages to the allocator while
                // the transport may still reference them.
                core::mem::forget((
                    device_transport,
                    control_queue,
                    tx_queue,
                    rx_queue,
                    control_buf,
                    tx_buf,
                    rx_buf,
                ));
                return Err(err);
            }
        };
        let playback_stream = streams
            .iter()
            .position(|s| {
                s.direction == D_OUTPUT
                    && s.channels_min <= 2
                    && s.channels_max >= 2
                    && s.formats & (1 << super::FMT_S16) != 0
                    && s.rates & (1 << super::RATE_48000) != 0
            })
            .map(|i| i as u32)
            .unwrap_or(u32::MAX);
        let capture_stream = streams
            .iter()
            .position(|s| {
                s.direction == D_INPUT
                    && s.channels_min <= 2
                    && s.channels_max >= 2
                    && s.formats & (1 << super::FMT_S16) != 0
                    && s.rates & (1 << super::RATE_48000) != 0
            })
            .map(|i| i as u32)
            .unwrap_or(u32::MAX);
        ostd::debug!(
            "virtio_snd: {} streams, playback={} capture={}",
            streams.len(),
            if playback_stream == u32::MAX {
                "none".to_string()
            } else {
                format!("{}", playback_stream)
            },
            if capture_stream == u32::MAX {
                "none".to_string()
            } else {
                format!("{}", capture_stream)
            }
        );

        let device = Arc::new(Self {
            transport: SpinLock::new(device_transport),
            control_queue: SpinLock::new(control_queue),
            tx_queue: SpinLock::new(tx_queue),
            rx_queue: SpinLock::new(rx_queue),
            control_buf,
            tx_buf,
            rx_buf,
            streams,
            playback_stream,
            capture_stream,
        });

        register_device(
            format!(
                "virtio_snd.{}",
                SOUND_DEVICE_ID.fetch_add(1, Ordering::Relaxed)
            ),
            device,
        );

        Ok(())
    }

    /// Returns the number of PCM streams exposed by the device.
    pub fn num_streams(&self) -> usize {
        self.streams.len()
    }

    /// Returns the playback stream id, or `None` when the device exposes no
    /// output stream.
    pub fn playback_stream(&self) -> Option<u32> {
        if self.playback_stream == u32::MAX {
            None
        } else {
            Some(self.playback_stream)
        }
    }

    /// Returns the capture stream id, or `None` when the device exposes no
    /// input stream.
    pub fn capture_stream(&self) -> Option<u32> {
        if self.capture_stream == u32::MAX {
            None
        } else {
            Some(self.capture_stream)
        }
    }

    /// Reads up to one RX message worth of captured PCM bytes into `dst`.
    pub fn read_bytes(&self, dst: &mut [u8]) -> Result<usize, Error> {
        let stream_id = match self.capture_stream() {
            Some(id) => id,
            None => return Err(Error::IoError),
        };
        let len = dst.len().min(TX_DATA_CAP) & !3;
        if len == 0 {
            return Ok(0);
        }

        let xfer_slice = Slice::new(
            self.rx_buf.clone(),
            TX_XFER_OFFSET..TX_XFER_OFFSET + size_of::<VirtioSndPcmXfer>(),
        );
        xfer_slice
            .write_val(0, &VirtioSndPcmXfer { stream_id })
            .unwrap();
        xfer_slice.sync_to_device().unwrap();

        let data_slice = Slice::new(self.rx_buf.clone(), TX_DATA_OFFSET..TX_DATA_OFFSET + len);
        let status_slice = Slice::new(
            self.rx_buf.clone(),
            TX_STATUS_OFFSET..TX_STATUS_OFFSET + size_of::<VirtioSndPcmStatus>(),
        );

        {
            let mut queue = self.rx_queue.lock();
            queue
                .add_dma_bufs(&[&xfer_slice], &[&data_slice, &status_slice])
                .expect("add rx queue buffers");
            if queue.should_notify() {
                queue.notify();
            }
        }

        for _ in 0..POLL_BUDGET {
            if self.rx_queue.lock().can_pop() {
                break;
            }
            spin_loop();
        }
        self.rx_queue
            .lock()
            .pop_used_with_min_bytes(size_of::<VirtioSndPcmStatus>())
            .map_err(|_| Error::IoError)?;

        status_slice.sync_from_device().unwrap();
        let status: VirtioSndPcmStatus = status_slice.read_val(0).unwrap();
        if status.status != S_OK {
            return Err(Error::IoError);
        }
        data_slice.sync_from_device().unwrap();
        data_slice.read_bytes(0, &mut dst[..len]).unwrap();
        Ok(len)
    }

    /// Parameterizes a specific stream (`VIRTIO_SND_R_PCM_SET_PARAMS`).
    pub fn set_stream_params(
        &self,
        stream_id: u32,
        channels: u8,
        format: u8,
        rate: u8,
        buffer_bytes: u32,
        period_bytes: u32,
    ) -> Result<(), Error> {
        let req = VirtioSndPcmSetParams {
            hdr: VirtioSndPcmHdr {
                hdr: VirtioSndHdr {
                    code: R_PCM_SET_PARAMS,
                },
                stream_id,
            },
            buffer_bytes,
            period_bytes,
            features: 0,
            channels,
            format,
            rate,
            padding: 0,
        };
        let mut queue = self.control_queue.lock();
        let code = control_cmd(&mut queue, &self.control_buf, &req, size_of::<u32>())
            .map_err(virtio_err)?;
        check_ok(code).map_err(virtio_err)
    }

    /// Sends a stream lifecycle control command (`PREPARE`/`START`/`STOP`/`RELEASE`).
    pub fn stream_cmd(&self, stream_id: u32, code: u32) -> Result<(), Error> {
        let req = pcm_hdr(code, stream_id);
        let mut queue = self.control_queue.lock();
        let status = control_cmd(&mut queue, &self.control_buf, &req, size_of::<u32>())
            .map_err(virtio_err)?;
        check_ok(status).map_err(virtio_err)
    }

    /// Writes up to one TX message worth of PCM frames and waits for the device
    /// to consume them. Returns the number of bytes consumed from `reader`.
    ///
    /// This does not negotiate or start the stream; the
    /// caller is expected to have driven `SET_PARAMS`/`PREPARE`/`START` already
    /// (the ALSA ioctl path).
    pub fn write_frames(&self, reader: &mut VmReader<'_, Fallible>) -> Result<usize, Error> {
        let stream_id = match self.playback_stream() {
            Some(id) => id,
            None => return Err(Error::IoError),
        };

        // Copy PCM frames into the DMA buffer, bounded so the data never
        // overwrites the status area at the end of the page.
        let len = {
            if self.tx_queue.lock().available_desc() != QUEUE_SIZE as usize {
                return Err(Error::IoError);
            }
            let mut writer = self.tx_buf.writer().unwrap();
            writer.skip(TX_DATA_OFFSET).limit(TX_DATA_CAP);
            writer.write_fallible(reader).map_err(|(err, _)| err)?
        };
        self.submit(stream_id, len)
    }

    /// Writes up to one TX message worth of PCM bytes from a kernel slice and
    /// waits for the device to consume them (the ALSA `writei` path, which has
    /// already copied the frames out of user space).
    pub fn write_bytes(&self, data: &[u8]) -> Result<usize, Error> {
        let stream_id = match self.playback_stream() {
            Some(id) => id,
            None => return Err(Error::IoError),
        };
        let data = &data[..data.len().min(TX_DATA_CAP)];
        let len = data.len();
        {
            if self.tx_queue.lock().available_desc() != QUEUE_SIZE as usize {
                return Err(Error::IoError);
            }
            let mut writer = self.tx_buf.writer().unwrap();
            writer.skip(TX_DATA_OFFSET).limit(TX_DATA_CAP);
            let mut reader = VmReader::from(data);
            writer.write(&mut reader);
        }
        self.submit(stream_id, len)
    }

    /// Submits `len` bytes (already staged in the TX DMA buffer at
    /// `TX_DATA_OFFSET`) to the playback stream and waits for completion.
    fn submit(&self, stream_id: u32, len: usize) -> Result<usize, Error> {
        if len == 0 {
            return Ok(0);
        }

        // Fill the xfer header and flush everything the device will read.
        let xfer_slice = Slice::new(self.tx_buf.clone(), TX_XFER_OFFSET..TX_DATA_OFFSET);
        xfer_slice
            .write_val(0, &VirtioSndPcmXfer { stream_id })
            .unwrap();
        self.tx_buf
            .sync_to_device(TX_XFER_OFFSET..TX_DATA_OFFSET + len)
            .unwrap();

        // Submit `[xfer header][PCM data]` as device-readable, `[status]` as
        // device-writable (matching Linux's 2-out + 1-in TX message layout).
        {
            let mut queue = self.tx_queue.lock();
            let xfer_slice = Slice::new(self.tx_buf.clone(), TX_XFER_OFFSET..TX_DATA_OFFSET);
            let data_slice = Slice::new(self.tx_buf.clone(), TX_DATA_OFFSET..TX_DATA_OFFSET + len);
            let status_slice = Slice::new(
                self.tx_buf.clone(),
                TX_STATUS_OFFSET..TX_STATUS_OFFSET + size_of::<VirtioSndPcmStatus>(),
            );
            queue
                .add_dma_bufs(&[&xfer_slice, &data_slice], &[&status_slice])
                .expect("add tx queue buffers");
            if queue.should_notify() {
                queue.notify();
            }
        }

        // Wait for the device to report the message as consumed.
        for _ in 0..POLL_BUDGET {
            if self.tx_queue.lock().can_pop() {
                break;
            }
            spin_loop();
        }
        self.tx_queue
            .lock()
            .pop_used_with_min_bytes(size_of::<VirtioSndPcmStatus>())
            .map_err(|_| Error::IoError)?;

        let status_slice = Slice::new(
            self.tx_buf.clone(),
            TX_STATUS_OFFSET..TX_STATUS_OFFSET + size_of::<VirtioSndPcmStatus>(),
        );
        status_slice.sync_from_device().unwrap();
        let status: VirtioSndPcmStatus = status_slice.read_val(0).unwrap();
        if status.status != S_OK {
            return Err(Error::IoError);
        }

        Ok(len)
    }

    /// Parameterizes the playback stream (`VIRTIO_SND_R_PCM_SET_PARAMS`).
    pub fn set_params(
        &self,
        channels: u8,
        format: u8,
        rate: u8,
        buffer_bytes: u32,
        period_bytes: u32,
    ) -> Result<(), Error> {
        let stream_id = match self.playback_stream() {
            Some(id) => id,
            None => return Err(Error::IoError),
        };
        let req = VirtioSndPcmSetParams {
            hdr: VirtioSndPcmHdr {
                hdr: VirtioSndHdr {
                    code: R_PCM_SET_PARAMS,
                },
                stream_id,
            },
            buffer_bytes,
            period_bytes,
            features: 0,
            channels,
            format,
            rate,
            padding: 0,
        };
        let mut queue = self.control_queue.lock();
        let code = control_cmd(&mut queue, &self.control_buf, &req, size_of::<u32>())
            .map_err(virtio_err)?;
        check_ok(code).map_err(virtio_err)
    }

    /// Prepares the playback stream (`VIRTIO_SND_R_PCM_PREPARE`).
    pub fn prepare(&self) -> Result<(), Error> {
        let stream_id = match self.playback_stream() {
            Some(id) => id,
            None => return Err(Error::IoError),
        };
        let req = pcm_hdr(R_PCM_PREPARE, stream_id);
        let mut queue = self.control_queue.lock();
        let code = control_cmd(&mut queue, &self.control_buf, &req, size_of::<u32>())
            .map_err(virtio_err)?;
        check_ok(code).map_err(virtio_err)
    }

    /// Starts the playback stream (`VIRTIO_SND_R_PCM_START`).
    pub fn start(&self) -> Result<(), Error> {
        let stream_id = match self.playback_stream() {
            Some(id) => id,
            None => return Err(Error::IoError),
        };
        let req = pcm_hdr(R_PCM_START, stream_id);
        let mut queue = self.control_queue.lock();
        let code = control_cmd(&mut queue, &self.control_buf, &req, size_of::<u32>())
            .map_err(virtio_err)?;
        check_ok(code).map_err(virtio_err)
    }

    /// Stops the playback stream (`VIRTIO_SND_R_PCM_STOP`).
    pub fn stop(&self) -> Result<(), Error> {
        let stream_id = match self.playback_stream() {
            Some(id) => id,
            None => return Err(Error::IoError),
        };
        let req = pcm_hdr(R_PCM_STOP, stream_id);
        let mut queue = self.control_queue.lock();
        let code = control_cmd(&mut queue, &self.control_buf, &req, size_of::<u32>())
            .map_err(virtio_err)?;
        check_ok(code).map_err(virtio_err)
    }

    /// Releases the playback stream (`VIRTIO_SND_R_PCM_RELEASE`).
    pub fn release(&self) -> Result<(), Error> {
        let stream_id = match self.playback_stream() {
            Some(id) => id,
            None => return Err(Error::IoError),
        };
        let req = pcm_hdr(super::R_PCM_RELEASE, stream_id);
        let mut queue = self.control_queue.lock();
        let code = control_cmd(&mut queue, &self.control_buf, &req, size_of::<u32>())
            .map_err(virtio_err)?;
        check_ok(code).map_err(virtio_err)
    }
}

fn pcm_hdr(code: u32, stream_id: u32) -> VirtioSndPcmHdr {
    VirtioSndPcmHdr {
        hdr: VirtioSndHdr { code },
        stream_id,
    }
}

fn check_ok(code: u32) -> Result<(), VirtioDeviceError> {
    if code == S_OK {
        Ok(())
    } else {
        ostd::warn!("virtio-sound control request failed: code = {:#x}", code);
        Err(VirtioDeviceError::UnsupportedConfig)
    }
}

fn virtio_err(e: VirtioDeviceError) -> Error {
    match e {
        VirtioDeviceError::ResourceAlloc(e) => e,
        _ => Error::IoError,
    }
}

/// Sends a control request and waits for the device to complete it, returning
/// the response status code.
fn control_cmd<T: ostd_pod::Pod>(
    queue: &mut VirtQueue,
    buf: &Arc<DmaStream>,
    req: &T,
    resp_len: usize,
) -> Result<u32, VirtioDeviceError> {
    let req_len = size_of::<T>();

    if queue.available_desc() != QUEUE_SIZE as usize {
        return Err(VirtioDeviceError::UnsupportedConfig);
    }
    let req_slice = Slice::new(buf.clone(), CTRL_REQ_OFFSET..CTRL_REQ_OFFSET + req_len);
    req_slice.write_val(0, req).unwrap();
    req_slice.sync_to_device().unwrap();

    let resp_slice = Slice::new(buf.clone(), CTRL_RESP_OFFSET..CTRL_RESP_OFFSET + resp_len);
    queue
        .add_dma_bufs(&[&req_slice], &[&resp_slice])
        .expect("add control queue buffers");
    if queue.should_notify() {
        queue.notify();
    }

    for _ in 0..POLL_BUDGET {
        if queue.can_pop() {
            break;
        }
        spin_loop();
    }
    queue
        .pop_used_with_min_bytes(resp_len)
        .map_err(|_| VirtioDeviceError::UnsupportedConfig)?;
    resp_slice.sync_from_device().unwrap();
    Ok(resp_slice.read_val::<u32>(0).unwrap())
}

/// Queries the `PCM_INFO` of every stream.
fn query_streams(
    queue: &mut VirtQueue,
    buf: &Arc<DmaStream>,
    num_streams: u32,
) -> Result<Vec<StreamInfo>, VirtioDeviceError> {
    let count = num_streams as usize;
    if count == 0 {
        return Ok(Vec::new());
    }

    let info_size = size_of::<VirtioSndPcmInfo>();
    if count > (PAGE_SIZE - CTRL_RESP_OFFSET - size_of::<u32>()) / info_size {
        return Err(VirtioDeviceError::UnsupportedConfig);
    }
    let resp_len = size_of::<u32>() + count * info_size;

    let req = VirtioSndQueryInfo {
        hdr: VirtioSndHdr { code: R_PCM_INFO },
        start_id: 0,
        count: count as u32,
        size: info_size as u32,
    };
    let code = control_cmd(queue, buf, &req, resp_len)?;
    if code != S_OK {
        ostd::warn!("virtio-sound PCM_INFO failed: code = {:#x}", code);
        return Err(VirtioDeviceError::UnsupportedConfig);
    }

    let resp_slice = Slice::new(buf.clone(), CTRL_RESP_OFFSET..CTRL_RESP_OFFSET + resp_len);
    resp_slice.sync_from_device().unwrap();

    let mut streams = Vec::with_capacity(count);
    for i in 0..count {
        let info: VirtioSndPcmInfo = resp_slice
            .read_val(size_of::<u32>() + i * info_size)
            .unwrap();
        streams.push(StreamInfo {
            direction: info.direction,
            features: info.features,
            formats: info.formats,
            rates: info.rates,
            channels_min: info.channels_min,
            channels_max: info.channels_max,
        });
    }
    Ok(streams)
}

static SOUND_DEVICE_ID: AtomicUsize = AtomicUsize::new(0);

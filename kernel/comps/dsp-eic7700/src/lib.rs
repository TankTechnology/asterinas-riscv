// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700X Quad-Core Cadence Vision DSP (`/dev/es-dsp0..3`) driver.
//!
//! Opt-in via kernel command line:
//! - `asterinas.dsp=1` or `asterinas.dsp=hw`: enables `/dev/es-dsp0..3` and
//!   routes NPU DSP operators (`DLA_KMD_OP_DSP_0..3`) directly to the real
//!   hardware Vision DSP cores over ARM SMMUv3 + hardware mailboxes.
//! - `asterinas.dsp=auto`: enables `/dev/es-dsp0..3` and attempts hardware
//!   Vision DSP offload, falling back to `npu::ops_dsp` software kernels if
//!   firmware or an operator `.pkg.lib` is missing.
//! - Default (absent or `asterinas.dsp=0`/`sw`): leaves SMMU0 untouched and
//!   keeps `npu::ops_dsp` software proxy behavior unchanged.

#![no_std]
#![deny(unsafe_code)]

#[cfg(target_arch = "riscv64")]
extern crate alloc;

#[cfg(target_arch = "riscv64")]
macro_rules! __log_prefix {
    () => {
        "dsp-eic7700: "
    };
}

#[cfg(target_arch = "riscv64")]
pub mod abi;
#[cfg(target_arch = "riscv64")]
mod firmware;
#[cfg(target_arch = "riscv64")]
pub mod hw;
#[cfg(target_arch = "riscv64")]
mod mloader;
#[cfg(target_arch = "riscv64")]
pub mod smmu;

#[cfg(target_arch = "riscv64")]
mod driver {
    use alloc::{
        boxed::Box,
        collections::{BTreeMap, VecDeque},
        sync::Arc,
        vec,
        vec::Vec,
    };
    use core::{
        fmt::Debug,
        sync::atomic::{AtomicU64, Ordering},
    };

    use aster_core::{
        context::{read_user_bytes, read_user_cstring, read_user_val, write_user_bytes},
        device::{
            Device, DeviceType,
            dmabuf::import_fd,
            registry::char,
            xpu::{
                XpuCapabilityFlags, XpuEngineDescriptor, XpuEngineHandle, XpuEngineKind,
                register_xpu_engine,
            },
        },
        events::IoEvents,
        fs::{
            devtmpfs::DevtmpfsNodeMeta,
            file::{PerOpenFileOps, StatusFlags},
            vfs::{inode::FileOps, path::Path},
        },
        prelude::*,
        process::signal::{PollHandle, Pollable, Pollee},
        util::ioctl::RawIoctl,
    };
    use aster_dmabuf::DmaBuf;
    use aster_sync::{DmaFence, DmaResvUsage};
    use device_id::{DeviceId, MajorId, MinorId};
    use ostd::{
        mm::{VmReader, VmWriter},
        sync::Mutex,
    };
    use spin::Once;

    static DSP_XPU_HANDLES: [Once<XpuEngineHandle>; NUM_DSP_CORES] =
        [const { Once::new() }; NUM_DSP_CORES];
    static DSP_FENCE_SEQNO: AtomicU64 = AtomicU64::new(1);

    const DSP_ENGINE_IDS: [&str; NUM_DSP_CORES] = ["dsp0", "dsp1", "dsp2", "dsp3"];
    const DSP_DEV_PATHS: [&str; NUM_DSP_CORES] = [
        "/dev/es-dsp0",
        "/dev/es-dsp1",
        "/dev/es-dsp2",
        "/dev/es-dsp3",
    ];
    const DSP_DOMAIN_NAMES: [&str; NUM_DSP_CORES] = [
        "eic7700-smmu0-sid18",
        "eic7700-smmu0-sid19",
        "eic7700-smmu0-sid20",
        "eic7700-smmu0-sid21",
    ];

    use crate::{
        abi::{
            BUFFER_CNT_MAXSIZE, DEV_BUF_SIZE, DSP_FW_PERF_SIZE, DSP_IOCTL_ENABLE_PERF,
            DSP_IOCTL_GET_CUR_OP_PERF_DATA, DSP_IOCTL_GET_FW_PERF_DATA, DSP_IOCTL_GET_PERF_DATA,
            DSP_IOCTL_LOAD_OP, DSP_IOCTL_PREPARE_DMA, DSP_IOCTL_PROCESS_REPORT,
            DSP_IOCTL_QUERY_TASK, DSP_IOCTL_SUBMIT_TSK, DSP_IOCTL_SUBMIT_TSK_ASYNC,
            DSP_IOCTL_SUBMIT_TSKS_ASYNC, DSP_IOCTL_UNLOAD_OP, DSP_IOCTL_UNPREPARE_DMA, DevBufDesc,
            Flat1Buffer, IOCTL_ASYNC_PROCESS_SIZE, IOCTL_LOAD_SIZE, IOCTL_QUERY_SIZE,
            IOCTL_TASK_SIZE, IOCTL_UNLOAD_SIZE, IoctlAsyncProcess, IoctlLoadOp, IoctlQueryTask,
            IoctlTask, NUM_DSP_CORES, OPERATOR_DIR_MAXLEN, OPERATOR_NAME_MAXLEN, TASK_STATUS_SIZE,
            encode_flat1_desc, encode_task_status, flat1_alloc_size, rd_i32,
        },
        hw::{LoadedDspOp, ensure_core_booted, ensure_subsys_ready},
    };

    const DSP_MAJOR: u16 = 243;

    /// Vision DSP execution mode selected from the kernel command line.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum DspMode {
        /// Disabled: hardware DSP untouched, NPU uses CPU software-DSP proxy.
        Disabled,
        /// Strict hardware Vision DSP mode (`asterinas.dsp=1` / `asterinas.dsp=hw`).
        Hardware,
        /// Prefer hardware Vision DSP, fall back to CPU software-DSP proxy if unavailable.
        Auto,
    }

    pub fn dsp_mode() -> DspMode {
        for word in ostd::boot::boot_info().kernel_cmdline.split_whitespace() {
            match word {
                "asterinas.dsp=1" | "asterinas.dsp=hw" => return DspMode::Hardware,
                "asterinas.dsp=auto" => return DspMode::Auto,
                "asterinas.dsp=0" | "asterinas.dsp=sw" => return DspMode::Disabled,
                _ => {}
            }
        }
        DspMode::Disabled
    }

    /// Returns whether hardware Vision DSP mode (`hw` or `auto`) is enabled.
    pub fn is_hw_dsp_enabled() -> bool {
        dsp_mode() != DspMode::Disabled
    }

    struct PreparedDma {
        buf: Arc<DmaBuf>,
        iova: u32,
        count: usize,
    }

    struct CompletedTask {
        task_handle: i32,
        callback: u64,
        cb_arg: u64,
        finish: i32,
    }

    struct DspFileState {
        next_handle: i32,
        op_handles: BTreeMap<i32, Arc<LoadedDspOp>>,
        prepared_dma: BTreeMap<i32, PreparedDma>,
        completed: VecDeque<CompletedTask>,
    }

    struct DspFile {
        core_id: usize,
        state: Mutex<DspFileState>,
        pollee: Pollee,
    }

    impl Debug for DspFile {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("DspFile")
                .field("core_id", &self.core_id)
                .finish()
        }
    }

    impl Drop for DspFile {
        fn drop(&mut self) {
            let dma_to_unmap: Vec<usize> = {
                let st = self.state.lock();
                st.prepared_dma
                    .values()
                    .filter_map(|entry| entry.buf.contiguous_paddr())
                    .collect()
            };
            if !dma_to_unmap.is_empty()
                && let Ok(core_lock) = ensure_core_booted(self.core_id)
            {
                let mut core = core_lock.lock();
                for pa in dma_to_unmap {
                    core.unmap_dmabuf(pa);
                }
            }
        }
    }

    impl DspFile {
        fn new(core_id: usize) -> Self {
            Self {
                core_id,
                state: Mutex::new(DspFileState {
                    next_handle: 1,
                    op_handles: BTreeMap::new(),
                    prepared_dma: BTreeMap::new(),
                    completed: VecDeque::new(),
                }),
                pollee: Pollee::new(),
            }
        }

        fn alloc_handle(st: &mut DspFileState) -> i32 {
            let h = st.next_handle;
            st.next_handle = st.next_handle.wrapping_add(1).max(1);
            h
        }

        fn check_io_events(&self) -> IoEvents {
            let mut ev = IoEvents::OUT;
            if !self.state.lock().completed.is_empty() {
                ev |= IoEvents::IN | IoEvents::RDNORM;
            }
            ev
        }

        fn resolve_or_map_buf(
            &self,
            core: &mut crate::hw::DspCoreRuntime,
            mem_fd: i32,
        ) -> Result<(Arc<DmaBuf>, u32, bool)> {
            if let Some(prep) = self.state.lock().prepared_dma.get(&mem_fd) {
                return Ok((Arc::clone(&prep.buf), prep.iova, false));
            }
            let buf = import_fd(mem_fd)?;
            let iova = core.map_dmabuf(&buf)?;
            Ok((buf, iova, true))
        }

        fn execute_one_task(&self, task: &mut IoctlTask, record_completion: bool) -> Result<()> {
            let op = self
                .state
                .lock()
                .op_handles
                .get(&task.operator_handle)
                .cloned()
                .ok_or_else(|| errno!(EINVAL, "invalid DSP operator handle"))?;

            let total_bufs = (task.buffer_cnt_cfg as usize)
                .saturating_add(task.buffer_cnt_input as usize)
                .saturating_add(task.buffer_cnt_output as usize);
            if total_bufs > BUFFER_CNT_MAXSIZE {
                return Err(errno!(EINVAL, "DSP task buffer count exceeds limit"));
            }

            let total_io_bytes: u64 = task.buffers[..total_bufs].iter().map(|d| d.size).sum();
            let xpu_guard = DSP_XPU_HANDLES
                .get(self.core_id)
                .and_then(|cell| cell.get())
                .map(|h| h.begin_job(total_io_bytes));

            let core_lock = ensure_core_booted(self.core_id).map_err(|_| errno!(ENODEV))?;
            let mut core = core_lock.lock();

            let mut flat_bufs = Vec::with_capacity(total_bufs);
            let mut temp_mapped: Vec<usize> = Vec::new();
            let mut out_bufs: Vec<(Arc<DmaBuf>, usize, usize)> = Vec::new();
            let out_start = (task.buffer_cnt_cfg + task.buffer_cnt_input) as usize;

            for (idx, desc) in task.buffers[..total_bufs].iter().enumerate() {
                let (buf, base_iova, is_temp) =
                    match self.resolve_or_map_buf(&mut core, desc.mem_fd) {
                        Ok(v) => v,
                        Err(err) => {
                            for pa in temp_mapped {
                                core.unmap_dmabuf(pa);
                            }
                            return Err(err);
                        }
                    };
                if is_temp && let Some(pa) = buf.contiguous_paddr() {
                    temp_mapped.push(pa);
                }
                let off = desc.offset as usize;
                let len = if desc.size > 0 {
                    desc.size as usize
                } else {
                    buf.size().saturating_sub(off)
                };
                buf.flush_range(off, len);
                if idx >= out_start {
                    out_bufs.push((Arc::clone(&buf), off, len));
                }
                flat_bufs.push(Flat1Buffer {
                    addr: base_iova.wrapping_add(desc.offset as u32),
                    size: desc.size as u32,
                });
            }

            // Attach a real cross-engine `DmaFence` to every output DMA-BUF's
            // reservation object before kicking the Vision DSP core so downstream
            // consumers (`DMA_BUF_IOCTL_EXPORT_SYNC_FILE` / GPU / CPU poll) observe
            // hardware completion without polling.
            let seqno = DSP_FENCE_SEQNO.fetch_add(1, Ordering::Relaxed);
            let out_fence = if !out_bufs.is_empty() {
                let fence = DmaFence::new(
                    0x4453_5000 + self.core_id as u64,
                    seqno,
                    "dsp-eic7700",
                    DSP_ENGINE_IDS.get(self.core_id).copied().unwrap_or("dsp"),
                );
                for (buf, _, _) in &out_bufs {
                    buf.resv()
                        .add_fence(Arc::clone(&fence), DmaResvUsage::Write);
                }
                Some(fence)
            } else {
                None
            };

            let flat_alloc = flat1_alloc_size(total_bufs);
            let flat_mapped = match core.alloc_mapped_buf(flat_alloc) {
                Ok(m) => m,
                Err(err) => {
                    if let Some(ref f) = out_fence {
                        let _ = f.signal_error(-12, 0);
                    }
                    for pa in temp_mapped {
                        core.unmap_dmabuf(pa);
                    }
                    return Err(err);
                }
            };

            let mut raw_flat = vec![0u8; flat_alloc];
            encode_flat1_desc(
                op.funcs,
                task.buffer_cnt_cfg,
                task.buffer_cnt_cfg + task.buffer_cnt_input,
                &flat_bufs,
                &mut raw_flat,
            );
            let write_res = flat_mapped
                .buf
                .write_bytes(0, &raw_flat)
                .map_err(Error::from);
            flat_mapped.flush();

            let exec_res = match write_res {
                Ok(()) => core.submit_flat1_sync(
                    flat_mapped.iova,
                    true,
                    true,
                    task.poll_mode,
                    task.reserved,
                ),
                Err(err) => Err(err),
            };

            for (buf, off, len) in &out_bufs {
                buf.flush_range(*off, *len);
            }
            for pa in temp_mapped {
                core.unmap_dmabuf(pa);
            }
            drop(core);
            drop(flat_mapped);

            let d2h = match exec_res {
                Ok(d2h) => {
                    if let Some(ref f) = out_fence {
                        let _ = f.signal();
                    }
                    if let Some(g) = xpu_guard {
                        g.complete();
                    }
                    d2h
                }
                Err(err) => {
                    if let Some(ref f) = out_fence {
                        let _ = f.signal_error(-5, 0);
                    }
                    return Err(err);
                }
            };
            let finish = if d2h.status == 0 {
                d2h.return_value as i32
            } else {
                -(d2h.status as i32)
            };
            task.result = finish;

            let handle = {
                let mut st = self.state.lock();
                let h = Self::alloc_handle(&mut st);
                task.task_handle = h;
                if record_completion {
                    st.completed.push_back(CompletedTask {
                        task_handle: h,
                        callback: task.callback,
                        cb_arg: task.cb_arg,
                        finish,
                    });
                }
                h
            };
            let _ = handle;
            if record_completion {
                self.pollee.notify(IoEvents::IN | IoEvents::RDNORM);
            }
            Ok(())
        }
    }

    impl Pollable for DspFile {
        fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
            self.pollee
                .poll_with(mask, poller, || self.check_io_events())
        }
    }

    impl FileOps for DspFile {
        fn read_at(
            &self,
            _offset: usize,
            _writer: &mut VmWriter,
            _status_flags: StatusFlags,
        ) -> Result<usize> {
            Ok(0)
        }

        fn write_at(
            &self,
            _offset: usize,
            reader: &mut VmReader,
            _status_flags: StatusFlags,
        ) -> Result<usize> {
            Ok(reader.remain())
        }
    }

    impl PerOpenFileOps for DspFile {
        fn check_seekable(&self) -> Result<()> {
            Err(errno!(ESPIPE))
        }

        fn is_offset_aware(&self) -> bool {
            false
        }

        fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
            match raw_ioctl.cmd() {
                DSP_IOCTL_LOAD_OP => {
                    let mut raw = [0u8; IOCTL_LOAD_SIZE];
                    read_user_bytes(raw_ioctl.arg(), &mut raw)?;
                    let mut req = IoctlLoadOp::parse(&raw);

                    let op_name_c =
                        read_user_cstring(req.op_name_ptr as usize, OPERATOR_NAME_MAXLEN)?;
                    let op_name = op_name_c.to_str().map_err(|_| errno!(EINVAL))?;
                    let op_dir_c = if req.op_lib_dir_ptr != 0 {
                        Some(read_user_cstring(
                            req.op_lib_dir_ptr as usize,
                            OPERATOR_DIR_MAXLEN,
                        )?)
                    } else {
                        None
                    };
                    let op_dir = match op_dir_c.as_ref() {
                        Some(c) => Some(c.to_str().map_err(|_| errno!(EINVAL))?),
                        None => None,
                    };

                    let core_lock = ensure_core_booted(self.core_id).map_err(|_| errno!(ENODEV))?;
                    let loaded = core_lock.lock().load_operator(op_dir, op_name)?;

                    let handle = {
                        let mut st = self.state.lock();
                        let h = Self::alloc_handle(&mut st);
                        st.op_handles.insert(h, loaded);
                        h
                    };
                    req.op_handle = handle;
                    req.encode(&mut raw);
                    write_user_bytes(raw_ioctl.arg(), &raw)?;
                    Ok(0)
                }
                DSP_IOCTL_UNLOAD_OP => {
                    // `dsp_ioctl_unload_op` in Linux copies `int fd` (first 4 bytes).
                    let mut raw = [0u8; IOCTL_UNLOAD_SIZE];
                    read_user_bytes(raw_ioctl.arg(), &mut raw[..4])?;
                    let handle = rd_i32(&raw, 0);
                    self.state.lock().op_handles.remove(&handle);
                    Ok(0)
                }
                DSP_IOCTL_PREPARE_DMA => {
                    let mut raw = [0u8; DEV_BUF_SIZE];
                    read_user_bytes(raw_ioctl.arg(), &mut raw)?;
                    let desc = DevBufDesc::parse(&raw);
                    {
                        let mut st = self.state.lock();
                        if let Some(entry) = st.prepared_dma.get_mut(&desc.mem_fd) {
                            entry.count += 1;
                            return Ok(0);
                        }
                    }
                    let buf = import_fd(desc.mem_fd)?;
                    let core_lock = ensure_core_booted(self.core_id).map_err(|_| errno!(ENODEV))?;
                    let iova = core_lock.lock().map_dmabuf(&buf)?;
                    self.state.lock().prepared_dma.insert(
                        desc.mem_fd,
                        PreparedDma {
                            buf,
                            iova,
                            count: 1,
                        },
                    );
                    Ok(0)
                }
                DSP_IOCTL_UNPREPARE_DMA => {
                    let fd: i32 = read_user_val(raw_ioctl.arg())?;
                    let removed = {
                        let mut st = self.state.lock();
                        let do_remove = if let Some(entry) = st.prepared_dma.get_mut(&fd) {
                            entry.count = entry.count.saturating_sub(1);
                            entry.count == 0
                        } else {
                            return Err(errno!(EINVAL, "DMA fd not prepared on DSP"));
                        };
                        if do_remove {
                            st.prepared_dma.remove(&fd)
                        } else {
                            None
                        }
                    };
                    if let Some(entry) = removed
                        && let Ok(core_lock) = ensure_core_booted(self.core_id)
                        && let Some(pa) = entry.buf.contiguous_paddr()
                    {
                        core_lock.lock().unmap_dmabuf(pa);
                    }
                    Ok(0)
                }
                DSP_IOCTL_SUBMIT_TSK | DSP_IOCTL_SUBMIT_TSK_ASYNC => {
                    let mut raw = [0u8; IOCTL_TASK_SIZE];
                    read_user_bytes(raw_ioctl.arg(), &mut raw)?;
                    let mut task = IoctlTask::parse(&raw);
                    let is_async = raw_ioctl.cmd() == DSP_IOCTL_SUBMIT_TSK_ASYNC;
                    self.execute_one_task(&mut task, is_async)?;
                    task.write_back_handles(&mut raw);
                    write_user_bytes(raw_ioctl.arg(), &raw)?;
                    Ok(0)
                }
                DSP_IOCTL_SUBMIT_TSKS_ASYNC => {
                    let mut first_raw = [0u8; IOCTL_TASK_SIZE];
                    read_user_bytes(raw_ioctl.arg(), &mut first_raw)?;
                    let first = IoctlTask::parse(&first_raw);
                    let num = first.task_num as usize;
                    if num == 0 || num > 256 {
                        return Err(errno!(EINVAL, "invalid DSP batch task_num"));
                    }
                    for i in 0..num {
                        let off = raw_ioctl.arg() + i * IOCTL_TASK_SIZE;
                        let mut raw = [0u8; IOCTL_TASK_SIZE];
                        read_user_bytes(off, &mut raw)?;
                        let mut task = IoctlTask::parse(&raw);
                        let notify = i + 1 == num;
                        self.execute_one_task(&mut task, notify)?;
                        task.write_back_handles(&mut raw);
                        write_user_bytes(off, &raw)?;
                    }
                    Ok(0)
                }
                DSP_IOCTL_QUERY_TASK => {
                    let mut raw = [0u8; IOCTL_QUERY_SIZE];
                    read_user_bytes(raw_ioctl.arg(), &mut raw)?;
                    let mut req = IoctlQueryTask::parse(&raw);
                    let found = {
                        let mut st = self.state.lock();
                        st.completed
                            .iter()
                            .position(|c| c.task_handle == req.task_handle)
                            .and_then(|idx| st.completed.remove(idx))
                    };
                    match found {
                        Some(done) => {
                            req.finish = done.finish;
                            req.encode(&mut raw);
                            write_user_bytes(raw_ioctl.arg(), &raw)?;
                            Ok(0)
                        }
                        None => {
                            req.finish = -61; // -ENODATA
                            req.encode(&mut raw);
                            write_user_bytes(raw_ioctl.arg(), &raw)?;
                            Err(errno!(ENODATA))
                        }
                    }
                }
                DSP_IOCTL_PROCESS_REPORT => {
                    let mut raw = [0u8; IOCTL_ASYNC_PROCESS_SIZE];
                    read_user_bytes(raw_ioctl.arg(), &mut raw)?;
                    let mut req = IoctlAsyncProcess::parse(&raw);
                    if req.task_num == 0 || req.task_num > 4096 {
                        return Err(errno!(EINVAL, "invalid process report task_num"));
                    }

                    let mut drained = Vec::new();
                    {
                        let mut st = self.state.lock();
                        while drained.len() < (req.task_num as usize) {
                            let Some(item) = st.completed.pop_front() else {
                                break;
                            };
                            drained.push(item);
                        }
                    }

                    req.return_num = drained.len() as u32;
                    if !drained.is_empty() && req.task_ptr != 0 {
                        let mut out_bytes = vec![0u8; drained.len() * TASK_STATUS_SIZE];
                        for (i, item) in drained.iter().enumerate() {
                            let mut slot = [0u8; TASK_STATUS_SIZE];
                            encode_task_status(item.callback, item.cb_arg, item.finish, &mut slot);
                            out_bytes[i * TASK_STATUS_SIZE..(i + 1) * TASK_STATUS_SIZE]
                                .copy_from_slice(&slot);
                        }
                        write_user_bytes(req.task_ptr as usize, &out_bytes)?;
                    }
                    req.encode(&mut raw);
                    write_user_bytes(raw_ioctl.arg(), &raw)?;
                    Ok(0)
                }
                DSP_IOCTL_ENABLE_PERF => {
                    let en: u32 = read_user_val(raw_ioctl.arg())?;
                    if let Ok(core_lock) = ensure_core_booted(self.core_id) {
                        core_lock.lock().perf_enabled = en != 0;
                    }
                    Ok(0)
                }
                DSP_IOCTL_GET_CUR_OP_PERF_DATA | DSP_IOCTL_GET_FW_PERF_DATA => {
                    let core_lock = ensure_core_booted(self.core_id).map_err(|_| errno!(ENODEV))?;
                    let hw_perf = core_lock.lock().read_hw_perf();
                    let mut raw = [0u8; DSP_FW_PERF_SIZE];
                    hw_perf.encode_fw_perf(0, &mut raw);
                    write_user_bytes(raw_ioctl.arg(), &raw)?;
                    Ok(0)
                }
                DSP_IOCTL_GET_PERF_DATA => Ok(0),
                other => {
                    ostd::info!(
                        "ASTERINAS_DSP_IOCTL core={} unhandled cmd={:#x}",
                        self.core_id,
                        other
                    );
                    Err(errno!(ENOTTY, "unsupported DSP ioctl"))
                }
            }
        }
    }

    #[derive(Debug)]
    struct DspDevice {
        id: DeviceId,
        core_id: usize,
        node_name: &'static str,
    }

    impl Device for DspDevice {
        fn type_(&self) -> DeviceType {
            DeviceType::Char
        }

        fn id(&self) -> DeviceId {
            self.id
        }

        fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
            DevtmpfsNodeMeta::new_world_rw(self.node_name).ok()
        }

        fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
            // Lazily power on and boot this Vision DSP core on first open (after rootfs mount).
            if let Err(reason) = ensure_core_booted(self.core_id) {
                ostd::info!(
                    "ASTERINAS_DSP_OPEN core={} status=failed reason={}",
                    self.core_id,
                    reason
                );
                return Err(errno!(EIO, "Vision DSP core firmware boot failed"));
            }
            Ok(Box::new(DspFile::new(self.core_id)))
        }
    }

    pub(super) fn init_dsp() {
        let mode = dsp_mode();
        if mode == DspMode::Disabled {
            return;
        }

        match ensure_subsys_ready() {
            Ok(()) => {
                const NODE_NAMES: [&str; NUM_DSP_CORES] =
                    ["es-dsp0", "es-dsp1", "es-dsp2", "es-dsp3"];
                let mut registered = 0usize;
                for (core_id, &node_name) in NODE_NAMES.iter().enumerate() {
                    let dev = Arc::new(DspDevice {
                        id: DeviceId::new(MajorId::new(DSP_MAJOR), MinorId::new(core_id as u32)),
                        core_id,
                        node_name,
                    });
                    if char::register(dev).is_ok() {
                        DSP_XPU_HANDLES[core_id].call_once(|| {
                            register_xpu_engine(XpuEngineDescriptor {
                                id: DSP_ENGINE_IDS[core_id],
                                kind: XpuEngineKind::Dsp,
                                device_path: DSP_DEV_PATHS[core_id],
                                domain_name: DSP_DOMAIN_NAMES[core_id],
                                capabilities: XpuCapabilityFlags::VECTOR_OPS
                                    | XpuCapabilityFlags::DMABUF_ZERO_COPY
                                    | XpuCapabilityFlags::IOMMU_ISOLATED
                                    | XpuCapabilityFlags::SYNC_FENCE,
                                max_concurrent_jobs: 1,
                            })
                        });
                        registered += 1;
                    }
                }
                ostd::info!(
                    "ASTERINAS_DSP_DEV status=registered mode={:?} major={} cores={}/{} nodes=/dev/es-dsp0..3",
                    mode,
                    DSP_MAJOR,
                    registered,
                    NUM_DSP_CORES
                );
            }
            Err(reason) => {
                ostd::info!(
                    "ASTERINAS_DSP_SUBSYS status=unavailable mode={:?} reason={}",
                    mode,
                    reason
                );
            }
        }
    }
}

use component::{ComponentInitError, init_component};
#[cfg(target_arch = "riscv64")]
pub use driver::{DspMode, dsp_mode, is_hw_dsp_enabled};

#[init_component(process)]
fn init_process() -> Result<(), ComponentInitError> {
    #[cfg(target_arch = "riscv64")]
    driver::init_dsp();
    Ok(())
}

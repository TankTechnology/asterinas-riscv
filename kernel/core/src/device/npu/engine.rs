// SPDX-License-Identifier: MPL-2.0

//! Safe Rust NPU execution engine for the ESWIN EIC7700X 19.95 TOPS NPU.
//!
//! Coordinates model parsing (`dla_network_desc` + op/surface/dep descriptors),
//! per-op program buffer generation (`ops_edma`, `ops_conv_event`, `ops_sdp`),
//! dependency graph inversion (`dependency_consumer2producer`), E31 DTIM IPC
//! (`emission_node_t::frame_desc`, `program_node_t::io_addr_list`), and
//! `d0_mbox2` frame submission / `FRAME_DONE` completion.

use alloc::collections::BTreeMap;

use aster_dmabuf::{DmaBuf, alloc_contiguous};
use aster_sync::{DmaResvUsage, FenceTimeline};
use ostd::{io::IoMem, mm::VmIoOnce, sync::Mutex};
use spin::Once;

use super::{
    abi::{
        CONV_DEV_HDR_SIZE, DLA_COMMON_OP_DESC_SIZE, DLA_EVENT_OP_COMPLETED, DLA_EVENT_OP_ENABLED,
        DLA_EVENT_OP_PROGRAMMED, DLA_KMD_OP_DSP_0, DLA_KMD_OP_DSP_1, DLA_KMD_OP_DSP_2,
        DLA_KMD_OP_DSP_3, DLA_MEM_CV, DLA_MEM_HW, DLA_OP_CONTAINER_SIZE, DLA_OP_CONV, DLA_OP_EDMA,
        DLA_OP_EVENT_SINK, DLA_OP_EVENT_SOURCE, DLA_OP_PDP, DLA_OP_RUBIK, DLA_OP_SDP,
        DLA_SURF_CONTAINER_SIZE, DSP_DEV_SIZE, DSP_EVAL_DONE, DataCube, EDMA_DEV_SIZE,
        EMISSION_FRAME_DESC_OFF, EMISSION_HOST_BASE_ADDR_OFF, EVENT_DEV_SIZE, FRAME_DONE,
        FRAME_READY, HETERO_IPC_FRAME_SIZE, IDX_CONV, IDX_EDMA, IDX_EVENT_SINK, IDX_EVENT_SOURCE,
        IDX_KMD_DSP0, IDX_KMD_DSP1, IDX_KMD_DSP2, IDX_KMD_DSP3, IDX_PDP, IDX_RUBIK, IDX_SDP,
        INVALID_OP_INDEX, INVALID_TENSOR_IDX, MAX_CONV_PROG_DATA_SIZE, MAX_DTIM_DEPCNT,
        MAX_KMD_DEPCNT, MEM_FLAG_INPUT, MEM_FLAG_OUTPUT, NOTIFY_EVENT_SINK_DONE, NPU_DEP_INFO_SIZE,
        NPU_IO_TENSOR_SIZE, NPU_SPRAM_PHYS_BASE, NUM_OP_TYPE, NetworkDesc,
        PROGRAM_IO_ADDR_LIST_OFF, RDMA_DEV_COM_INF_SIZE, SDP_DEV_SIZE, consumer_info,
        dep_info_add_completion, dep_info_set_current_op, dep_info_set_depcnt,
        dep_info_set_enable_op, dep_info_set_lut_addr, dla_op_to_pcer, init_npu_dep_info,
        op_desc_dep_cnt, op_desc_index, op_desc_type, rd_i16, rd_i32, rd_u32, rd_u64, wr_u16,
        wr_u64,
    },
    e31,
    hw_dsp::{HwDspModelState, RawDspOpItem},
    mbox::{self, MsgPayload},
    ops_conv_event::{prepare_conv_op, prepare_event_op},
    ops_dsp::{DspOpPlan, DspScratch, FrameIoBufs, build_dsp_op_plan, execute_dsp_op},
    ops_edma::prepare_edma_op,
    ops_sdp::prepare_sdp_op,
};
use crate::{
    device::{
        dmabuf::import_fd,
        dsp::{DspMode, dsp_mode},
    },
    prelude::*,
};

const NPU_EDMA_S_BASE: usize = 0x51d1_0000;
const NPU_RDMA_WRAPPER_S_BASE: usize = 0x51d2_8000;
const NPU_GLB_BASE: usize = 0x51d5_0000;
const NPU_MAC_S_BASE: usize = 0x51d9_0000;
const NPU_TOP_CTRL_OFF: usize = 0x00;
const NPU_TOP_INT_EN_OFF: usize = 0x18;

const ADDR_DESC_SIZE: usize = 56;
const MODEL_SHM_ADDR_LIST_OFF: usize = 40;
const MAX_IO_TENSORS: usize = 16;
const HOST_NODE_DMA_SIZE: usize = 64 * 1024;

// `DEC_OP_REF` message type for `ES_NPU_IOCTL_SET_EVENT`
const MSG_DEC_OP_REF: u8 = 5;

#[derive(Clone, Copy, Debug)]
struct AddrDesc {
    mem_fd: i32,
    offset: u64,
    size: u64,
    flag: i32,
    bind_id: i32,
}

impl AddrDesc {
    fn parse(b: &[u8]) -> Self {
        Self {
            mem_fd: rd_u64(b, 0) as i32,
            offset: rd_u64(b, 8),
            size: rd_u64(b, 16),
            flag: rd_i32(b, 32),
            bind_id: rd_i32(b, 36),
        }
    }
}

/// Resolves model `DataCube` / index references into physical Die-0 DMA addresses
/// or runtime I/O tensor slot indices (`0..31`).
pub(super) struct AddrResolver {
    addrs: Vec<AddrDesc>,
    input_num: u32,
    output_num: u32,
    pinned: BTreeMap<i32, Arc<DmaBuf>>,
}

impl AddrResolver {
    fn new(addrs: Vec<AddrDesc>) -> Self {
        let mut input_num = 0u32;
        let mut output_num = 0u32;
        for a in &addrs {
            if a.flag == MEM_FLAG_INPUT {
                input_num += 1;
            } else if a.flag == MEM_FLAG_OUTPUT {
                output_num += 1;
            }
        }
        Self {
            addrs,
            input_num,
            output_num,
            pinned: BTreeMap::new(),
        }
    }

    fn get_or_pin(&mut self, fd: i32) -> Result<Arc<DmaBuf>> {
        if let Some(buf) = self.pinned.get(&fd) {
            return Ok(Arc::clone(buf));
        }
        let buf = import_fd(fd)?;
        buf.flush_cache();
        self.pinned.insert(fd, Arc::clone(&buf));
        Ok(buf)
    }

    pub(super) fn resolve_index_offset(
        &mut self,
        addr_idx: i16,
        extra_off: u32,
    ) -> Result<(u64, u8)> {
        if addr_idx < 0 || (addr_idx as usize) >= self.addrs.len() {
            return Err(errno!(EINVAL, "npu addr_idx out of range"));
        }
        let desc = self.addrs[addr_idx as usize];
        if desc.flag == MEM_FLAG_INPUT {
            return Ok((0, desc.bind_id as u8));
        }
        if desc.flag == MEM_FLAG_OUTPUT {
            return Ok((0, (desc.bind_id as u32 + self.input_num) as u8));
        }
        let buf = self.get_or_pin(desc.mem_fd)?;
        let paddr = buf
            .contiguous_paddr()
            .ok_or_else(|| errno!(EINVAL, "npu dma-buf is not physically contiguous"))?;
        let phys = (paddr as u64)
            .wrapping_add(desc.offset)
            .wrapping_add(extra_off as u64);
        Ok((phys, INVALID_TENSOR_IDX))
    }

    pub(super) fn resolve_cube(&mut self, cube: &DataCube) -> Result<(u64, u8)> {
        if cube.mem_type == DLA_MEM_HW {
            return Ok((0, INVALID_TENSOR_IDX));
        }
        if cube.mem_type == DLA_MEM_CV {
            if cube.address >= 0 && (cube.address as usize) < self.addrs.len() {
                let desc = self.addrs[cube.address as usize];
                if desc.flag == MEM_FLAG_INPUT {
                    return Ok((0, desc.bind_id as u8));
                }
                if desc.flag == MEM_FLAG_OUTPUT {
                    return Ok((0, (desc.bind_id as u32 + self.input_num) as u8));
                }
                return Ok((
                    NPU_SPRAM_PHYS_BASE
                        .wrapping_add(desc.offset)
                        .wrapping_add(cube.offset as u64),
                    INVALID_TENSOR_IDX,
                ));
            }
            return Ok((
                NPU_SPRAM_PHYS_BASE.wrapping_add(cube.offset as u64),
                INVALID_TENSOR_IDX,
            ));
        }
        if cube.address < 0 {
            return Ok((0, INVALID_TENSOR_IDX));
        }
        self.resolve_index_offset(cube.address, cube.offset)
    }

    pub(super) fn resolve_spram_offset(&self, cube: &DataCube) -> Result<usize> {
        let base = if cube.address >= 0 && (cube.address as usize) < self.addrs.len() {
            self.addrs[cube.address as usize].offset as usize
        } else {
            0
        };
        Ok(base.wrapping_add(cube.offset as usize))
    }

    pub(super) fn resolve_cube_buf(
        &mut self,
        cube: &DataCube,
    ) -> Result<(Option<Arc<DmaBuf>>, usize, u8)> {
        if cube.address < 0 || (cube.address as usize) >= self.addrs.len() {
            return Err(errno!(EINVAL, "dsp cube addr_idx out of range"));
        }
        let desc = self.addrs[cube.address as usize];
        if desc.flag == MEM_FLAG_INPUT {
            return Ok((None, cube.offset as usize, desc.bind_id as u8));
        }
        if desc.flag == MEM_FLAG_OUTPUT {
            return Ok((
                None,
                cube.offset as usize,
                (desc.bind_id as u32 + self.input_num) as u8,
            ));
        }
        let buf = self.get_or_pin(desc.mem_fd)?;
        Ok((
            Some(buf),
            (desc.offset as usize).wrapping_add(cube.offset as usize),
            INVALID_TENSOR_IDX,
        ))
    }

    pub(super) fn resolve_index_buf(&mut self, addr_idx: i16) -> Result<(Arc<DmaBuf>, usize)> {
        if addr_idx < 0 || (addr_idx as usize) >= self.addrs.len() {
            return Err(errno!(EINVAL, "npu config addr_idx out of range"));
        }
        let desc = self.addrs[addr_idx as usize];
        let buf = self.get_or_pin(desc.mem_fd)?;
        Ok((buf, desc.offset as usize))
    }

    fn into_pinned(self) -> Vec<Arc<DmaBuf>> {
        self.pinned.into_values().collect()
    }
}

pub(super) struct LoadedModel {
    pub(super) input_num: u32,
    pub(super) output_num: u32,
    frame_info: Vec<u8>,
    frame_info_active_len: usize,
    _prog_bufs: [Option<Arc<DmaBuf>>; NUM_OP_TYPE],
    _pinned_static: Vec<Arc<DmaBuf>>,
    event_sink_map: BTreeMap<u32, i16>,
    event_source_map: BTreeMap<u16, u32>,
    dsp_ops: BTreeMap<u32, DspOpPlan>,
    hw_dsp: Option<HwDspModelState>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct FrameExecOutcome {
    pub(super) events: [i16; 4],
    pub(super) event_count: usize,
    pub(super) hw_error: u16,
}

struct NpuEngineState {
    _host_node_dma: Arc<DmaBuf>,
    next_model_id: u16,
    tiktok: u8,
    models: BTreeMap<u16, Arc<LoadedModel>>,
    dsp_scratch: DspScratch,
    timeline: FenceTimeline,
}

static NPU_ENGINE: Once<core::result::Result<Mutex<NpuEngineState>, &'static str>> = Once::new();

fn write_iomem_slice(io: &IoMem, dst_off: usize, data: &[u8]) {
    let mut i = 0usize;
    while i + 4 <= data.len() {
        let w = u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
        let _ = io.write_once(dst_off + i, &w);
        i += 4;
    }
    while i < data.len() {
        let _ = io.write_once(dst_off + i, &data[i]);
        i += 1;
    }
}

/// One-time NPU hardware register + EDMA + host IPC initialization.
fn init_engine_once() -> core::result::Result<Mutex<NpuEngineState>, &'static str> {
    let hw = super::hw_io().ok_or("npu_hw_io_unavailable")?;
    let rt = e31::ensure_e31_booted()?;
    let _ = mbox::mailbox()?;

    // 1. `nvdla_hw.c::npu_hw_init`
    let _ = hw.top_io.write_once(NPU_TOP_CTRL_OFF, &0u32);
    let _ = hw.top_io.write_once(NPU_TOP_INT_EN_OFF, &0u32);

    if let Ok(glb) = IoMem::acquire(NPU_GLB_BASE..NPU_GLB_BASE + 0x100) {
        let _ = glb.write_once(0x4, &0xffff_ffffu32); // S_INTR_MASK = mask all
    }
    if let Ok(mac) = IoMem::acquire(NPU_MAC_S_BASE..NPU_MAC_S_BASE + 0x100) {
        let _ = mac.read_once::<u32>(0x0);
        let _ = mac.write_once(0x4, &0u32); // MAC_S_POINTER_FLAG = 0
    }
    if let Ok(rdma_w) = IoMem::acquire(NPU_RDMA_WRAPPER_S_BASE..NPU_RDMA_WRAPPER_S_BASE + 0x100) {
        let _ = rdma_w.read_once::<u32>(0x0);
        let _ = rdma_w.write_once(0x4, &0u32); // RDMA_WRAPPER_S_POINTER_FLAG = 0
    }
    // 2. `edma.c::config_general_parameter`: aux_mode=1 (bit 26), burst_length=1 (bit 0)
    if let Ok(edma_io) = IoMem::acquire(NPU_EDMA_S_BASE..NPU_EDMA_S_BASE + 0x100) {
        let cur = edma_io.read_once::<u32>(0x4).unwrap_or(0);
        let _ = edma_io.write_once(0x4, &(cur | (1u32 << 26) | 1u32));
    }

    // 3. Allocate 32-bit Die-0 `host_node` buffer and write its paddr to `emission_dtim`.
    let host_node_dma =
        alloc_contiguous(HOST_NODE_DMA_SIZE).map_err(|_| "host_node_alloc_failed")?;
    let host_paddr = host_node_dma
        .contiguous_paddr()
        .ok_or("host_node_noncontig")? as u32;
    let _ = rt
        .emission_dtim
        .write_once(EMISSION_HOST_BASE_ADDR_OFF, &host_paddr);

    aster_logger::println!(
        "ASTERINAS_NPU_ENGINE status=ready host_node={:#x}",
        host_paddr
    );

    Ok(Mutex::new(NpuEngineState {
        _host_node_dma: host_node_dma,
        next_model_id: 1,
        tiktok: 0,
        models: BTreeMap::new(),
        dsp_scratch: DspScratch::new(),
        timeline: FenceTimeline::new("eswin-npu", "e31-frame"),
    }))
}

fn engine() -> Result<&'static Mutex<NpuEngineState>> {
    NPU_ENGINE
        .call_once(init_engine_once)
        .as_ref()
        .map_err(|_| errno!(ENODEV, "NPU engine init failed"))
}

fn pcer_stride(pcer: usize) -> Option<usize> {
    match pcer {
        IDX_EDMA => Some(EDMA_DEV_SIZE),
        IDX_CONV => Some(MAX_CONV_PROG_DATA_SIZE),
        IDX_SDP => Some(SDP_DEV_SIZE),
        IDX_KMD_DSP0 | IDX_KMD_DSP1 | IDX_KMD_DSP2 | IDX_KMD_DSP3 => Some(DSP_DEV_SIZE),
        IDX_EVENT_SINK | IDX_EVENT_SOURCE => Some(EVENT_DEV_SIZE),
        _ => None,
    }
}

fn dep_info_offset_in_buf(pcer: usize, idx_in_pcer: usize) -> Option<usize> {
    match pcer {
        IDX_EDMA => Some(idx_in_pcer * EDMA_DEV_SIZE),
        IDX_CONV => Some(idx_in_pcer * MAX_CONV_PROG_DATA_SIZE + RDMA_DEV_COM_INF_SIZE),
        IDX_SDP => Some(idx_in_pcer * SDP_DEV_SIZE),
        IDX_KMD_DSP0 | IDX_KMD_DSP1 | IDX_KMD_DSP2 | IDX_KMD_DSP3 => {
            Some(idx_in_pcer * DSP_DEV_SIZE)
        }
        IDX_EVENT_SINK | IDX_EVENT_SOURCE => Some(idx_in_pcer * EVENT_DEV_SIZE),
        _ => None,
    }
}

pub(super) fn load_model(shm_fd: i32) -> Result<u16> {
    let eng_mutex = engine()?;
    let shm = import_fd(shm_fd)?;
    shm.flush_cache();

    let mut hdr = [0u8; MODEL_SHM_ADDR_LIST_OFF];
    shm.read_bytes(0, &mut hdr)?;
    let net_addr_id = rd_u32(&hdr, 4) as usize;
    let num_addr = rd_u32(&hdr, 32) as usize;
    if num_addr == 0 || num_addr > 4096 || net_addr_id >= num_addr {
        return Err(errno!(EINVAL, "invalid model shm header"));
    }

    let mut addrs = Vec::with_capacity(num_addr);
    let mut raw_ad = [0u8; ADDR_DESC_SIZE];
    for i in 0..num_addr {
        shm.read_bytes(MODEL_SHM_ADDR_LIST_OFF + i * ADDR_DESC_SIZE, &mut raw_ad)?;
        addrs.push(AddrDesc::parse(&raw_ad));
    }

    // Read `dla_network_desc` (128 bytes)
    let net_ad = addrs[net_addr_id];
    let net_buf = import_fd(net_ad.mem_fd)?;
    let mut net_bytes = [0u8; 128];
    net_buf.read_bytes(net_ad.offset as usize, &mut net_bytes)?;
    let net = NetworkDesc::parse(&net_bytes);
    let num_ops = net.num_operations as usize;
    if num_ops == 0 || num_ops > 16_384 {
        return Err(errno!(EINVAL, "invalid num_operations"));
    }

    // Read `common_desc[]`, `op_desc[]`, `surface_desc[]`
    let read_table = |idx: i16, elem_sz: usize| -> Result<Vec<u8>> {
        if idx < 0 || (idx as usize) >= addrs.len() {
            return Err(errno!(EINVAL, "invalid descriptor table index"));
        }
        let ad = addrs[idx as usize];
        let buf = import_fd(ad.mem_fd)?;
        let need = num_ops
            .checked_mul(elem_sz)
            .ok_or_else(|| errno!(EINVAL, "descriptor table overflow"))?;
        let mut out = vec![0u8; need];
        buf.read_bytes(ad.offset as usize, &mut out)?;
        Ok(out)
    };

    let common_table = read_table(net.dep_graph_idx, DLA_COMMON_OP_DESC_SIZE)?;
    let op_table = read_table(net.op_desc_idx, DLA_OP_CONTAINER_SIZE)?;
    let surf_table = read_table(net.surf_desc_idx, DLA_SURF_CONTAINER_SIZE)?;

    // Count ops per processor type and check unsupported op types
    let mut op_counts = [0usize; NUM_OP_TYPE];
    let mut dep_counts = vec![0u8; num_ops];
    for i in 0..num_ops {
        let common = &common_table[i * DLA_COMMON_OP_DESC_SIZE..(i + 1) * DLA_COMMON_OP_DESC_SIZE];
        let op_type = op_desc_type(net.is_v1, common);
        let pcer = dla_op_to_pcer(op_type).ok_or_else(|| {
            aster_logger::println!(
                "ASTERINAS_NPU_ERR unsupported op_type={} at op={}",
                op_type,
                i
            );
            errno!(ENOSYS, "unsupported NPU op type")
        })?;
        op_counts[pcer] += 1;
        dep_counts[i] = op_desc_dep_cnt(net.is_v1, common);
    }

    aster_logger::println!(
        "ASTERINAS_NPU_LOAD ops={} v1={} EDMA={} CONV={} SDP={} PDP={} RUBIK={} DSP=({},{},{},{}) EVT=({},{})",
        num_ops,
        net.is_v1,
        op_counts[IDX_EDMA],
        op_counts[IDX_CONV],
        op_counts[IDX_SDP],
        op_counts[IDX_PDP],
        op_counts[IDX_RUBIK],
        op_counts[IDX_KMD_DSP0],
        op_counts[IDX_KMD_DSP1],
        op_counts[IDX_KMD_DSP2],
        op_counts[IDX_KMD_DSP3],
        op_counts[IDX_EVENT_SINK],
        op_counts[IDX_EVENT_SOURCE],
    );

    if op_counts[IDX_PDP] > 0 || op_counts[IDX_RUBIK] > 0 {
        return Err(errno!(ENOSYS, "PDP/RUBIK op builder not yet enabled"));
    }

    // Allocate staging Vec<u8> for each non-empty processor type
    let mut prog_staging: [Vec<u8>; NUM_OP_TYPE] = core::array::from_fn(|pcer| {
        if op_counts[pcer] > 0 {
            if let Some(stride) = pcer_stride(pcer) {
                return vec![0u8; op_counts[pcer] * stride];
            }
        }
        Vec::new()
    });

    let mut resolver = AddrResolver::new(addrs);
    let input_num = resolver.input_num;
    let output_num = resolver.output_num;

    let mut pcer_pos = [0usize; NUM_OP_TYPE];
    let mut first_conv_hdr = [0u8; CONV_DEV_HDR_SIZE];
    let mut recent_lut_iova: u64 = 0;
    let mut event_sink_map = BTreeMap::new();
    let mut event_source_map = BTreeMap::new();
    let mut dsp_ops = BTreeMap::new();
    let mut raw_dsp_items: Vec<RawDspOpItem<'_>> = Vec::new();

    for i in 0..num_ops {
        let common = &common_table[i * DLA_COMMON_OP_DESC_SIZE..(i + 1) * DLA_COMMON_OP_DESC_SIZE];
        let op_type = op_desc_type(net.is_v1, common);
        let op_idx = op_desc_index(net.is_v1, common);
        let idx_usize = op_idx as usize;
        if idx_usize >= num_ops {
            return Err(errno!(EINVAL, "op_idx out of range"));
        }
        let op_bytes =
            &op_table[idx_usize * DLA_OP_CONTAINER_SIZE..(idx_usize + 1) * DLA_OP_CONTAINER_SIZE];
        let surf_bytes = &surf_table
            [idx_usize * DLA_SURF_CONTAINER_SIZE..(idx_usize + 1) * DLA_SURF_CONTAINER_SIZE];
        let pcer = dla_op_to_pcer(op_type).unwrap();
        let k = pcer_pos[pcer];

        match op_type {
            DLA_OP_EDMA => {
                let slot = &mut prog_staging[IDX_EDMA][k * EDMA_DEV_SIZE..(k + 1) * EDMA_DEV_SIZE];
                prepare_edma_op(&mut resolver, op_idx, op_bytes, surf_bytes, slot)?;
            }
            DLA_OP_CONV => {
                prepare_conv_op(
                    &mut resolver,
                    net.is_v1,
                    op_idx,
                    k,
                    common,
                    op_bytes,
                    surf_bytes,
                    &mut prog_staging[IDX_CONV],
                    &mut first_conv_hdr,
                )?;
            }
            DLA_OP_SDP => {
                let slot = &mut prog_staging[IDX_SDP][k * SDP_DEV_SIZE..(k + 1) * SDP_DEV_SIZE];
                prepare_sdp_op(
                    &mut resolver,
                    net.lut_data_idx,
                    &mut recent_lut_iova,
                    op_idx,
                    op_bytes,
                    surf_bytes,
                    slot,
                )?;
            }
            DLA_KMD_OP_DSP_0 | DLA_KMD_OP_DSP_1 | DLA_KMD_OP_DSP_2 | DLA_KMD_OP_DSP_3 => {
                let slot = &mut prog_staging[pcer][k * DSP_DEV_SIZE..(k + 1) * DSP_DEV_SIZE];
                dep_info_set_current_op(&mut slot[0..NPU_DEP_INFO_SIZE], op_idx);
                raw_dsp_items.push(RawDspOpItem {
                    core_id: (op_type - DLA_KMD_OP_DSP_0) as usize,
                    op_idx,
                    pcer_slot: k,
                    op_bytes,
                    surf_bytes,
                });
            }
            DLA_OP_EVENT_SINK => {
                let slot =
                    &mut prog_staging[IDX_EVENT_SINK][k * EVENT_DEV_SIZE..(k + 1) * EVENT_DEV_SIZE];
                prepare_event_op(op_idx, slot);
                let ev_idx = rd_i16(op_bytes, 0);
                event_sink_map.insert(op_idx, ev_idx);
            }
            DLA_OP_EVENT_SOURCE => {
                let slot = &mut prog_staging[IDX_EVENT_SOURCE]
                    [k * EVENT_DEV_SIZE..(k + 1) * EVENT_DEV_SIZE];
                prepare_event_op(op_idx, slot);
                let ev_idx = rd_i16(op_bytes, 0);
                if ev_idx >= 0 {
                    event_source_map.insert(ev_idx as u16, op_idx);
                }
            }
            _ => return Err(errno!(ENOSYS, "unsupported op")),
        }

        pcer_pos[pcer] += 1;
    }

    // Build DSP execution path: either true hardware Vision DSP offload (`HwDspModelState`)
    // or CPU software-DSP proxy (`ops_dsp.rs`), governed by `asterinas.dsp=...`.
    let mut hw_dsp: Option<HwDspModelState> = None;
    if !raw_dsp_items.is_empty() {
        let mode = dsp_mode();
        let mut use_sw_proxy = mode == DspMode::Disabled;
        if !use_sw_proxy {
            match HwDspModelState::build(&mut resolver, net.op_config_idx, &raw_dsp_items) {
                Ok((state, eval_params)) => {
                    for p in eval_params {
                        let pcer = IDX_KMD_DSP0 + p.core_id;
                        let slot = &mut prog_staging[pcer]
                            [p.pcer_slot * DSP_DEV_SIZE..(p.pcer_slot + 1) * DSP_DEV_SIZE];
                        dep_info_set_current_op(&mut slot[0..NPU_DEP_INFO_SIZE], p.op_idx);
                        dep_info_set_lut_addr(&mut slot[0..NPU_DEP_INFO_SIZE], p.eval_param);
                    }
                    hw_dsp = Some(state);
                    ostd::info!("ASTERINAS_NPU_DSP_MODE mode=hw ops={}", raw_dsp_items.len());
                }
                Err(err) if mode == DspMode::Auto => {
                    ostd::info!(
                        "ASTERINAS_NPU_DSP_FALLBACK mode=sw ops={} err={:?}",
                        raw_dsp_items.len(),
                        err
                    );
                    use_sw_proxy = true;
                }
                Err(err) => {
                    ostd::info!(
                        "ASTERINAS_NPU_DSP_ERR mode=hw ops={} err={:?}",
                        raw_dsp_items.len(),
                        err
                    );
                    return Err(err);
                }
            }
        }
        if use_sw_proxy {
            if let Ok(mb) = mbox::mailbox() {
                for item in &raw_dsp_items {
                    mb.ensure_sw_dsp_proxy(item.core_id);
                }
            }
            for item in &raw_dsp_items {
                let pcer = IDX_KMD_DSP0 + item.core_id;
                let slot = &mut prog_staging[pcer]
                    [item.pcer_slot * DSP_DEV_SIZE..(item.pcer_slot + 1) * DSP_DEV_SIZE];
                // Pack software-proxy `es_dsp_h2d_msg`: low32 = op_idx,
                // hi32 = command(1)|allow_eval(1<<4)|poll_mode(1<<5)|(op_idx<<21)
                let hi: u32 = 1 | (1 << 4) | (1 << 5) | ((item.op_idx & 0x7ff) << 21);
                let eval_param: u64 = (item.op_idx as u64) | ((hi as u64) << 32);
                dep_info_set_lut_addr(&mut slot[0..NPU_DEP_INFO_SIZE], eval_param);

                let plan = build_dsp_op_plan(
                    &mut resolver,
                    net.op_config_idx,
                    item.op_idx,
                    item.op_bytes,
                    item.surf_bytes,
                )?;
                dsp_ops.insert(item.op_idx, plan);
            }
            ostd::info!("ASTERINAS_NPU_DSP_MODE mode=sw ops={}", raw_dsp_items.len());
        }
    }

    // `parse_dep.c::dependency_consumer2producer`:
    let mut dep_pcer_cnt = [0usize; NUM_OP_TYPE];
    for i in 0..num_ops {
        let common = &common_table[i * DLA_COMMON_OP_DESC_SIZE..(i + 1) * DLA_COMMON_OP_DESC_SIZE];
        let op_type = op_desc_type(net.is_v1, common);
        let pcer = dla_op_to_pcer(op_type).unwrap();
        let k = dep_pcer_cnt[pcer];
        let dep_off = dep_info_offset_in_buf(pcer, k).ok_or_else(|| errno!(EINVAL))?;

        if pcer != IDX_CONV {
            init_npu_dep_info(&mut prog_staging[pcer][dep_off..dep_off + NPU_DEP_INFO_SIZE]);
        }
        if pcer == IDX_EVENT_SOURCE {
            dep_counts[i] = dep_counts[i].wrapping_add(1);
        }

        let (fused_cons, fused_ev) = consumer_info(net.is_v1, &common[2056..2120]);
        if fused_cons != INVALID_OP_INDEX && fused_ev == DLA_EVENT_OP_ENABLED {
            dep_info_set_enable_op(
                &mut prog_staging[pcer][dep_off..dep_off + NPU_DEP_INFO_SIZE],
                fused_cons,
            );
        }

        let mut pos = 0usize;
        for j in 0..NUM_OP_TYPE {
            let (cons, ev) = consumer_info(net.is_v1, &common[8 + j * 64..8 + (j + 1) * 64]);
            if cons == INVALID_OP_INDEX {
                continue;
            }
            if ev == DLA_EVENT_OP_PROGRAMMED && (cons as usize) < num_ops {
                dep_counts[cons as usize] = dep_counts[cons as usize].wrapping_sub(1);
            }
            if pcer == IDX_CONV {
                continue;
            }
            if ev == DLA_EVENT_OP_COMPLETED && pos < MAX_KMD_DEPCNT {
                dep_info_add_completion(
                    &mut prog_staging[pcer][dep_off..dep_off + NPU_DEP_INFO_SIZE],
                    j as u8,
                    cons,
                    pos,
                );
                pos += 1;
            }
        }

        dep_counts[i] = dep_counts[i].wrapping_add(1);
        dep_info_set_depcnt(
            &mut prog_staging[pcer][dep_off..dep_off + NPU_DEP_INFO_SIZE],
            dep_counts[i],
        );
        dep_pcer_cnt[pcer] += 1;
    }

    // Copy each non-empty program staging buffer into 32-bit Die-0 DMA RAM and build `hetero_ipc_frame_t` (2192 B).
    let mut prog_bufs: [Option<Arc<DmaBuf>>; NUM_OP_TYPE] = core::array::from_fn(|_| None);
    let mut frame_info = vec![0u8; HETERO_IPC_FRAME_SIZE];

    for pcer in 0..NUM_OP_TYPE {
        if op_counts[pcer] == 0 {
            continue;
        }
        let staging = &prog_staging[pcer];
        let dma = alloc_contiguous(staging.len())?;
        let dma_paddr = dma
            .contiguous_paddr()
            .ok_or_else(|| errno!(EINVAL, "npu program buffer is not contiguous"))?;
        dma.write_bytes(0, staging)?;
        dma.flush_cache();

        // `rockos-v6.6.y` `hetero_ipc_frame_t`:
        //   program_addr[11]: [u64; 11] @ 0 (88 B)
        //   num_remain_ops[11]: [u16; 11] @ 88 (22 B)
        //   next_conv_hdr: [u8; 16] @ 112
        //   op_dependency.num_op: u16 @ 128
        //   op_dependency.ref_count: [u8; 2048] @ 130 (4 bits per op)
        wr_u64(&mut frame_info, pcer * 8, dma_paddr as u64);
        wr_u16(&mut frame_info, 88 + pcer * 2, op_counts[pcer] as u16);
        if pcer == IDX_CONV {
            frame_info[112..112 + CONV_DEV_HDR_SIZE].copy_from_slice(&first_conv_hdr);
        }
        prog_bufs[pcer] = Some(dma);
    }
    wr_u16(&mut frame_info, 128, num_ops as u16); // op_dependency.num_op
    for (op, &cnt) in dep_counts.iter().enumerate().take(MAX_DTIM_DEPCNT) {
        let slot = op / 2;
        let shift = (op % 2) * 4;
        frame_info[130 + slot] |= (cnt & 0x0f) << shift;
    }

    let frame_info_active_len =
        (130 + num_ops.min(MAX_DTIM_DEPCNT).div_ceil(2) + 3).min(HETERO_IPC_FRAME_SIZE) & !3usize;

    let mut guard = eng_mutex.lock();
    let model_id = guard.next_model_id;
    guard.next_model_id = guard.next_model_id.wrapping_add(1).max(1);
    guard.models.insert(
        model_id,
        Arc::new(LoadedModel {
            input_num,
            output_num,
            frame_info,
            frame_info_active_len,
            _prog_bufs: prog_bufs,
            _pinned_static: resolver.into_pinned(),
            event_sink_map,
            event_source_map,
            dsp_ops,
            hw_dsp,
        }),
    );

    aster_logger::println!(
        "ASTERINAS_NPU_MODEL_LOADED id={} in={} out={} ops={}",
        model_id,
        input_num,
        output_num,
        num_ops
    );
    Ok(model_id)
}

pub(super) fn unload_model(model_id: u16) -> Result<()> {
    let eng_mutex = engine()?;
    let mut guard = eng_mutex.lock();
    guard.models.remove(&model_id);
    Ok(())
}

pub(super) fn submit_and_wait_frame(
    model_id: u16,
    io_descs_raw: &[u8],
) -> Result<FrameExecOutcome> {
    let eng_mutex = engine()?;
    let rt = e31::ensure_e31_booted().map_err(|_| errno!(ENODEV))?;
    let mb = mbox::mailbox().map_err(|_| errno!(ENODEV))?;

    let mut guard = eng_mutex.lock();
    let tiktok = guard.tiktok;
    guard.tiktok = (tiktok + 1) & 1;

    let model = Arc::clone(
        guard
            .models
            .get(&model_id)
            .ok_or_else(|| errno!(EINVAL, "invalid NPU model_id"))?,
    );
    let input_num = model.input_num;
    let _ = model.output_num;

    // Resolve runtime input/output DMA-BUFs into `io_addr_list[16]`.
    // Exact subrange `flush_range` is a zero-cost no-op for `O_SYNC` uncached
    // buffers and maintains full DMA coherence for cached buffers.
    let mut io_addrs = [0u64; MAX_IO_TENSORS];
    let mut frame_io = FrameIoBufs {
        slots: core::array::from_fn(|_| None),
    };
    let mut in_bufs: Vec<Arc<DmaBuf>> = Vec::new();
    let mut out_bufs: Vec<(Arc<DmaBuf>, usize, usize)> = Vec::new();
    let count = io_descs_raw.len() / ADDR_DESC_SIZE;
    for i in 0..count {
        let ad = AddrDesc::parse(&io_descs_raw[i * ADDR_DESC_SIZE..(i + 1) * ADDR_DESC_SIZE]);
        let off = ad.offset as usize;
        let len = ad.size as usize;
        if ad.flag == MEM_FLAG_INPUT {
            let slot = ad.bind_id as usize;
            if slot < MAX_IO_TENSORS {
                let buf = import_fd(ad.mem_fd)?;
                let paddr = buf
                    .contiguous_paddr()
                    .ok_or_else(|| errno!(EINVAL, "npu input dma-buf is not contiguous"))?;
                // Wait for any upstream cross-accelerator producer fence on this input buffer.
                if buf.resv().has_unsignalled(false) {
                    let _ = buf.resv().wait(false);
                }
                let flush_len = if len > 0 {
                    len
                } else {
                    buf.size().saturating_sub(off)
                };
                buf.flush_range(off, flush_len);
                in_bufs.push(Arc::clone(&buf));
                io_addrs[slot] = (paddr as u64).wrapping_add(ad.offset);
                frame_io.slots[slot] = Some((buf, off));
            }
        } else if ad.flag == MEM_FLAG_OUTPUT {
            let slot = (ad.bind_id as u32 + input_num) as usize;
            if slot < MAX_IO_TENSORS {
                let buf = import_fd(ad.mem_fd)?;
                let paddr = buf
                    .contiguous_paddr()
                    .ok_or_else(|| errno!(EINVAL, "npu output dma-buf is not contiguous"))?;
                let flush_len = if len > 0 {
                    len
                } else {
                    buf.size().saturating_sub(off)
                };
                buf.flush_range(off, flush_len);
                io_addrs[slot] = (paddr as u64).wrapping_add(ad.offset);
                frame_io.slots[slot] = Some((Arc::clone(&buf), off));
                out_bufs.push((buf, off, flush_len));
            }
        }
    }

    // Serialize `io_addrs` (128 B) and write only the active `frame_info` prefix + `io_addr_list` into E31 DTIMs
    let mut io_bytes = [0u8; NPU_IO_TENSOR_SIZE];
    for (i, &addr) in io_addrs.iter().enumerate() {
        wr_u64(&mut io_bytes, i * 8, addr);
    }
    write_iomem_slice(
        &rt.emission_dtim,
        EMISSION_FRAME_DESC_OFF + (tiktok as usize) * HETERO_IPC_FRAME_SIZE,
        &model.frame_info[..model.frame_info_active_len],
    );
    write_iomem_slice(
        &rt.program_dtim,
        PROGRAM_IO_ADDR_LIST_OFF + (tiktok as usize) * NPU_IO_TENSOR_SIZE,
        &io_bytes,
    );

    // If hardware Vision DSP offload is active for this model, ensure runtime I/O
    // DMA-BUFs are SMMU-mapped and patch any changed `es_dsp_flat1_desc` IOVAs
    // before E31 starts executing the DAG.
    if let Some(ref hw_dsp) = model.hw_dsp {
        hw_dsp.prepare_frame_io(&frame_io)?;
    }

    // Send `FRAME_READY` over `d0_mbox2` TX
    mb.send_to_e31(MsgPayload {
        msg_type: FRAME_READY,
        param: tiktok,
        lparam: 0,
    })
    .map_err(|_| errno!(EBUSY, "npu mailbox tx busy"))?;

    // Attach an active timeline fence to all in-flight input/output DMA-BUFs
    // only after submission succeeds so no early error path can leak an
    // unsignalled fence.
    let (_, frame_fence) = guard.timeline.alloc_fence();
    for buf in &in_bufs {
        buf.resv()
            .add_fence(Arc::clone(&frame_fence), DmaResvUsage::Read);
    }
    for (buf, _, _) in &out_bufs {
        buf.resv()
            .add_fence(Arc::clone(&frame_fence), DmaResvUsage::Write);
    }

    // Wait for `FRAME_DONE` (and handle E31->DSP proxy requests + `NOTIFY_EVENT_SINK_DONE`).
    let mut outcome = FrameExecOutcome {
        events: [-1i16; 4],
        event_count: 0,
        hw_error: 0,
    };
    let mut done = false;
    let mut dsp_proxied = 0u32;
    for _ in 0..3_000_000u32 {
        let mut activity = false;
        if let Some((d0, d1)) = mb.try_recv_from_e31() {
            activity = true;
            let msg = MsgPayload::from_u32(d0);
            let op_index = d1 & 0x7fff_ffff;
            match msg.msg_type {
                FRAME_DONE => {
                    outcome.hw_error = msg.lparam;
                    done = true;
                    break;
                }
                NOTIFY_EVENT_SINK_DONE => {
                    let ev_id = model.event_sink_map.get(&op_index).copied().unwrap_or(0);
                    if outcome.event_count < 4 {
                        outcome.events[outcome.event_count] = ev_id;
                        outcome.event_count += 1;
                    }
                    if msg.lparam != 0 {
                        outcome.hw_error = msg.lparam;
                    }
                }
                other => {
                    aster_logger::println!(
                        "ASTERINAS_NPU_MBOX_RX type={} param={:#x} lparam={:#x} d1={:#x}",
                        other,
                        msg.param,
                        msg.lparam,
                        d1
                    );
                }
            }
        }
        if model.hw_dsp.is_none() {
            for dsp_idx in 0..4 {
                if let Some((d0, _d1)) = mb.try_recv_dsp_from_e31(dsp_idx) {
                    activity = true;
                    dsp_proxied += 1;
                    if let Some(plan) = model.dsp_ops.get(&d0) {
                        if let Err(err) = execute_dsp_op(plan, &frame_io, &mut guard.dsp_scratch) {
                            aster_logger::println!(
                                "ASTERINAS_NPU_DSP_ERR model={} op={} err={:?}",
                                model_id,
                                d0,
                                err
                            );
                        }
                    }
                    let _ = mb.send_to_e31(MsgPayload {
                        msg_type: DSP_EVAL_DONE,
                        param: dsp_idx as u8,
                        lparam: 0,
                    });
                }
            }
        }
        if !activity {
            core::hint::spin_loop();
        }
    }
    let _ = dsp_proxied;

    // Flush output DMA-BUFs (exact tensor subranges) so CPU reads coherent NPU results.
    for (buf, off, flush_len) in &out_bufs {
        buf.flush_range(*off, *flush_len);
    }

    if done {
        let _ = guard.timeline.advance();
    } else {
        frame_fence.signal_error(-110, 0);
    }

    if !done {
        if let Some(ref hw_dsp) = model.hw_dsp {
            hw_dsp.log_timeout_diagnostics();
        }
        let (tx_fifo, tx_d1, rx_fifo, dsp0_fifo) = mb.debug_status();
        let em_sig = rt.emission_dtim.read_once::<u32>(0).unwrap_or(0);
        let pr_sig = rt.program_dtim.read_once::<u32>(0).unwrap_or(0);
        let rem_base = EMISSION_FRAME_DESC_OFF + (tiktok as usize) * HETERO_IPC_FRAME_SIZE + 88;
        let rem = |p: usize| -> u16 {
            let w = rt
                .emission_dtim
                .read_once::<u32>(rem_base + (p / 2) * 4)
                .unwrap_or(0);
            if p % 2 == 0 {
                (w & 0xffff) as u16
            } else {
                (w >> 16) as u16
            }
        };
        let sdp_io = IoMem::acquire(0x51d5_b000..0x51d5_b0d0).ok();
        let sdp_st = sdp_io
            .as_ref()
            .and_then(|io| io.read_once::<u32>(0x00).ok())
            .unwrap_or(0xdead);
        let srdma_io = IoMem::acquire(0x51d5_a000..0x51d5_a080).ok();
        let sdp_rdma_st = srdma_io
            .as_ref()
            .and_then(|io| io.read_once::<u32>(0x00).ok())
            .unwrap_or(0xdead);
        let drp_st = IoMem::acquire(0x51d3_a000..0x51d3_a050)
            .ok()
            .and_then(|io| {
                Some((
                    io.read_once::<u32>(0x00).unwrap_or(0),
                    io.read_once::<u32>(0x04).unwrap_or(0),
                    io.read_once::<u32>(0x44).unwrap_or(0),
                ))
            })
            .unwrap_or((0xdead, 0xdead, 0xdead));
        ostd::info!(
            "ASTERINAS_NPU_TIMEOUT model={} tiktok={} dsp_ops={} rem=[E={},C={},S={},D0={},EvS={}] hw=[sdp={:#x},srdma={:#x},drp=({:#x},{:#x},{:#x})]",
            model_id,
            tiktok,
            dsp_proxied,
            rem(IDX_EDMA),
            rem(IDX_CONV),
            rem(IDX_SDP),
            rem(IDX_KMD_DSP0),
            rem(IDX_EVENT_SINK),
            sdp_st,
            sdp_rdma_st,
            drp_st.0,
            drp_st.1,
            drp_st.2,
        );
        if let Some(sdp) = sdp_io {
            let ptr_before = sdp.read_once::<u32>(0x04).unwrap_or(0);
            let _ = sdp.write_once(0x04, &0u32);
            aster_logger::println!(
                "ASTERINAS_NPU_SDP_G0 ptr={:#x} en={:#x} whc=({},{},{}) bs=({:#x},{:#x},{:#x}) bn={:#x} ew={:#x} feat={:#x} dfmt={:#x}",
                ptr_before,
                sdp.read_once::<u32>(0x38).unwrap_or(0),
                sdp.read_once::<u32>(0x3c).unwrap_or(0),
                sdp.read_once::<u32>(0x40).unwrap_or(0),
                sdp.read_once::<u32>(0x44).unwrap_or(0),
                sdp.read_once::<u32>(0x58).unwrap_or(0),
                sdp.read_once::<u32>(0x5c).unwrap_or(0),
                sdp.read_once::<u32>(0x64).unwrap_or(0),
                sdp.read_once::<u32>(0x6c).unwrap_or(0),
                sdp.read_once::<u32>(0x80).unwrap_or(0),
                sdp.read_once::<u32>(0xb0).unwrap_or(0),
                sdp.read_once::<u32>(0xbc).unwrap_or(0),
            );
            let _ = sdp.write_once(0x04, &1u32);
            aster_logger::println!(
                "ASTERINAS_NPU_SDP_G1 en={:#x} whc=({},{},{}) bs={:#x} feat={:#x} dfmt={:#x}",
                sdp.read_once::<u32>(0x38).unwrap_or(0),
                sdp.read_once::<u32>(0x3c).unwrap_or(0),
                sdp.read_once::<u32>(0x40).unwrap_or(0),
                sdp.read_once::<u32>(0x44).unwrap_or(0),
                sdp.read_once::<u32>(0x58).unwrap_or(0),
                sdp.read_once::<u32>(0xb0).unwrap_or(0),
                sdp.read_once::<u32>(0xbc).unwrap_or(0),
            );
        }
        if let Some(srdma) = srdma_io {
            aster_logger::println!(
                "ASTERINAS_NPU_SRDMA ptr={:#x} en={:#x} whc=({},{},{}) src=({:#x},{:#x},ls={},ss={}) brdma={:#x} bs=({:#x},{:#x},ls={},ss={}) nrdma={:#x} erdma={:#x} feat={:#x} dmacfg={:#x}",
                srdma.read_once::<u32>(0x04).unwrap_or(0),
                srdma.read_once::<u32>(0x08).unwrap_or(0),
                srdma.read_once::<u32>(0x0c).unwrap_or(0),
                srdma.read_once::<u32>(0x10).unwrap_or(0),
                srdma.read_once::<u32>(0x14).unwrap_or(0),
                srdma.read_once::<u32>(0x18).unwrap_or(0),
                srdma.read_once::<u32>(0x1c).unwrap_or(0),
                srdma.read_once::<u32>(0x20).unwrap_or(0),
                srdma.read_once::<u32>(0x24).unwrap_or(0),
                srdma.read_once::<u32>(0x28).unwrap_or(0),
                srdma.read_once::<u32>(0x2c).unwrap_or(0),
                srdma.read_once::<u32>(0x30).unwrap_or(0),
                srdma.read_once::<u32>(0x34).unwrap_or(0),
                srdma.read_once::<u32>(0x38).unwrap_or(0),
                srdma.read_once::<u32>(0x40).unwrap_or(0),
                srdma.read_once::<u32>(0x58).unwrap_or(0),
                srdma.read_once::<u32>(0x70).unwrap_or(0),
                srdma.read_once::<u32>(0x74).unwrap_or(0),
            );
        }
        return Err(errno!(ETIMEDOUT, "NPU frame execution timed out"));
    }

    Ok(outcome)
}

pub(super) fn send_event_source(model_id: u16, event_val: u16) -> Result<()> {
    let eng_mutex = engine()?;
    let mb = mbox::mailbox().map_err(|_| errno!(ENODEV))?;
    let guard = eng_mutex.lock();
    let tiktok = (guard.tiktok + 1) & 1;
    let model = guard
        .models
        .get(&model_id)
        .ok_or_else(|| errno!(EINVAL, "invalid NPU model_id"))?;
    let &op_idx = model
        .event_source_map
        .get(&event_val)
        .ok_or_else(|| errno!(EINVAL, "invalid event_source_val"))?;
    mb.send_to_e31(MsgPayload {
        msg_type: MSG_DEC_OP_REF,
        param: tiktok | ((IDX_EVENT_SOURCE as u8) << 4),
        lparam: op_idx as u16,
    })
    .map_err(|_| errno!(EBUSY))
}

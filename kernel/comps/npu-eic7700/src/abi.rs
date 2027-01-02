// SPDX-License-Identifier: MPL-2.0

//! Exact C-ABI constants and binary readers/writers for the ESWIN EIC7700X NPU
//! (`dla_interface.h`, `hetero_common.h`, `hetero_ipc.h`).
//!
//! All sizes and offsets are verified against ESWIN's Linux 6.6.18 headers on LP64.

// DLA operation types (`dla_interface.h`)
pub(super) const DLA_OP_EDMA: u8 = 0;
pub(super) const DLA_OP_CONV: u8 = 1;
pub(super) const DLA_OP_SDP: u8 = 2;
pub(super) const DLA_OP_PDP: u8 = 3;
pub(super) const DLA_OP_RUBIK: u8 = 4;
pub(super) const DLA_KMD_OP_DSP_0: u8 = 5;
pub(super) const DLA_KMD_OP_DSP_1: u8 = 6;
pub(super) const DLA_KMD_OP_DSP_2: u8 = 7;
pub(super) const DLA_KMD_OP_DSP_3: u8 = 8;
pub(super) const DLA_OP_EVENT_SINK: u8 = 9;
pub(super) const DLA_OP_EVENT_SOURCE: u8 = 10;

// Processor / E31 array indices (`hetero_processor.h`)
pub(super) const IDX_EDMA: usize = 0;
pub(super) const IDX_CONV: usize = 1;
pub(super) const IDX_SDP: usize = 2;
pub(super) const IDX_PDP: usize = 3;
pub(super) const IDX_RUBIK: usize = 4;
pub(super) const IDX_KMD_DSP0: usize = 5;
pub(super) const IDX_KMD_DSP1: usize = 6;
pub(super) const IDX_KMD_DSP2: usize = 7;
pub(super) const IDX_KMD_DSP3: usize = 8;
pub(super) const IDX_EVENT_SINK: usize = 9;
pub(super) const IDX_EVENT_SOURCE: usize = 10;
pub(super) const NUM_OP_TYPE: usize = 11;

// Memory types (`dla_interface.h`)
#[expect(dead_code)]
pub(super) const DLA_MEM_MC: u16 = 0;
pub(super) const DLA_MEM_CV: u16 = 1;
pub(super) const DLA_MEM_HW: u16 = 2;

// Event types
pub(super) const DLA_EVENT_OP_COMPLETED: u8 = 1;
pub(super) const DLA_EVENT_OP_PROGRAMMED: u8 = 2;
pub(super) const DLA_EVENT_OP_ENABLED: u8 = 3;

// Address list flags (`hetero_ioctl.h`)
pub(super) const MEM_FLAG_INPUT: i32 = 1;
pub(super) const MEM_FLAG_OUTPUT: i32 = 2;

// IPC channel event types (`hetero_ipc.h`)
pub(super) const FRAME_READY: u8 = 0;
pub(super) const FRAME_DONE: u8 = 1;
pub(super) const NOTIFY_EVENT_SINK_DONE: u8 = 3;
pub(super) const DSP_EVAL_DONE: u8 = 14;

// Verified C-ABI struct sizes (bytes) matching `eic7700_die0_e31_fw` (`rockos-v6.6.y`)
pub(super) const NPU_DEP_INFO_SIZE: usize = 32;
pub(super) const CONV_DEV_HDR_SIZE: usize = 16;
pub(super) const CONV_EMISSION_SIZE: usize = 48;
pub(super) const CONV_PROGRAM_SIZE: usize = 48;
pub(super) const RDMA_DEV_COM_INF_SIZE: usize = 48;
pub(super) const MAX_CONV_PROG_DATA_SIZE: usize = 1888;
pub(super) const EDMA_DEV_SIZE: usize = 112;
pub(super) const SDP_DEV_SIZE: usize = 384;
pub(super) const DSP_DEV_SIZE: usize = 48;
pub(super) const EVENT_DEV_SIZE: usize = 48;
pub(super) const HETERO_IPC_FRAME_SIZE: usize = 2192;
pub(super) const MAX_DTIM_DEPCNT: usize = 4096;
pub(super) const NPU_IO_TENSOR_SIZE: usize = 128; // 16 * u64 per tiktok (`e31_program.elf` `slli a5,a2,4`)
pub(super) const DLA_COMMON_OP_DESC_SIZE: usize = 2176;
pub(super) const DLA_OP_CONTAINER_SIZE: usize = 1984;
pub(super) const DLA_SURF_CONTAINER_SIZE: usize = 1024;
pub(super) const LUT_DEV_SIZE: usize = 688;
pub(super) const MAX_KMD_DEPCNT: usize = 7;

// Verified E31 DTIM offsets (`rockos-v6.6.y` `hetero_ipc.h` + `e31_emission.elf`)
pub(super) const EMISSION_HOST_BASE_ADDR_OFF: usize = 1568;
pub(super) const EMISSION_FRAME_DESC_OFF: usize = 1680;
pub(super) const PROGRAM_IO_ADDR_LIST_OFF: usize = 1680;

pub(super) const INVALID_OP_INDEX: u32 = 0xffff_ffff;
pub(super) const INVALID_OP_INDEX_U16: u16 = 0xffff;
pub(super) const INVALID_TENSOR_IDX: u8 = 0xff;
pub(super) const NPU_SPRAM_PHYS_BASE: u64 = 0x5900_0000;

#[inline]
pub(super) fn rd_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
#[inline]
pub(super) fn rd_i16(b: &[u8], off: usize) -> i16 {
    i16::from_le_bytes([b[off], b[off + 1]])
}
#[inline]
pub(super) fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
#[inline]
pub(super) fn rd_i32(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
#[inline]
pub(super) fn rd_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}
#[inline]
pub(super) fn wr_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}
#[inline]
pub(super) fn wr_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
#[inline]
pub(super) fn wr_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[derive(Clone, Copy, Debug)]
pub(super) struct DataCube {
    pub(super) mem_type: u16,
    pub(super) address: i16,
    pub(super) offset: u32,
    pub(super) size: u32,
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) channel: u16,
    pub(super) line_stride: u32,
    pub(super) surf_stride: u32,
}

impl DataCube {
    pub(super) fn parse(b: &[u8]) -> Self {
        Self {
            mem_type: rd_u16(b, 0),
            address: rd_i16(b, 2),
            offset: rd_u32(b, 4),
            size: rd_u32(b, 8),
            width: rd_u16(b, 14),
            height: rd_u16(b, 16),
            channel: rd_u16(b, 18),
            line_stride: rd_u32(b, 22),
            surf_stride: rd_u32(b, 26),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct NetworkDesc {
    pub(super) is_v1: bool,
    pub(super) num_operations: u32,
    pub(super) op_desc_idx: i16,
    pub(super) surf_desc_idx: i16,
    pub(super) dep_graph_idx: i16,
    pub(super) lut_data_idx: i16,
    pub(super) op_config_idx: i16,
}

impl NetworkDesc {
    pub(super) fn parse(b: &[u8]) -> Self {
        let major = b[0];
        let is_v1 = major >= 1;
        let num_operations = if is_v1 {
            rd_u32(b, 64)
        } else {
            rd_u16(b, 78) as u32
        };
        Self {
            is_v1,
            num_operations,
            op_desc_idx: rd_i16(b, 68),
            surf_desc_idx: rd_i16(b, 70),
            dep_graph_idx: rd_i16(b, 72),
            lut_data_idx: rd_i16(b, 74),
            op_config_idx: rd_i16(b, 76),
        }
    }
}

pub(super) fn op_desc_index(is_v1: bool, common: &[u8]) -> u32 {
    if is_v1 {
        rd_u32(common, 0)
    } else {
        let idx = rd_i16(common, 0);
        if idx < 0 {
            INVALID_OP_INDEX
        } else {
            idx as u32
        }
    }
}

pub(super) fn op_desc_type(is_v1: bool, common: &[u8]) -> u8 {
    if is_v1 { common[5] } else { common[3] }
}

pub(super) fn op_desc_dep_cnt(is_v1: bool, common: &[u8]) -> u8 {
    if is_v1 { common[6] } else { common[4] }
}

/// Returns `(consumer_op_idx, event)` from `struct dla_consumer` (64 bytes).
pub(super) fn consumer_info(is_v1: bool, consumer_bytes: &[u8]) -> (u32, u8) {
    if is_v1 {
        (rd_u32(consumer_bytes, 0), consumer_bytes[4])
    } else {
        let idx = rd_i16(consumer_bytes, 0);
        let u = if idx < 0 {
            INVALID_OP_INDEX
        } else {
            idx as u32
        };
        (u, consumer_bytes[2])
    }
}

pub(super) fn dla_op_to_pcer(op_type: u8) -> Option<usize> {
    match op_type {
        DLA_OP_EDMA => Some(IDX_EDMA),
        DLA_OP_CONV => Some(IDX_CONV),
        DLA_OP_SDP => Some(IDX_SDP),
        DLA_OP_PDP => Some(IDX_PDP),
        DLA_OP_RUBIK => Some(IDX_RUBIK),
        DLA_KMD_OP_DSP_0 => Some(IDX_KMD_DSP0),
        DLA_KMD_OP_DSP_1 => Some(IDX_KMD_DSP1),
        DLA_KMD_OP_DSP_2 => Some(IDX_KMD_DSP2),
        DLA_KMD_OP_DSP_3 => Some(IDX_KMD_DSP3),
        DLA_OP_EVENT_SINK => Some(IDX_EVENT_SINK),
        DLA_OP_EVENT_SOURCE => Some(IDX_EVENT_SOURCE),
        _ => None,
    }
}

/// Initialize a 32-byte `npu_dep_info_t` buffer (`rockos-v6.6.y`) to invalid consumer indices.
/// Layout: `depcnt: u16 @ 0`, `current_op_idx: u16 @ 2`, `enable_op_idx: u16 @ 4`,
/// `completion_event_bitmap: u16 @ 6`, `completion_op_idx[8]: [u16; 8] @ 8..24`,
/// `lut_address/dsp_eval_param: u64 @ 24..32`.
pub(super) fn init_npu_dep_info(dst: &mut [u8]) {
    wr_u16(dst, 4, INVALID_OP_INDEX_U16); // enable_op_idx
    for k in 0..8 {
        wr_u16(dst, 8 + k * 2, INVALID_OP_INDEX_U16);
    }
}

/// Set `completion_event_bitmap` (`u16 @ 6`) and `completion_op_idx[pos]` (`u16 @ 8 + pos*2`).
pub(super) fn dep_info_add_completion(dst: &mut [u8], dla_op_type: u8, consumer: u32, pos: usize) {
    if pos >= MAX_KMD_DEPCNT {
        return;
    }
    let bm = rd_u16(dst, 6) | (1u16 << dla_op_type);
    wr_u16(dst, 6, bm);
    wr_u16(dst, 8 + pos * 2, consumer as u16);
}

/// Write `depcnt` (`u16 @ 0`) of `npu_dep_info_t`.
pub(super) fn dep_info_set_depcnt(dst: &mut [u8], depcnt: u8) {
    wr_u16(dst, 0, depcnt as u16);
}

/// Write `current_op_idx` (`u16 @ 2`) of `npu_dep_info_t`.
pub(super) fn dep_info_set_current_op(dst: &mut [u8], op_idx: u32) {
    wr_u16(dst, 2, op_idx as u16);
}

/// Write `enable_op_idx` (`u16 @ 4`) of `npu_dep_info_t`.
pub(super) fn dep_info_set_enable_op(dst: &mut [u8], consumer: u32) {
    wr_u16(dst, 4, consumer as u16);
}

/// Write `lut_address` / `dsp_eval_param` (`u64 @ 24`) of `npu_dep_info_t`.
pub(super) fn dep_info_set_lut_addr(dst: &mut [u8], lut_addr: u64) {
    wr_u64(dst, 24, lut_addr);
}

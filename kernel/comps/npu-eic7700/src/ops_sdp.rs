// SPDX-License-Identifier: MPL-2.0

//! Safe Rust port of ESWIN `sdp.c` (`sdp_tensor_unfold` + `dla_sdp_prepare_prog_data`).

use aster_core::prelude::*;

use super::{
    abi::{
        DLA_MEM_HW, DataCube, INVALID_TENSOR_IDX, LUT_DEV_SIZE, NPU_DEP_INFO_SIZE,
        dep_info_set_current_op, dep_info_set_lut_addr, rd_i16, rd_i32, rd_u16, rd_u32, wr_u32,
        wr_u64,
    },
    engine::AddrResolver,
};

// `dla_sdp_op` constants (`dla_interface.h`)
const SDP_OP_NONE: u8 = 0;
const SDP_OP_MUL: u8 = 1;
const SDP_OP_ADD: u8 = 2;
const SDP_OP_BOTH: u8 = 3;

const SDP_OP_PER_LAYER: u8 = 0;
const CONV_MODE_WINOGRAD: u8 = 1;
const ACTIVATION_RELU: u8 = 1;
const ACTIVATION_LUT: u8 = 2;
const ACTIVATION_PRELU: u8 = 3;

// `sdp_program_t` register indices (`sdp_regs.h`)
const D_DATA_CUBE_WIDTH: usize = 0;
const D_DATA_CUBE_HEIGHT: usize = 1;
const D_DATA_CUBE_CHANNEL: usize = 2;
const D_DST_BASE_ADDR_HIGH: usize = 3;
const D_DST_BASE_ADDR_LOW: usize = 4;
const D_DST_LINE_STRIDE: usize = 5;
const D_DST_SURFACE_STRIDE: usize = 6;
const D_DP_BS_CFG: usize = 7;
const D_DP_BS_ALU_CFG: usize = 8;
const D_DP_BS_ALU_SRC_VALUE: usize = 9;
const D_DP_BS_MUL_SRC_VALUE: usize = 10;
const D_DP_BS_MUL_CFG: usize = 11;
const D_DP_BN_CFG: usize = 12;
const D_DP_BN_ALU_CFG: usize = 13;
const D_DP_BN_ALU_SRC_VALUE: usize = 14;
const D_DP_BN_MUL_SRC_VALUE: usize = 15;
const D_DP_BN_MUL_CFG: usize = 16;
const D_DP_EW_CFG: usize = 17;
const D_DP_EW_ALU_CFG: usize = 18;
const D_DP_EW_ALU_SRC_VALUE: usize = 19;
const D_DP_EW_ALU_CVT_OFFSET_VALUE: usize = 20;
const D_DP_EW_ALU_CVT_SCALE_VALUE: usize = 21;
const D_DP_EW_ALU_CVT_TRUNCATE_VALUE: usize = 22;
const D_DP_EW_MUL_CFG: usize = 23;
const D_DP_EW_MUL_SRC_VALUE: usize = 24;
const D_DP_EW_MUL_CVT_OFFSET_VALUE: usize = 25;
const D_DP_EW_MUL_CVT_SCALE_VALUE: usize = 26;
const D_DP_EW_MUL_CVT_TRUNCATE_VALUE: usize = 27;
const D_DP_EW_TRUNCATE_VALUE: usize = 28;
const D_FEATURE_MODE_CFG: usize = 29;
const D_DST_BATCH_STRIDE: usize = 31;
const D_DATA_FORMAT: usize = 32;
const D_CVT_OFFSET: usize = 33;
const D_CVT_SCALE: usize = 34;
const D_CVT_SHIFT: usize = 35;

// Post-DRP register indices (`sdp_regs.h`)
const DRP_G_STRIDE_SRAM: usize = 0;
const DRP_N_STRIDE_SRAM: usize = 1;
const DRP_H_STRIDE_SRAM: usize = 2;
const DRP_C_STRIDE_SRAM: usize = 3;
const DRP_W_EXT_STRIDE: usize = 4;
const DRP_LAYER_PARA_L: usize = 5;
const DRP_LAYER_PARA_H: usize = 6;
const DRP_OMAP_PARA_L: usize = 7;
const DRP_CTRL: usize = 8;
const DRP_SPLIT: usize = 9;
const DRP_PARTIAL_WIDTH: usize = 10;
const DRP_SRAM_LOOP_PARA_H: usize = 11;
const DRP_SRAM_LOOP_PARA_L: usize = 12;
const DRP_BASE_ADDR_H: usize = 13;
const DRP_BASE_ADDR_L: usize = 14;
const DRP_OP_EN_TRIG: usize = 15;

// SDP RDMA register indices (`sdp_regs.h`)
const RDMA_WIDTH: usize = 0;
const RDMA_HEIGHT: usize = 1;
const RDMA_CHANNEL: usize = 2;
const RDMA_SRC_LO: usize = 3;
const RDMA_SRC_HI: usize = 4;
const RDMA_SRC_LINE_STRIDE: usize = 5;
const RDMA_SRC_SURF_STRIDE: usize = 6;
const RDMA_BRDMA_CFG: usize = 7;
const RDMA_NRDMA_CFG: usize = 8;
const RDMA_BS_LO: usize = 9;
const RDMA_BS_HI: usize = 10;
const RDMA_BS_LINE_STRIDE: usize = 11;
const RDMA_BS_SURF_STRIDE: usize = 12;
const RDMA_BN_LO: usize = 14;
const RDMA_BN_HI: usize = 15;
const RDMA_BN_LINE_STRIDE: usize = 16;
const RDMA_BN_SURF_STRIDE: usize = 17;
const RDMA_ERDMA_CFG: usize = 19;
const RDMA_EW_LO: usize = 20;
const RDMA_EW_HI: usize = 21;
const RDMA_EW_LINE_STRIDE: usize = 22;
const RDMA_EW_SURF_STRIDE: usize = 23;
const RDMA_FEATURE_MODE_CFG: usize = 25;
const RDMA_SRC_DMA_CFG: usize = 26;

// Lookup maps matching `sdp.c`
const MAP_ENA: [u32; 2] = [1, 0]; // DISABLE_YES=1, DISABLE_NO=0
const MAP_BYPASS: [u32; 2] = [1, 0]; // BYPASS_YES=1, BYPASS_NO=0
const MAP_ALU_SRC: [u32; 2] = [1, 0]; // MEM=1 (per_layer=false), REG=0 (per_layer=true)
const MAP_ALU_OP: [u32; 4] = [0, 1, 2, 3]; // MAX, MIN, SUM, EQL
const MAP_OP_TYPE: [u32; 4] = [0, 0, 1, 2]; // MUL, MUL, ALU, BOTH
const MAP_ELEM_SIZE: [u32; 3] = [0, 1, 1]; // ONE_BYTE, TWO_BYTE, TWO_BYTE
const MAP_OP_MODE: [u32; 3] = [1, 0, 1]; // PER_ELEMENT, PER_KERNEL, PER_ELEMENT
const MAP_RAM_TYPE: [u32; 2] = [1, 0]; // MC=1, CV=0
const MAP_PROC_PREC: [[u32; 3]; 3] = [[0, 0, 2], [0, 1, 2], [0, 1, 2]];

#[derive(Clone, Copy)]
struct SdpSubOp {
    enable: u8,
    alu_type: u8,
    op_type: u8,
    mode: u8,
    act: u8,
    shift_value: u8,
    truncate: u8,
    precision: u8,
    alu_operand: u32,
    mul_operand: u32,
    alu_cvt_scale: u32,
    alu_cvt_trunc: u32,
    alu_cvt_ena: u8,
    alu_cvt_off: u32,
    mul_cvt_scale: u32,
    mul_cvt_trunc: u32,
    mul_cvt_ena: u8,
    mul_cvt_off: u32,
}

impl SdpSubOp {
    fn parse(b: &[u8]) -> Self {
        Self {
            enable: b[0],
            alu_type: b[1],
            op_type: b[2],
            mode: b[3],
            act: b[4],
            shift_value: b[5],
            truncate: b[6],
            precision: b[7],
            alu_operand: rd_i32(b, 8) as u32,
            mul_operand: rd_i32(b, 12) as u32,
            // `cvt` at offset 16: `alu_cvt` (64B) then `mul_cvt` (64B)
            // `dla_cvt_param`: scale:i16@0, truncate:u8@2, enable:u8@3, offset:i32@4
            alu_cvt_scale: rd_i16(b, 16) as i32 as u32,
            alu_cvt_trunc: b[18] as u32,
            alu_cvt_ena: b[19],
            alu_cvt_off: rd_i32(b, 20) as u32,
            mul_cvt_scale: rd_i16(b, 80) as i32 as u32,
            mul_cvt_trunc: b[82] as u32,
            mul_cvt_ena: b[83],
            mul_cvt_off: rd_i32(b, 84) as u32,
        }
    }
}

pub(super) fn prepare_sdp_op(
    resolver: &mut AddrResolver,
    lut_data_idx: i16,
    recent_lut_iova: &mut u64,
    op_idx: u32,
    op_bytes: &[u8],
    surf_bytes: &[u8],
    out_dev: &mut [u8],
) -> Result<()> {
    let src_cube = DataCube::parse(&surf_bytes[0..64]);
    let x1_cube = DataCube::parse(&surf_bytes[64..128]);
    let x2_cube = DataCube::parse(&surf_bytes[128..192]);
    let y_cube = DataCube::parse(&surf_bytes[192..256]);
    let dst_cube = DataCube::parse(&surf_bytes[256..320]);

    let src_prec = (op_bytes[0] as usize).min(2);
    let dst_prec = (op_bytes[1] as usize).min(2);
    let lut_index = rd_i16(op_bytes, 2);
    let out_cvt_scale = rd_i16(op_bytes, 4) as i32 as u32;
    let out_cvt_trunc = op_bytes[6] as u32;
    let out_cvt_off = rd_i32(op_bytes, 8) as u32;
    let conv_mode = op_bytes[68];
    let batch_num = op_bytes[69];
    let batch_stride = rd_u32(op_bytes, 72);
    let x1_op = SdpSubOp::parse(&op_bytes[76..268]);
    let x2_op = SdpSubOp::parse(&op_bytes[268..460]);
    let y_op = SdpSubOp::parse(&op_bytes[460..652]);
    let drp = &op_bytes[652..780];

    let fly = src_cube.mem_type == DLA_MEM_HW;
    let out_dma_ena = dst_cube.mem_type != DLA_MEM_HW;
    let x1_rdma_ena =
        x1_op.enable != 0 && x1_op.op_type != SDP_OP_NONE && x1_op.mode != SDP_OP_PER_LAYER;
    let x2_rdma_ena =
        x2_op.enable != 0 && x2_op.op_type != SDP_OP_NONE && x2_op.mode != SDP_OP_PER_LAYER;
    let y_rdma_ena =
        y_op.enable != 0 && y_op.op_type != SDP_OP_NONE && y_op.mode != SDP_OP_PER_LAYER;
    let rdma = (!fly) || x1_rdma_ena || x2_rdma_ena || y_rdma_ena;

    dep_info_set_current_op(&mut out_dev[0..NPU_DEP_INFO_SIZE], op_idx);

    if lut_index >= 0 {
        let (mut lut_addr, _) = resolver.resolve_index_offset(
            lut_data_idx,
            (lut_index as u32).wrapping_mul(LUT_DEV_SIZE as u32),
        )?;
        if *recent_lut_iova == lut_addr {
            lut_addr = 0;
        } else {
            *recent_lut_iova = lut_addr;
        }
        dep_info_set_lut_addr(&mut out_dev[0..NPU_DEP_INFO_SIZE], lut_addr);
    }

    let prog = &mut out_dev[NPU_DEP_INFO_SIZE..];
    // Tensor indices at offsets 340..346
    prog[340] = INVALID_TENSOR_IDX;
    prog[341] = INVALID_TENSOR_IDX;
    prog[342] = INVALID_TENSOR_IDX;
    prog[343] = INVALID_TENSOR_IDX;
    prog[344] = INVALID_TENSOR_IDX;
    prog[345] = u8::from(rdma);

    let mut bm: u64 = 0;
    let mut drp_bm: u64 = 0;
    let mut rdma_bm: u64 = 0;

    let set_reg = |p: &mut [u8], b: &mut u64, idx: usize, v: u32| {
        wr_u32(p, 24 + idx * 4, v);
        *b |= 1u64 << idx;
    };
    let set_drp = |p: &mut [u8], b: &mut u64, idx: usize, v: u32| {
        wr_u32(p, 168 + idx * 4, v);
        *b |= 1u64 << idx;
    };
    let set_rdma = |p: &mut [u8], b: &mut u64, idx: usize, v: u32| {
        wr_u32(p, 232 + idx * 4, v);
        *b |= 1u64 << idx;
    };

    // Post-DRP configuration (`sdp_post_drp_handle`)
    if out_dma_ena {
        set_drp(
            prog,
            &mut drp_bm,
            DRP_G_STRIDE_SRAM,
            rd_u32(drp, 8).wrapping_sub(1),
        );
        set_drp(
            prog,
            &mut drp_bm,
            DRP_N_STRIDE_SRAM,
            rd_u32(drp, 12).wrapping_sub(1),
        );
        set_drp(
            prog,
            &mut drp_bm,
            DRP_H_STRIDE_SRAM,
            rd_u32(drp, 16).wrapping_sub(1),
        );
        set_drp(
            prog,
            &mut drp_bm,
            DRP_C_STRIDE_SRAM,
            rd_u32(drp, 20).wrapping_sub(1),
        );
        set_drp(
            prog,
            &mut drp_bm,
            DRP_W_EXT_STRIDE,
            rd_u32(drp, 24).wrapping_sub(1),
        );
        let n = rd_u32(drp, 28);
        let e = rd_u32(drp, 32);
        let m = rd_u32(drp, 36);
        let f = rd_u32(drp, 40);
        let c0 = rd_u32(drp, 44);
        let type_16 = rd_u32(drp, 56);
        let surf_double = rd_u32(drp, 60);
        let split_num = rd_u32(drp, 64);
        let f_lst = rd_u16(drp, 68) as u32;
        let f_mid = rd_u16(drp, 70) as u32;
        let f_fst = rd_u16(drp, 72) as u32;
        let e4_all = rd_u16(drp, 76) as u32;
        let m3_all = rd_u16(drp, 78) as u32;
        let n3_all = rd_u16(drp, 80) as u32;
        let g3_all = rd_u16(drp, 82) as u32;

        set_drp(
            prog,
            &mut drp_bm,
            DRP_LAYER_PARA_L,
            (n.wrapping_sub(1) << 16) | e.wrapping_sub(1),
        );
        set_drp(
            prog,
            &mut drp_bm,
            DRP_LAYER_PARA_H,
            (m.wrapping_sub(1) << 16) | f.wrapping_sub(1),
        );
        set_drp(prog, &mut drp_bm, DRP_OMAP_PARA_L, c0.wrapping_sub(1));
        set_drp(prog, &mut drp_bm, DRP_CTRL, (surf_double << 1) | type_16);
        set_drp(prog, &mut drp_bm, DRP_SPLIT, split_num.wrapping_sub(1));
        set_drp(
            prog,
            &mut drp_bm,
            DRP_PARTIAL_WIDTH,
            (f_lst.wrapping_sub(1) << 20) | (f_mid.wrapping_sub(1) << 10) | f_fst.wrapping_sub(1),
        );
        set_drp(
            prog,
            &mut drp_bm,
            DRP_SRAM_LOOP_PARA_H,
            (e4_all.wrapping_sub(1) << 16) | m3_all.wrapping_sub(1),
        );
        set_drp(
            prog,
            &mut drp_bm,
            DRP_SRAM_LOOP_PARA_L,
            (n3_all.wrapping_sub(1) << 16) | g3_all.wrapping_sub(1),
        );
    }

    // Resolve addresses
    let mut src_addr = 0u64;
    if !fly {
        let (addr, io_idx) = resolver.resolve_cube(&src_cube)?;
        if io_idx == INVALID_TENSOR_IDX {
            src_addr = addr;
        } else {
            src_addr = src_cube.offset as u64;
            prog[340] = io_idx;
        }
    }
    let mut dst_addr = 0u64;
    if out_dma_ena {
        let (addr, io_idx) = resolver.resolve_cube(&dst_cube)?;
        if io_idx == INVALID_TENSOR_IDX {
            dst_addr = addr;
            set_drp(prog, &mut drp_bm, DRP_BASE_ADDR_H, (dst_addr >> 32) as u32);
            set_drp(prog, &mut drp_bm, DRP_BASE_ADDR_L, dst_addr as u32);
        } else {
            dst_addr = dst_cube.offset as u64;
            prog[341] = io_idx;
        }
    }
    let mut x1_addr = 0u64;
    if x1_rdma_ena {
        let (addr, io_idx) = resolver.resolve_cube(&x1_cube)?;
        if io_idx == INVALID_TENSOR_IDX {
            x1_addr = addr;
        } else {
            x1_addr = x1_cube.offset as u64;
            prog[342] = io_idx;
        }
    }
    let mut x2_addr = 0u64;
    if x2_rdma_ena {
        let (addr, io_idx) = resolver.resolve_cube(&x2_cube)?;
        if io_idx == INVALID_TENSOR_IDX {
            x2_addr = addr;
        } else {
            x2_addr = x2_cube.offset as u64;
            prog[343] = io_idx;
        }
    }
    let mut y_addr = 0u64;
    if y_rdma_ena {
        let (addr, io_idx) = resolver.resolve_cube(&y_cube)?;
        if io_idx == INVALID_TENSOR_IDX {
            y_addr = addr;
        } else {
            y_addr = y_cube.offset as u64;
            prog[344] = io_idx;
        }
    }

    // Default RDMA enables
    set_rdma(prog, &mut rdma_bm, RDMA_BRDMA_CFG, MAP_ENA[1]);
    set_rdma(prog, &mut rdma_bm, RDMA_NRDMA_CFG, MAP_ENA[1]);
    set_rdma(prog, &mut rdma_bm, RDMA_ERDMA_CFG, MAP_ENA[1]);
    let feat_rdma = u32::from(fly)
        | (u32::from(conv_mode == CONV_MODE_WINOGRAD) << 1)
        | ((src_prec as u32) << 2)
        | (MAP_PROC_PREC[dst_prec][src_prec] << 4)
        | ((dst_prec as u32) << 6)
        | ((batch_num.saturating_sub(1) as u32) << 8);
    set_rdma(prog, &mut rdma_bm, RDMA_FEATURE_MODE_CFG, feat_rdma);

    if rdma {
        set_rdma(
            prog,
            &mut rdma_bm,
            RDMA_WIDTH,
            (src_cube.width as u32).wrapping_sub(1),
        );
        set_rdma(
            prog,
            &mut rdma_bm,
            RDMA_HEIGHT,
            (src_cube.height as u32).wrapping_sub(1),
        );
        set_rdma(
            prog,
            &mut rdma_bm,
            RDMA_CHANNEL,
            (src_cube.channel as u32).wrapping_sub(1),
        );
        if !fly {
            set_rdma(prog, &mut rdma_bm, RDMA_SRC_LO, src_addr as u32);
            set_rdma(prog, &mut rdma_bm, RDMA_SRC_HI, (src_addr >> 32) as u32);
            set_rdma(
                prog,
                &mut rdma_bm,
                RDMA_SRC_LINE_STRIDE,
                src_cube.line_stride,
            );
            set_rdma(
                prog,
                &mut rdma_bm,
                RDMA_SRC_SURF_STRIDE,
                src_cube.surf_stride,
            );
            set_rdma(
                prog,
                &mut rdma_bm,
                RDMA_SRC_DMA_CFG,
                MAP_RAM_TYPE[(src_cube.mem_type as usize).min(1)],
            );
        }
        let mk_rdma_cfg = |ena: bool, sub: &SdpSubOp, cube: &DataCube| -> u32 {
            MAP_ENA[usize::from(ena)]
                | (MAP_OP_TYPE[(sub.op_type as usize).min(3)] << 1)
                | (MAP_ELEM_SIZE[(sub.precision as usize).min(2)] << 3)
                | (MAP_OP_MODE[(sub.mode as usize).min(2)] << 4)
                | (MAP_RAM_TYPE[(cube.mem_type as usize).min(1)] << 5)
        };
        set_rdma(
            prog,
            &mut rdma_bm,
            RDMA_BRDMA_CFG,
            mk_rdma_cfg(x1_rdma_ena, &x1_op, &x1_cube),
        );
        if x1_rdma_ena {
            set_rdma(prog, &mut rdma_bm, RDMA_BS_LO, x1_addr as u32);
            set_rdma(prog, &mut rdma_bm, RDMA_BS_HI, (x1_addr >> 32) as u32);
            set_rdma(prog, &mut rdma_bm, RDMA_BS_LINE_STRIDE, x1_cube.line_stride);
            set_rdma(prog, &mut rdma_bm, RDMA_BS_SURF_STRIDE, x1_cube.surf_stride);
        }
        set_rdma(
            prog,
            &mut rdma_bm,
            RDMA_NRDMA_CFG,
            mk_rdma_cfg(x2_rdma_ena, &x2_op, &x2_cube),
        );
        if x2_rdma_ena {
            set_rdma(prog, &mut rdma_bm, RDMA_BN_LO, x2_addr as u32);
            set_rdma(prog, &mut rdma_bm, RDMA_BN_HI, (x2_addr >> 32) as u32);
            set_rdma(prog, &mut rdma_bm, RDMA_BN_LINE_STRIDE, x2_cube.line_stride);
            set_rdma(prog, &mut rdma_bm, RDMA_BN_SURF_STRIDE, x2_cube.surf_stride);
        }
        set_rdma(
            prog,
            &mut rdma_bm,
            RDMA_ERDMA_CFG,
            mk_rdma_cfg(y_rdma_ena, &y_op, &y_cube),
        );
        if y_rdma_ena {
            set_rdma(prog, &mut rdma_bm, RDMA_EW_LO, y_addr as u32);
            set_rdma(prog, &mut rdma_bm, RDMA_EW_HI, (y_addr >> 32) as u32);
            set_rdma(prog, &mut rdma_bm, RDMA_EW_LINE_STRIDE, y_cube.line_stride);
            set_rdma(prog, &mut rdma_bm, RDMA_EW_SURF_STRIDE, y_cube.surf_stride);
        }
    }

    // Core SDP registers
    set_reg(
        prog,
        &mut bm,
        D_DATA_CUBE_WIDTH,
        (src_cube.width as u32).wrapping_sub(1),
    );
    set_reg(
        prog,
        &mut bm,
        D_DATA_CUBE_HEIGHT,
        (src_cube.height as u32).wrapping_sub(1),
    );
    set_reg(
        prog,
        &mut bm,
        D_DATA_CUBE_CHANNEL,
        (src_cube.channel as u32).wrapping_sub(1),
    );
    if out_dma_ena {
        set_reg(prog, &mut bm, D_DST_BASE_ADDR_HIGH, (dst_addr >> 32) as u32);
        set_reg(prog, &mut bm, D_DST_BASE_ADDR_LOW, dst_addr as u32);
        set_reg(prog, &mut bm, D_DST_LINE_STRIDE, dst_cube.line_stride);
        set_reg(prog, &mut bm, D_DST_SURFACE_STRIDE, dst_cube.surf_stride);
    }

    // BS (x1) & BN (x2) modules
    let mut cfg_bs_bn = |sub: &SdpSubOp,
                         cfg_i: usize,
                         alu_cfg_i: usize,
                         alu_val_i: usize,
                         mul_val_i: usize,
                         mul_cfg_i: usize| {
        let cfg = MAP_BYPASS[usize::from(sub.enable != 0)]
            | (MAP_BYPASS[usize::from(sub.op_type != SDP_OP_MUL && sub.op_type != SDP_OP_NONE)]
                << 1)
            | (MAP_ALU_OP[(sub.alu_type as usize).min(3)] << 2)
            | (MAP_BYPASS[usize::from(sub.op_type != SDP_OP_ADD && sub.op_type != SDP_OP_NONE)]
                << 4)
            | (u32::from(sub.act == ACTIVATION_PRELU) << 5)
            | (MAP_BYPASS[usize::from(sub.act == ACTIVATION_RELU)] << 6);
        set_reg(prog, &mut bm, cfg_i, cfg);
        if sub.enable != 0 {
            let src_sel = MAP_ALU_SRC[usize::from(sub.mode == SDP_OP_PER_LAYER)];
            if sub.op_type == SDP_OP_ADD || sub.op_type == SDP_OP_BOTH {
                set_reg(
                    prog,
                    &mut bm,
                    alu_cfg_i,
                    src_sel | ((sub.shift_value as u32) << 8),
                );
            }
            if sub.mode == SDP_OP_PER_LAYER {
                set_reg(prog, &mut bm, alu_val_i, sub.alu_operand);
                set_reg(prog, &mut bm, mul_val_i, sub.mul_operand);
            }
            set_reg(
                prog,
                &mut bm,
                mul_cfg_i,
                src_sel | ((sub.truncate as u32) << 8),
            );
        }
    };
    cfg_bs_bn(
        &x1_op,
        D_DP_BS_CFG,
        D_DP_BS_ALU_CFG,
        D_DP_BS_ALU_SRC_VALUE,
        D_DP_BS_MUL_SRC_VALUE,
        D_DP_BS_MUL_CFG,
    );
    cfg_bs_bn(
        &x2_op,
        D_DP_BN_CFG,
        D_DP_BN_ALU_CFG,
        D_DP_BN_ALU_SRC_VALUE,
        D_DP_BN_MUL_SRC_VALUE,
        D_DP_BN_MUL_CFG,
    );

    // EW (y) module
    let ew_cfg = MAP_BYPASS[usize::from(y_op.enable != 0)]
        | (MAP_BYPASS[usize::from(y_op.op_type != SDP_OP_MUL && y_op.op_type != SDP_OP_NONE)] << 1)
        | (MAP_ALU_OP[(y_op.alu_type as usize).min(3)] << 2)
        | (MAP_BYPASS[usize::from(y_op.op_type != SDP_OP_ADD && y_op.op_type != SDP_OP_NONE)] << 4)
        | (u32::from(y_op.act == ACTIVATION_PRELU) << 5)
        | (MAP_BYPASS[usize::from(y_op.act == ACTIVATION_LUT)] << 6);
    set_reg(prog, &mut bm, D_DP_EW_CFG, ew_cfg);
    if y_op.enable != 0 {
        let src_sel = MAP_ALU_SRC[usize::from(y_op.mode == SDP_OP_PER_LAYER)];
        if y_op.op_type == SDP_OP_ADD || y_op.op_type == SDP_OP_BOTH {
            set_reg(
                prog,
                &mut bm,
                D_DP_EW_ALU_CFG,
                src_sel | (MAP_BYPASS[usize::from(y_op.alu_cvt_ena != 0)] << 1),
            );
            if y_op.mode == SDP_OP_PER_LAYER {
                set_reg(prog, &mut bm, D_DP_EW_ALU_SRC_VALUE, y_op.alu_operand);
            } else {
                set_reg(
                    prog,
                    &mut bm,
                    D_DP_EW_ALU_CVT_OFFSET_VALUE,
                    y_op.alu_cvt_off,
                );
                set_reg(
                    prog,
                    &mut bm,
                    D_DP_EW_ALU_CVT_SCALE_VALUE,
                    y_op.alu_cvt_scale,
                );
                set_reg(
                    prog,
                    &mut bm,
                    D_DP_EW_ALU_CVT_TRUNCATE_VALUE,
                    y_op.alu_cvt_trunc,
                );
            }
        }
        if y_op.op_type == SDP_OP_MUL || y_op.op_type == SDP_OP_BOTH {
            set_reg(
                prog,
                &mut bm,
                D_DP_EW_MUL_CFG,
                src_sel | (MAP_BYPASS[usize::from(y_op.mul_cvt_ena != 0)] << 1),
            );
            if y_op.mode == SDP_OP_PER_LAYER {
                set_reg(prog, &mut bm, D_DP_EW_MUL_SRC_VALUE, y_op.mul_operand);
            } else {
                set_reg(
                    prog,
                    &mut bm,
                    D_DP_EW_MUL_CVT_OFFSET_VALUE,
                    y_op.mul_cvt_off,
                );
                set_reg(
                    prog,
                    &mut bm,
                    D_DP_EW_MUL_CVT_SCALE_VALUE,
                    y_op.mul_cvt_scale,
                );
                set_reg(
                    prog,
                    &mut bm,
                    D_DP_EW_MUL_CVT_TRUNCATE_VALUE,
                    y_op.mul_cvt_trunc,
                );
            }
        }
        set_reg(prog, &mut bm, D_DP_EW_TRUNCATE_VALUE, y_op.truncate as u32);
    }

    let feat = u32::from(fly)
        | (u32::from(!out_dma_ena) << 1)
        | (u32::from(conv_mode == CONV_MODE_WINOGRAD) << 2)
        | ((batch_num.saturating_sub(1) as u32) << 8);
    set_reg(prog, &mut bm, D_FEATURE_MODE_CFG, feat);
    if batch_num > 1 {
        set_reg(prog, &mut bm, D_DST_BATCH_STRIDE, batch_stride);
    }
    let dfmt = MAP_PROC_PREC[dst_prec][src_prec] | ((dst_prec as u32) << 2);
    set_reg(prog, &mut bm, D_DATA_FORMAT, dfmt);
    set_reg(prog, &mut bm, D_CVT_OFFSET, out_cvt_off);
    set_reg(prog, &mut bm, D_CVT_SCALE, out_cvt_scale);
    set_reg(prog, &mut bm, D_CVT_SHIFT, out_cvt_trunc);

    if out_dma_ena {
        set_drp(prog, &mut drp_bm, DRP_OP_EN_TRIG, 1);
    }

    wr_u64(prog, 0, bm);
    wr_u64(prog, 8, drp_bm);
    wr_u64(prog, 16, rdma_bm);
    Ok(())
}

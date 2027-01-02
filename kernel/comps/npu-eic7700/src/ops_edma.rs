// SPDX-License-Identifier: MPL-2.0

//! Safe Rust port of ESWIN `edma.c` (`edma_tensor_unfold` + `edma_prepare_prog_data`).

use aster_core::prelude::*;

use super::{
    abi::{
        DataCube, INVALID_TENSOR_IDX, NPU_DEP_INFO_SIZE, dep_info_set_current_op, rd_u32, wr_u32,
        wr_u64,
    },
    engine::AddrResolver,
};

const EDMA_BUFFER_LEN: u32 = 2048;
const EDMA_BUFFER_LEN_OFFSET: u32 = 11;
const EDMA_BUFFER_LEN_MASK: u32 = 2047;
const N_FORMAT_C0: u32 = 32;
const N_FORMAT_C0_OFFSET: u32 = 5;
const N_FORMAT_C0_MASK: u32 = 31;

const PING_PONG_NON_LINK: u32 = 0x0;
const PING_PONG_NON_SEQ_REFRESH: u32 = 0x4;

// `edma_program_t` register indices (`edma_regs.h`)
const EDMA_COLONY_NUM: usize = 0;
const EDMA_SRC_COLONY_STRIDE: usize = 1;
const EDMA_DST_COLONY_STRIDE: usize = 2;
const EDMA_REFRESH_TIMES: usize = 3;
const EDMA_RAM_SRC_BASE_0: usize = 4;
const EDMA_RAM_DST_BASE_0: usize = 10;

pub(super) fn prepare_edma_op(
    resolver: &mut AddrResolver,
    op_idx: u32,
    op_bytes: &[u8],
    surf_bytes: &[u8],
    out_dev: &mut [u8],
) -> Result<()> {
    let src_cube = DataCube::parse(&surf_bytes[0..64]);
    let dst_cube = DataCube::parse(&surf_bytes[64..128]);

    let (src_addr_resolved, src_io_idx) = resolver.resolve_cube(&src_cube)?;
    let (dst_addr_resolved, dst_io_idx) = resolver.resolve_cube(&dst_cube)?;

    dep_info_set_current_op(&mut out_dev[0..NPU_DEP_INFO_SIZE], op_idx);

    let prog = &mut out_dev[NPU_DEP_INFO_SIZE..];
    prog[72] = INVALID_TENSOR_IDX;
    prog[73] = INVALID_TENSOR_IDX;

    let src_base_addr = if src_io_idx == INVALID_TENSOR_IDX {
        src_addr_resolved
    } else {
        prog[72] = src_io_idx;
        src_cube.offset as u64
    };
    let dst_base_addr = if dst_io_idx == INVALID_TENSOR_IDX {
        dst_addr_resolved
    } else {
        prog[73] = dst_io_idx;
        dst_cube.offset as u64
    };

    // Parse `struct npu_edma_op_desc` (64 bytes)
    let input_c0_bytes = rd_u32(op_bytes, 0);
    let src_num_line = rd_u32(op_bytes, 4);
    let src_stride_line_bytes = rd_u32(op_bytes, 8);
    let src_num_surface = rd_u32(op_bytes, 12);
    let src_stride_surface_bytes = rd_u32(op_bytes, 16);
    let src_num_cube = rd_u32(op_bytes, 20);
    let src_stride_cube_bytes = rd_u32(op_bytes, 24);
    let src_num_colony = rd_u32(op_bytes, 28);
    let output_c0_bytes = rd_u32(op_bytes, 32);
    let dst_num_line = rd_u32(op_bytes, 36);
    let dst_stride_line_bytes = rd_u32(op_bytes, 40);
    let dst_num_surface = rd_u32(op_bytes, 44);
    let dst_stride_surface_bytes = rd_u32(op_bytes, 48);
    let dst_num_cube = rd_u32(op_bytes, 52);
    let dst_stride_cube_bytes = rd_u32(op_bytes, 56);
    let dst_num_colony = rd_u32(op_bytes, 60);

    // --- setup_hw_desc_src ---
    let mut src_input_c0 = (input_c0_bytes >> N_FORMAT_C0_OFFSET) as u16;
    if src_input_c0 == 1 {
        src_input_c0 = 0;
    }
    let mut src_line_len = (src_num_line.wrapping_mul(input_c0_bytes)) as u16;
    let mut src_line_stride = src_stride_line_bytes;
    let mut src_line_num = src_num_surface as u16;
    let mut src_slice_stride = src_stride_surface_bytes;
    let mut src_colony_stride = src_stride_cube_bytes;
    let mut src_slice_num = src_num_cube & 0xffff;
    let mut src_supply_dim_en: u32 = if src_num_colony > 1 { 1 } else { 0 };
    let mut src_colony_num = src_num_colony & 0xffff;

    let mut op_mode_n2e: u32 = 0;
    let mut op_mode_c0: u32 = 0;

    if input_c0_bytes != output_c0_bytes {
        if (input_c0_bytes & N_FORMAT_C0_MASK) != 0 {
            return Err(errno!(EINVAL, "edma invalid input_c0_bytes"));
        }
        op_mode_n2e = 1;
        op_mode_c0 = match output_c0_bytes & N_FORMAT_C0_MASK {
            1 => 0x4,
            2 => 0x0,
            4 => 0x1,
            8 => 0x2,
            16 => 0x3,
            _ => return Err(errno!(EINVAL, "edma invalid output_c0_bytes")),
        };
        if input_c0_bytes > N_FORMAT_C0 {
            src_line_len = N_FORMAT_C0 as u16;
            src_line_num = src_num_line as u16;
            src_line_stride = input_c0_bytes;
            src_slice_num = src_num_surface & 0xffff;
            src_slice_stride = src_stride_line_bytes;
        }
        if src_num_cube > 1 || src_num_colony > 1 {
            if input_c0_bytes == N_FORMAT_C0 {
                src_slice_num = 1;
                src_colony_stride = src_slice_stride;
            } else {
                src_colony_stride = src_stride_surface_bytes;
            }
        }
        src_colony_num = 1;
        src_supply_dim_en = 1;
    }

    // --- setup_hw_desc_dst ---
    let mut dst_supply_dim_en: u32 = if dst_num_colony > 1 { 1 } else { 0 };
    let dst_supply_line_len: u16;
    let dst_line_len: u16;
    let dst_line_num: u16;
    let dst_line_stride: u32;
    let dst_slice_stride: u32;
    let dst_slice_num: u32;
    let dst_colony_num: u32;
    let dst_colony_stride: u32;

    if op_mode_n2e == 1 {
        let data_size = N_FORMAT_C0
            .wrapping_mul(src_num_line)
            .wrapping_mul(src_num_surface);
        dst_colony_num = if input_c0_bytes > N_FORMAT_C0 {
            src_input_c0 as u32
        } else {
            1
        };
        dst_supply_dim_en = 1;
        dst_line_num = (32 / output_c0_bytes.max(1)) as u16;
        let line_num_offset: u32 = match dst_line_num {
            32 => 5,
            16 => 4,
            8 => 3,
            4 => 2,
            2 => 1,
            _ => 0,
        };
        dst_line_stride = data_size >> line_num_offset;
        if data_size >= EDMA_BUFFER_LEN {
            dst_line_len = (EDMA_BUFFER_LEN >> line_num_offset) as u16;
            let piece = data_size >> EDMA_BUFFER_LEN_OFFSET;
            dst_slice_num = piece + u32::from((data_size & EDMA_BUFFER_LEN_MASK) != 0);
            dst_supply_line_len =
                dst_line_stride.wrapping_sub((dst_line_len as u32).wrapping_mul(piece)) as u16;
        } else {
            dst_line_len = dst_line_stride as u16;
            dst_slice_num = 1;
            dst_supply_line_len = (data_size >> line_num_offset) as u16;
        }
        dst_slice_stride = dst_line_len as u32;
        dst_colony_stride = data_size;
    } else {
        dst_supply_line_len = 0;
        dst_line_len = (dst_num_line.wrapping_mul(input_c0_bytes)) as u16;
        dst_line_num = dst_num_surface as u16;
        dst_line_stride = dst_stride_line_bytes;
        dst_slice_stride = dst_stride_surface_bytes;
        dst_slice_num = dst_num_cube & 0xffff;
        dst_colony_num = dst_num_colony & 0xffff;
        dst_colony_stride = dst_stride_cube_bytes;
    }

    // --- refresh / link mode ---
    let mut main_refresh_times: u32 = 0;
    let mut link_mode: u32 = PING_PONG_NON_LINK;
    if input_c0_bytes != output_c0_bytes && (src_num_cube != 1 || src_num_colony != 1) {
        let refresh_times = src_num_cube.wrapping_mul(src_num_colony);
        main_refresh_times = refresh_times.saturating_sub(1) & 0xffff;
        link_mode = PING_PONG_NON_SEQ_REFRESH;
    }

    // Pack 6-word `hw_desc_src` and 6-word `hw_desc_dst`
    let src_words: [u32; 6] = [
        src_base_addr as u32,
        ((src_base_addr >> 32) as u32 & 0xffff) | ((src_input_c0 as u32) << 16),
        (src_line_len as u32) | ((src_line_num as u32) << 16),
        src_line_stride,
        src_slice_stride,
        (src_slice_num & 0xffff)
            | ((link_mode & 0x7) << 16)
            | ((src_supply_dim_en & 0x1) << 25)
            | ((op_mode_n2e & 0x1) << 27)
            | ((op_mode_c0 & 0x7) << 28),
    ];
    let dst_words: [u32; 6] = [
        dst_base_addr as u32,
        ((dst_base_addr >> 32) as u32 & 0xffff) | ((dst_supply_line_len as u32) << 16),
        (dst_line_len as u32) | ((dst_line_num as u32) << 16),
        dst_line_stride,
        dst_slice_stride,
        (dst_slice_num & 0xffff)
            | ((link_mode & 0x7) << 16)
            | ((dst_supply_dim_en & 0x1) << 25)
            | ((op_mode_n2e & 0x1) << 27)
            | ((op_mode_c0 & 0x7) << 28)
            | (1u32 << 31), // dst_link_item_finish_intr = 1
    ];

    let mut bitmap: u64 = 0;
    let mut set_reg = |idx: usize, val: u32| {
        wr_u32(prog, 8 + idx * 4, val);
        bitmap |= 1u64 << idx;
    };

    let colony_num_word = (src_colony_num & 0xffff) | ((dst_colony_num & 0xffff) << 16);
    set_reg(EDMA_COLONY_NUM, colony_num_word);
    set_reg(EDMA_SRC_COLONY_STRIDE, src_colony_stride);
    set_reg(EDMA_DST_COLONY_STRIDE, dst_colony_stride);
    set_reg(EDMA_REFRESH_TIMES, main_refresh_times);
    for j in 0..6 {
        set_reg(EDMA_RAM_SRC_BASE_0 + j, src_words[j]);
        set_reg(EDMA_RAM_DST_BASE_0 + j, dst_words[j]);
    }
    wr_u64(prog, 0, bitmap);
    Ok(())
}

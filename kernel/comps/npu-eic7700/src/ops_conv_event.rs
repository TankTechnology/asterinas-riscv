// SPDX-License-Identifier: MPL-2.0

//! Safe Rust port of ESWIN `conv.c` and `event.c`.

use aster_core::prelude::*;

use super::{
    abi::{
        CONV_DEV_HDR_SIZE, CONV_EMISSION_SIZE, CONV_PROGRAM_SIZE, DLA_EVENT_OP_COMPLETED,
        DLA_MEM_HW, DataCube, INVALID_OP_INDEX, INVALID_TENSOR_IDX, MAX_CONV_PROG_DATA_SIZE,
        MAX_KMD_DEPCNT, NPU_DEP_INFO_SIZE, NUM_OP_TYPE, RDMA_DEV_COM_INF_SIZE, consumer_info,
        dep_info_add_completion, dep_info_set_current_op, dep_info_set_enable_op,
        init_npu_dep_info, rd_u16, wr_u16, wr_u32, wr_u64,
    },
    engine::AddrResolver,
};

const NUM_MAJOR_CORES: usize = 8;

/// Port of `conv.c::processor_conv_program` + `conv_prepare_io_tensor`.
#[expect(clippy::too_many_arguments)]
pub(super) fn prepare_conv_op(
    resolver: &mut AddrResolver,
    is_v1: bool,
    op_idx: u32,
    tensor_idx: usize,
    common_desc: &[u8],
    op_bytes: &[u8],
    surf_bytes: &[u8],
    conv_buf: &mut [u8],
    first_conv_hdr_out: &mut [u8; CONV_DEV_HDR_SIZE],
) -> Result<()> {
    // Parse `conv_dev_hdr_t` (16 bytes at start of `conv_config_data`)
    let mut hdr = [0u8; CONV_DEV_HDR_SIZE];
    hdr.copy_from_slice(&op_bytes[0..CONV_DEV_HDR_SIZE]);

    let orig_total_len = rd_u16(&hdr, 0) as usize;
    let master_len = hdr[2] as usize;
    let used_num_pec_row = hdr[3];
    let used_num_pec_col = hdr[4];

    let model_conv_config_size = orig_total_len
        .saturating_mul(4)
        .saturating_sub(CONV_DEV_HDR_SIZE);
    let req_size = model_conv_config_size + CONV_EMISSION_SIZE + CONV_PROGRAM_SIZE;

    wr_u16(&mut hdr, 0, (req_size / 4) as u16);
    hdr[5] = ((NPU_DEP_INFO_SIZE + CONV_DEV_HDR_SIZE) / 4) as u8; // emission_len
    hdr[6] = (master_len + CONV_PROGRAM_SIZE / 4) as u8; // program_len

    if tensor_idx == 0 {
        first_conv_hdr_out.copy_from_slice(&hdr);
    }

    let slot_off = tensor_idx * MAX_CONV_PROG_DATA_SIZE;
    let mut src_off = CONV_DEV_HDR_SIZE;
    let mut dst_off = slot_off;

    // 1. Common RDMA info (48 bytes)
    conv_buf[dst_off..dst_off + RDMA_DEV_COM_INF_SIZE]
        .copy_from_slice(&op_bytes[src_off..src_off + RDMA_DEV_COM_INF_SIZE]);
    src_off += RDMA_DEV_COM_INF_SIZE;
    dst_off += RDMA_DEV_COM_INF_SIZE;

    // 2. Emission `conv_emission_t` = `npu_dep_info_t` (48 B) + `next_convolution_header` (16 B)
    {
        let dep = &mut conv_buf[dst_off..dst_off + NPU_DEP_INFO_SIZE];
        init_npu_dep_info(dep);
        dep_info_set_current_op(dep, op_idx);

        let (fused_idx, _) = consumer_info(is_v1, &common_desc[2056..2120]);
        if fused_idx != INVALID_OP_INDEX {
            dep_info_set_enable_op(dep, fused_idx);
        }
        let mut eff = 0usize;
        for i in 0..NUM_OP_TYPE {
            let (cons, ev) = consumer_info(is_v1, &common_desc[8 + i * 64..8 + (i + 1) * 64]);
            if cons != INVALID_OP_INDEX && ev == DLA_EVENT_OP_COMPLETED && eff < MAX_KMD_DEPCNT {
                dep_info_add_completion(dep, i as u8, cons, eff);
                eff += 1;
            }
        }
    }
    let next_hdr_off = dst_off + NPU_DEP_INFO_SIZE;
    conv_buf[next_hdr_off..next_hdr_off + CONV_DEV_HDR_SIZE].fill(0);
    if tensor_idx > 0 {
        let prev_next_hdr_off = next_hdr_off - MAX_CONV_PROG_DATA_SIZE;
        conv_buf[prev_next_hdr_off..prev_next_hdr_off + CONV_DEV_HDR_SIZE].copy_from_slice(&hdr);
    }
    dst_off += CONV_EMISSION_SIZE;

    // 3. Program core: master blob (`master_len * 4`) + `conv_program_t` (48 B)
    let master_bytes = master_len * 4;
    if src_off + master_bytes <= op_bytes.len() && dst_off + master_bytes <= conv_buf.len() {
        conv_buf[dst_off..dst_off + master_bytes]
            .copy_from_slice(&op_bytes[src_off..src_off + master_bytes]);
    }
    src_off += master_bytes;
    dst_off += master_bytes;

    // `npu_conv_surface_desc`: weight @ 0, src @ 192, dst @ 256
    let weight_cube = DataCube::parse(&surf_bytes[0..64]);
    let src_cube = DataCube::parse(&surf_bytes[192..256]);
    let dst_cube = DataCube::parse(&surf_bytes[256..320]);

    let (ifmap_addr, ifmap_io_idx) = resolver.resolve_cube(&src_cube)?;
    let (weight_addr, _) = resolver.resolve_cube(&weight_cube)?;
    let (ofmap_addr, ofmap_io_idx) = if dst_cube.mem_type != DLA_MEM_HW {
        resolver.resolve_cube(&dst_cube)?
    } else {
        (0u64, INVALID_TENSOR_IDX)
    };

    let cprog = &mut conv_buf[dst_off..dst_off + CONV_PROGRAM_SIZE];
    wr_u64(cprog, 0, ifmap_addr);
    wr_u64(cprog, 8, weight_addr);
    wr_u64(cprog, 16, ofmap_addr);
    cprog[24] = used_num_pec_row;
    cprog[25] = used_num_pec_col;
    cprog[26] = ifmap_io_idx;
    cprog[27] = ofmap_io_idx;
    if ifmap_io_idx != INVALID_TENSOR_IDX {
        wr_u32(cprog, 28, src_cube.offset);
    }
    if ofmap_io_idx != INVALID_TENSOR_IDX {
        wr_u32(cprog, 32, dst_cube.offset);
    }
    dst_off += CONV_PROGRAM_SIZE;

    // 4. Major cores 0..NUM_MAJOR_CORES (`major_lens[0..8]` at `hdr[8..16]`)
    for i in 0..NUM_MAJOR_CORES {
        let mlen = (hdr[8 + i] as usize) * 4;
        if mlen > 0 && src_off + mlen <= op_bytes.len() && dst_off + mlen <= conv_buf.len() {
            conv_buf[dst_off..dst_off + mlen].copy_from_slice(&op_bytes[src_off..src_off + mlen]);
        }
        src_off += mlen;
        dst_off += mlen;
    }

    Ok(())
}

/// Port of `event.c`: sets `current_op_idx` for `event_sink` / `event_source`.
pub(super) fn prepare_event_op(op_idx: u32, out_dev: &mut [u8]) {
    dep_info_set_current_op(&mut out_dev[0..NPU_DEP_INFO_SIZE], op_idx);
}

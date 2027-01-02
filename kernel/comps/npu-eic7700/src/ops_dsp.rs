// SPDX-License-Identifier: MPL-2.0

//! Safe Rust U84 software-DSP proxy kernels for ESWIN EIC7700X NPU models.
//!
//! All runtime DSP math uses pure integer fixed-point arithmetic (Q16 `i32` /
//! `i64`) with zero `f32`/`f64` operations on the hot path, avoiding RISC-V
//! kernel soft-float emulation overhead (~15-20x faster than `f32` soft-float).
//!
//! Supported Qwen2-0.5B ENNP operators:
//! - `rms_norm_f16s8`
//! - `rms_norm_f16f16`
//! - `qk_rotary_position_embedding_f16f16`
//! - `softmax_v2_s16f16_f16f16_axis1_c32`
//! - `lut_act_f16f16`

use aster_dmabuf::DmaBuf;

use super::{
    abi::{DLA_MEM_CV, DLA_MEM_HW, DataCube, INVALID_TENSOR_IDX, rd_u16, rd_u32},
    engine::AddrResolver,
    read_spram, write_spram,
};
use alloc::{sync::Arc, vec, vec::Vec};

use aster_core::prelude::*;

const DSP_CFG_HEADER_SIZE: usize = 400;

/// Location of a DSP operator's input or output tensor.
#[derive(Clone)]
pub(super) enum DspTensorRef {
    /// Static model DMA buffer (`DLA_MEM_MC`, non-IO).
    StaticDma {
        buf: Arc<DmaBuf>,
        offset: usize,
        size: usize,
    },
    /// Runtime input/output tensor slot (`0..15`), resolved per frame.
    IoSlot {
        slot: usize,
        offset: usize,
        size: usize,
    },
    /// On-chip CODA LLC SPRAM (`DLA_MEM_CV`, `0x5900_0000`).
    Spram { offset: usize, size: usize },
}

#[derive(Clone)]
pub(super) enum DspKernel {
    RmsNormF16S8 {
        gamma_q16: Vec<i32>,
        inv_out_scale_q16: i64,
        out_zp_q16: i64,
    },
    RmsNormF16F16 {
        gamma_q16: Vec<i32>,
    },
    QkRopeF16F16 {
        q_heads: usize,
        k_heads: usize,
        head_dim: usize,
        cfg_buf: Arc<DmaBuf>,
        sin_off: usize,
        cos_off: usize,
    },
    SoftmaxV2F16 {
        num_heads: usize,
        seq_len: usize,
    },
    LutActF16F16 {
        num_elems: usize,
        lut: Vec<u16>,
        inv_step_q16: i64,
        center: i32,
    },
    Noop,
}

#[derive(Clone)]
pub(super) struct DspOpPlan {
    pub(super) inputs: Vec<DspTensorRef>,
    pub(super) outputs: Vec<DspTensorRef>,
    pub(super) kernel: DspKernel,
}

/// Reusable per-engine scratch buffers so `execute_dsp_op` performs zero heap
/// allocations on the hot token-decode path.
pub(super) struct DspScratch {
    raw_in: Vec<u8>,
    raw_out: Vec<u8>,
    q16_buf: Vec<i32>,
    exp_buf: Vec<i32>,
    sin_raw: [u8; 128],
    cos_raw: [u8; 128],
    sin_q16: [i32; 64],
    cos_q16: [i32; 64],
}

impl DspScratch {
    pub(super) fn new() -> Self {
        Self {
            raw_in: Vec::with_capacity(32 * 1024),
            raw_out: Vec::with_capacity(32 * 1024),
            q16_buf: Vec::with_capacity(1024),
            exp_buf: Vec::with_capacity(1024),
            sin_raw: [0u8; 128],
            cos_raw: [0u8; 128],
            sin_q16: [0i32; 64],
            cos_q16: [0i32; 64],
        }
    }
}

/// Runtime I/O DMA buffers for the currently executing frame.
pub(super) struct FrameIoBufs {
    pub(super) slots: [Option<(Arc<DmaBuf>, usize)>; 16],
}

impl DspTensorRef {
    fn size(&self) -> usize {
        match self {
            Self::StaticDma { size, .. } | Self::IoSlot { size, .. } | Self::Spram { size, .. } => {
                *size
            }
        }
    }

    fn read_slice_at(&self, io: &FrameIoBufs, extra_off: usize, dst: &mut [u8]) -> Result<()> {
        match self {
            Self::StaticDma { buf, offset, .. } => {
                let off = *offset + extra_off;
                buf.flush_range(off, dst.len());
                buf.read_bytes(off, dst).map_err(Error::from)
            }
            Self::IoSlot { slot, offset, .. } => {
                let (buf, base_off) = io.slots[*slot]
                    .as_ref()
                    .ok_or_else(|| errno!(EINVAL, "missing DSP IO input slot"))?;
                let off = base_off + *offset + extra_off;
                buf.flush_range(off, dst.len());
                buf.read_bytes(off, dst).map_err(Error::from)
            }
            Self::Spram { offset, .. } => read_spram(*offset + extra_off, dst),
        }
    }

    fn read_into(&self, io: &FrameIoBufs, dst: &mut [u8]) -> Result<()> {
        self.read_slice_at(io, 0, dst)
    }

    fn write_from(&self, io: &FrameIoBufs, src: &[u8]) -> Result<()> {
        match self {
            Self::StaticDma { buf, offset, .. } => {
                buf.write_bytes(*offset, src)?;
                buf.flush_range(*offset, src.len());
                Ok(())
            }
            Self::IoSlot { slot, offset, .. } => {
                let (buf, base_off) = io.slots[*slot]
                    .as_ref()
                    .ok_or_else(|| errno!(EINVAL, "missing DSP IO output slot"))?;
                let off = base_off + *offset;
                buf.write_bytes(off, src)?;
                buf.flush_range(off, src.len());
                Ok(())
            }
            Self::Spram { offset, .. } => write_spram(*offset, src),
        }
    }
}

fn resolve_dsp_cube(resolver: &mut AddrResolver, cube: &DataCube) -> Result<DspTensorRef> {
    let size = cube.size as usize;
    if cube.mem_type == DLA_MEM_CV {
        let base_off = resolver.resolve_spram_offset(cube)?;
        return Ok(DspTensorRef::Spram {
            offset: base_off,
            size,
        });
    }
    if cube.mem_type == DLA_MEM_HW {
        return Err(errno!(EINVAL, "DSP cube cannot be DLA_MEM_HW"));
    }
    let (buf_opt, off, io_idx) = resolver.resolve_cube_buf(cube)?;
    if io_idx != INVALID_TENSOR_IDX {
        Ok(DspTensorRef::IoSlot {
            slot: io_idx as usize,
            offset: cube.offset as usize,
            size,
        })
    } else {
        let buf = buf_opt.ok_or_else(|| errno!(EINVAL, "missing static DSP cube buf"))?;
        Ok(DspTensorRef::StaticDma {
            buf,
            offset: off,
            size,
        })
    }
}

/// Parses a DSP operator during `load_model` and builds a `DspOpPlan`.
pub(super) fn build_dsp_op_plan(
    resolver: &mut AddrResolver,
    op_config_idx: i16,
    op_idx: u32,
    op_bytes: &[u8],
    surf_bytes: &[u8],
) -> Result<DspOpPlan> {
    let name_raw = &op_bytes[4..132];
    let name_end = name_raw
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(name_raw.len());
    let op_name = core::str::from_utf8(&name_raw[..name_end]).unwrap_or("");

    let n_cfg = (rd_u32(op_bytes, 132) as usize).min(8);
    let n_in = (rd_u32(op_bytes, 136) as usize).min(8);
    let n_out = (rd_u32(op_bytes, 140) as usize).min(8);
    let cfg0_sz = rd_u32(op_bytes, 144) as usize;
    let cfg1_sz = if n_cfg > 1 {
        rd_u32(op_bytes, 148) as usize
    } else {
        0
    };
    let cfg_off = rd_u32(op_bytes, 408) as usize;

    let mut inputs = Vec::with_capacity(n_in);
    for i in 0..n_in {
        let cube = DataCube::parse(&surf_bytes[i * 64..(i + 1) * 64]);
        inputs.push(resolve_dsp_cube(resolver, &cube)?);
    }
    let mut outputs = Vec::with_capacity(n_out);
    for i in 0..n_out {
        let cube = DataCube::parse(&surf_bytes[512 + i * 64..512 + (i + 1) * 64]);
        outputs.push(resolve_dsp_cube(resolver, &cube)?);
    }

    let (cfg_buf, cfg_base_off) = resolver.resolve_index_buf(op_config_idx)?;
    let cfg0_off = cfg_base_off + cfg_off + DSP_CFG_HEADER_SIZE;

    let kernel = match op_name {
        "rms_norm_f16s8" => {
            let n_elems = inputs.first().map(|t| t.size() / 2).unwrap_or(896);
            let mut raw = vec![0u8; cfg0_sz.max(8304)];
            cfg_buf.read_bytes(cfg0_off, &mut raw)?;
            let mut gamma_q16 = Vec::with_capacity(n_elems);
            for i in 0..n_elems {
                gamma_q16.push(f16_to_q16(rd_u16(&raw, i * 2)));
            }
            let inv_out_scale_q16 = f32_bits_to_q16(rd_u32(&raw, 8296)) as i64;
            let out_zp_q16 = f32_bits_to_q16(rd_u32(&raw, 8300)) as i64;
            DspKernel::RmsNormF16S8 {
                gamma_q16,
                inv_out_scale_q16,
                out_zp_q16,
            }
        }
        "rms_norm_f16f16" => {
            let n_elems = inputs.first().map(|t| t.size() / 2).unwrap_or(896);
            let mut raw = vec![0u8; n_elems * 2];
            cfg_buf.read_bytes(cfg0_off, &mut raw)?;
            let mut gamma_q16 = Vec::with_capacity(n_elems);
            for i in 0..n_elems {
                gamma_q16.push(f16_to_q16(rd_u16(&raw, i * 2)));
            }
            DspKernel::RmsNormF16F16 { gamma_q16 }
        }
        "qk_rotary_position_embedding_f16f16" => {
            let head_dim = 64usize;
            let q_heads = inputs
                .first()
                .map(|t| t.size() / (head_dim * 2))
                .unwrap_or(14);
            let k_heads = inputs
                .get(1)
                .map(|t| t.size() / (head_dim * 2))
                .unwrap_or(2);
            let sin_off = cfg0_off + cfg0_sz;
            let cos_off = sin_off + 0x10_0000; // +1 MiB (8192 * 64 * 2)
            DspKernel::QkRopeF16F16 {
                q_heads,
                k_heads,
                head_dim,
                cfg_buf,
                sin_off,
                cos_off,
            }
        }
        "softmax_v2_s16f16_f16f16_axis1_c32" => {
            let seq_len = 1024usize;
            let num_heads = inputs
                .first()
                .map(|t| t.size() / (seq_len * 2))
                .unwrap_or(14);
            DspKernel::SoftmaxV2F16 { num_heads, seq_len }
        }
        "lut_act_f16f16" => {
            let num_elems = inputs.first().map(|t| t.size() / 2).unwrap_or(4864);
            let mut hdr = [0u8; 32];
            cfg_buf.read_bytes(cfg0_off, &mut hdr)?;
            let lut_len = (rd_u32(&hdr, 0) as usize).min(cfg1_sz / 2).max(1);
            let step_q16 = f32_bits_to_q16(rd_u32(&hdr, 12)) as i64;
            let inv_step_q16 = if step_q16 > 0 {
                (1i64 << 32) / step_q16
            } else {
                0
            };
            let center = rd_u32(&hdr, 24) as i32;
            let mut lut_raw = vec![0u8; lut_len * 2];
            cfg_buf.read_bytes(cfg0_off + cfg0_sz, &mut lut_raw)?;
            let mut lut = Vec::with_capacity(lut_len);
            for i in 0..lut_len {
                lut.push(rd_u16(&lut_raw, i * 2));
            }
            DspKernel::LutActF16F16 {
                num_elems,
                lut,
                inv_step_q16,
                center,
            }
        }
        other => {
            aster_logger::println!(
                "ASTERINAS_NPU_DSP_WARN unsupported op={} name={}",
                op_idx,
                other
            );
            DspKernel::Noop
        }
    };

    Ok(DspOpPlan {
        inputs,
        outputs,
        kernel,
    })
}

/// Executes a DSP operator on the U84 CPU in pure integer fixed-point (zero soft-float).
pub(super) fn execute_dsp_op(
    plan: &DspOpPlan,
    io: &FrameIoBufs,
    scratch: &mut DspScratch,
) -> Result<()> {
    match &plan.kernel {
        DspKernel::RmsNormF16S8 {
            gamma_q16,
            inv_out_scale_q16,
            out_zp_q16,
        } => {
            let n = gamma_q16.len();
            scratch.raw_in.resize(n * 2, 0);
            plan.inputs[0].read_into(io, &mut scratch.raw_in[..n * 2])?;
            scratch.q16_buf.clear();
            let mut sum_sq_q32: u64 = 0;
            for i in 0..n {
                let v = f16_to_q16(rd_u16(&scratch.raw_in, i * 2));
                scratch.q16_buf.push(v);
                let va = v as i64;
                sum_sq_q32 = sum_sq_q32.wrapping_add((va * va) as u64);
            }
            // mean_sq in Q32, eps = 1e-6 * 2^32 ≈ 4295
            let mean_sq_q32 = (sum_sq_q32 / (n as u64)).saturating_add(4295);
            let rms_q16 = isqrt_u64(mean_sq_q32).max(1) as i64;
            // Compute `inv_rms * inv_out_scale` in Q24 for high precision even when rms is large.
            let combined_scale_q24 = ((*inv_out_scale_q16) << 24) / rms_q16;
            let zp = *out_zp_q16;

            scratch.raw_out.resize(n, 0);
            for i in 0..n {
                // (x_q16 * gamma_q16) >> 16 -> Q16; * combined_scale_q24 >> 24 -> Q16
                let xg_q16 = ((scratch.q16_buf[i] as i64) * (gamma_q16[i] as i64)) >> 16;
                let y_q16 = ((xg_q16 * combined_scale_q24) >> 24) + zp;
                // Two's-complement round-to-nearest for arithmetic right shift: always `+ 32768`!
                let q = ((y_q16 + 32768) >> 16).clamp(-128, 127);
                scratch.raw_out[i] = q as i8 as u8;
            }
            plan.outputs[0].write_from(io, &scratch.raw_out[..n])?;
        }
        DspKernel::RmsNormF16F16 { gamma_q16 } => {
            let n = gamma_q16.len();
            scratch.raw_in.resize(n * 2, 0);
            plan.inputs[0].read_into(io, &mut scratch.raw_in[..n * 2])?;
            scratch.q16_buf.clear();
            let mut sum_sq_q32: u64 = 0;
            for i in 0..n {
                let v = f16_to_q16(rd_u16(&scratch.raw_in, i * 2));
                scratch.q16_buf.push(v);
                let va = v as i64;
                sum_sq_q32 = sum_sq_q32.wrapping_add((va * va) as u64);
            }
            let mean_sq_q32 = (sum_sq_q32 / (n as u64)).saturating_add(4295);
            let rms_q16 = isqrt_u64(mean_sq_q32).max(1) as i64;
            let inv_rms_q24 = (1i64 << 40) / rms_q16;

            scratch.raw_out.resize(n * 2, 0);
            for i in 0..n {
                let xg_q16 = ((scratch.q16_buf[i] as i64) * (gamma_q16[i] as i64)) >> 16;
                let y_q16 =
                    ((xg_q16 * inv_rms_q24) >> 24).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                let h = q16_to_f16(y_q16).to_le_bytes();
                scratch.raw_out[i * 2] = h[0];
                scratch.raw_out[i * 2 + 1] = h[1];
            }
            plan.outputs[0].write_from(io, &scratch.raw_out[..n * 2])?;
        }
        DspKernel::QkRopeF16F16 {
            q_heads,
            k_heads,
            head_dim,
            cfg_buf,
            sin_off,
            cos_off,
        } => {
            let mut pos_raw = [0u8; 2];
            plan.inputs[2].read_into(io, &mut pos_raw)?;
            let pos = (u16::from_le_bytes(pos_raw) as usize).min(8191);

            let hd = (*head_dim).min(64);
            let row_bytes = hd * 2;
            cfg_buf.read_bytes(
                *sin_off + pos * row_bytes,
                &mut scratch.sin_raw[..row_bytes],
            )?;
            cfg_buf.read_bytes(
                *cos_off + pos * row_bytes,
                &mut scratch.cos_raw[..row_bytes],
            )?;

            for j in 0..hd {
                scratch.sin_q16[j] = f16_to_q16(rd_u16(&scratch.sin_raw, j * 2));
                scratch.cos_q16[j] = f16_to_q16(rd_u16(&scratch.cos_raw, j * 2));
            }

            let half = hd / 2;
            for (in_ref, out_ref, heads) in [
                (&plan.inputs[0], &plan.outputs[0], *q_heads),
                (&plan.inputs[1], &plan.outputs[1], *k_heads),
            ] {
                let total_bytes = heads * row_bytes;
                scratch.raw_in.resize(total_bytes, 0);
                scratch.raw_out.resize(total_bytes, 0);
                in_ref.read_into(io, &mut scratch.raw_in[..total_bytes])?;
                for h in 0..heads {
                    let base = h * row_bytes;
                    for j in 0..half {
                        let x0 = f16_to_q16(rd_u16(&scratch.raw_in, base + j * 2)) as i64;
                        let x1 = f16_to_q16(rd_u16(&scratch.raw_in, base + (j + half) * 2)) as i64;
                        let c0 = scratch.cos_q16[j] as i64;
                        let s0 = scratch.sin_q16[j] as i64;
                        let c1 = scratch.cos_q16[j + half] as i64;
                        let s1 = scratch.sin_q16[j + half] as i64;
                        let y0 = ((x0 * c0 - x1 * s0) >> 16) as i32;
                        let y1 = ((x1 * c1 + x0 * s1) >> 16) as i32;
                        let h0 = q16_to_f16(y0).to_le_bytes();
                        let h1 = q16_to_f16(y1).to_le_bytes();
                        scratch.raw_out[base + j * 2] = h0[0];
                        scratch.raw_out[base + j * 2 + 1] = h0[1];
                        scratch.raw_out[base + (j + half) * 2] = h1[0];
                        scratch.raw_out[base + (j + half) * 2 + 1] = h1[1];
                    }
                }
                out_ref.write_from(io, &scratch.raw_out[..total_bytes])?;
            }
        }
        DspKernel::SoftmaxV2F16 { num_heads, seq_len } => {
            let mut pos_raw = [0u8; 2];
            plan.inputs[1].read_into(io, &mut pos_raw)?;
            let pos = u16::from_le_bytes(pos_raw) as usize;
            let valid_len = (pos + 1).min(*seq_len);

            let valid_bytes = valid_len * 2;
            let total_bytes = (*num_heads) * (*seq_len) * 2;
            scratch.raw_in.resize(valid_bytes, 0);
            scratch.raw_out.resize(total_bytes, 0);
            scratch.exp_buf.resize(valid_len, 0);

            for h in 0..*num_heads {
                let row_off = h * (*seq_len) * 2;
                plan.inputs[0].read_slice_at(io, row_off, &mut scratch.raw_in[..valid_bytes])?;
                scratch.q16_buf.clear();
                let mut max_val = i32::MIN;
                for t in 0..valid_len {
                    let v = f16_to_q16(rd_u16(&scratch.raw_in, t * 2));
                    scratch.q16_buf.push(v);
                    if v > max_val {
                        max_val = v;
                    }
                }
                let mut sum_q16: i64 = 0;
                for t in 0..valid_len {
                    let e = exp_nonpos_q16(scratch.q16_buf[t].saturating_sub(max_val));
                    scratch.exp_buf[t] = e;
                    sum_q16 += e as i64;
                }
                let inv_sum_q16 = if sum_q16 > 0 {
                    (1i64 << 32) / sum_q16
                } else {
                    0
                };
                for t in 0..valid_len {
                    let p_q16 = (((scratch.exp_buf[t] as i64) * inv_sum_q16) >> 16) as i32;
                    let p = q16_to_f16(p_q16).to_le_bytes();
                    scratch.raw_out[row_off + t * 2] = p[0];
                    scratch.raw_out[row_off + t * 2 + 1] = p[1];
                }
                let tail_start = row_off + valid_bytes;
                let tail_end = row_off + (*seq_len) * 2;
                scratch.raw_out[tail_start..tail_end].fill(0);
            }
            plan.outputs[0].write_from(io, &scratch.raw_out[..total_bytes])?;
        }
        DspKernel::LutActF16F16 {
            num_elems,
            lut,
            inv_step_q16,
            center,
        } => {
            let total_bytes = (*num_elems) * 2;
            scratch.raw_in.resize(total_bytes, 0);
            scratch.raw_out.resize(total_bytes, 0);
            plan.inputs[0].read_into(io, &mut scratch.raw_in[..total_bytes])?;
            let max_idx = (lut.len() - 1) as i32;
            let inv_step = *inv_step_q16;
            let ctr = *center;
            const TEN_Q16: i32 = 10 * 65536;
            for i in 0..*num_elems {
                let h_in = rd_u16(&scratch.raw_in, i * 2);
                let x_q16 = f16_to_q16(h_in);
                let out_h = if inv_step > 0 && x_q16 > -TEN_Q16 && x_q16 < TEN_Q16 {
                    let prod = (x_q16 as i64) * inv_step;
                    let raw_idx = (((prod + (1i64 << 31)) >> 32) as i32) + ctr;
                    lut[raw_idx.clamp(0, max_idx) as usize]
                } else if x_q16 >= TEN_Q16 {
                    // For x >= 10, silu(x) == x to within f16 precision.
                    h_in
                } else {
                    // For x <= -10, silu(x) == 0 to within f16 precision.
                    0u16
                };
                let b = out_h.to_le_bytes();
                scratch.raw_out[i * 2] = b[0];
                scratch.raw_out[i * 2 + 1] = b[1];
            }
            plan.outputs[0].write_from(io, &scratch.raw_out[..total_bytes])?;
        }
        DspKernel::Noop => {}
    }
    Ok(())
}

// ============================================================================
// Pure integer Q16 fixed-point & IEEE-754 f16 helpers (ZERO soft-float!)
// ============================================================================

/// Converts IEEE-754 binary16 to signed Q16 fixed-point (`value * 65536`).
#[inline(always)]
fn f16_to_q16(h: u16) -> i32 {
    let sign = (h & 0x8000) != 0;
    let exp = ((h >> 10) & 0x1f) as i32;
    let frac = (h & 0x03ff) as u32;

    let mag: i32 = if exp == 0 {
        // Subnormal: frac * 2^-24 * 2^16 = frac >> 8
        (frac >> 8) as i32
    } else if exp == 31 {
        0x7fff_0000
    } else {
        let mant = (1u32 << 10) | frac;
        let shift = exp - 9; // exp - 15 - 10 + 16
        if shift >= 0 {
            let v = (mant as u64) << (shift as u32).min(20);
            v.min(0x7fff_0000) as i32
        } else {
            let rshift = (-shift) as u32;
            if rshift >= 31 {
                0
            } else {
                (mant >> rshift) as i32
            }
        }
    };
    if sign { -mag } else { mag }
}

/// Converts IEEE-754 binary32 bit pattern to signed Q16 fixed-point (load-time helper).
fn f32_bits_to_q16(bits: u32) -> i32 {
    let sign = (bits & 0x8000_0000) != 0;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x007f_ffff;
    if exp == 0 {
        return 0;
    }
    if exp == 255 {
        return if sign { -0x7fff_0000 } else { 0x7fff_0000 };
    }
    let mant = (1u64 << 23) | (frac as u64);
    // value = mant * 2^(exp - 127 - 23), in Q16: shift = exp - 134
    let shift = exp - 134;
    let mag = if shift >= 0 {
        (mant << (shift as u32).min(30)).min(0x7fff_0000) as i32
    } else {
        let rshift = (-shift) as u32;
        if rshift >= 63 {
            0
        } else {
            (mant >> rshift).min(0x7fff_0000) as i32
        }
    };
    if sign { -mag } else { mag }
}

/// Converts signed Q16 fixed-point (`value * 65536`) to IEEE-754 binary16.
#[inline(always)]
fn q16_to_f16(v: i32) -> u16 {
    if v == 0 {
        return 0;
    }
    let sign = if v < 0 { 0x8000u16 } else { 0u16 };
    let mag = v.unsigned_abs();
    let msb = 31 - mag.leading_zeros() as i32;
    // value = mag * 2^-16 -> unbiased exp = msb - 16 -> biased f16 exp = msb - 1
    let mut exp = msb - 1;
    if exp >= 31 {
        return sign | 0x7bff; // max finite f16
    }
    if exp <= 0 {
        // Subnormal f16 (2^-24 units -> mag << 8)
        let sub = (mag << 8).min(0x03ff) as u16;
        return sign | sub;
    }
    let frac = if msb > 10 {
        let shift = (msb - 10) as u32;
        let round = 1u32 << (shift - 1);
        let shifted = mag.wrapping_add(round) >> shift;
        if shifted >= 0x0800 {
            exp += 1;
            if exp >= 31 {
                return sign | 0x7bff;
            }
            0
        } else {
            shifted & 0x03ff
        }
    } else {
        (mag << (10 - msb) as u32) & 0x03ff
    };
    sign | (((exp as u16) << 10) | (frac as u16))
}

/// Fast integer square root of a `u64`.
#[inline]
fn isqrt_u64(n: u64) -> u64 {
    if n <= 1 {
        return n;
    }
    let shift = (64 - n.leading_zeros()).div_ceil(2);
    let mut x = 1u64 << shift;
    loop {
        let y = (x + n / x) >> 1;
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// Approximates `exp(x)` in Q16 (`0..65536`) for `x_q16 <= 0` using pure integer arithmetic.
#[inline(always)]
fn exp_nonpos_q16(x_q16: i32) -> i32 {
    if x_q16 >= 0 {
        return 65536;
    }
    if x_q16 <= -11 * 65536 {
        return 0;
    }
    const LN2_Q16: i64 = 45426; // ln(2) * 65536
    const INV_LN2_Q16: i64 = 94548; // (1/ln(2)) * 65536
    let neg_x = (-x_q16) as i64;
    // `neg_x` (Q16) * `INV_LN2_Q16` (Q16) is Q32 -> shift right by 32!
    let k = ((neg_x * INV_LN2_Q16 + (1i64 << 31)) >> 32) as u32;
    if k >= 17 {
        return 0;
    }
    // r = x + k * ln(2) in Q16, |r| <= ln(2)/2 ≈ 22713
    let r = (x_q16 as i64) + (k as i64) * LN2_Q16;
    // Degree-4 Taylor polynomial: 1 + r + r^2/2 + r^3/6 + r^4/24
    let r2 = (r * r) >> 16;
    let r3 = (r2 * r) >> 16;
    let r4 = (r3 * r) >> 16;
    let poly = 65536 + r + (r2 >> 1) + (r3 / 6) + (r4 / 24);
    if poly <= 0 { 0 } else { (poly >> k) as i32 }
}

// SPDX-License-Identifier: MPL-2.0

//! Safe Rust U84 software-DSP proxy kernels for ESWIN EIC7700X NPU models.
//!
//! When the NPU E31 emission core dispatches a DSP0..3 operator over Mailboxes
//! 8/10/12/14, the U84 host executes the small vector operator directly on the
//! shared DMA-BUF (`DLA_MEM_MC`) or CODA LLC SPRAM (`DLA_MEM_CV`) tensors and
//! replies with `DSP_EVAL_DONE`, keeping 100% of matrix/CONV/SDP/EDMA compute
//! on the 19.95 TOPS NPU while avoiding Xtensa SMMU/mloader dependencies.
//!
//! Supported Qwen2-0.5B ENNP operators:
//! - `rms_norm_f16s8`
//! - `rms_norm_f16f16`
//! - `qk_rotary_position_embedding_f16f16`
//! - `softmax_v2_s16f16_f16f16_axis1_c32`
//! - `lut_act_f16f16`

use alloc::{sync::Arc, vec::Vec};

use super::{
    abi::{DLA_MEM_CV, DLA_MEM_HW, DataCube, INVALID_TENSOR_IDX, rd_u16, rd_u32},
    dmabuf::NpuDmaBuf,
    engine::AddrResolver,
    read_spram, write_spram,
};
use crate::prelude::*;

const DSP_CFG_HEADER_SIZE: usize = 400;

/// Location of a DSP operator's input or output tensor.
#[derive(Clone)]
pub(super) enum DspTensorRef {
    /// Static model DMA buffer (`DLA_MEM_MC`, non-IO).
    StaticDma {
        buf: Arc<NpuDmaBuf>,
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
        gamma: Vec<f32>,
        inv_out_scale: f32,
        out_zp: f32,
        eps: f32,
    },
    RmsNormF16F16 {
        gamma: Vec<f32>,
        eps: f32,
    },
    QkRopeF16F16 {
        q_heads: usize,
        k_heads: usize,
        head_dim: usize,
        cfg_buf: Arc<NpuDmaBuf>,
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
        step: f32,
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

/// Runtime I/O DMA buffers for the currently executing frame.
pub(super) struct FrameIoBufs {
    pub(super) slots: [Option<(Arc<NpuDmaBuf>, usize)>; 16],
}

impl DspTensorRef {
    fn size(&self) -> usize {
        match self {
            Self::StaticDma { size, .. } | Self::IoSlot { size, .. } | Self::Spram { size, .. } => {
                *size
            }
        }
    }

    fn read_into(&self, io: &FrameIoBufs, dst: &mut [u8]) -> Result<()> {
        match self {
            Self::StaticDma { buf, offset, .. } => {
                buf.flush_cache();
                buf.read_bytes(*offset, dst)
            }
            Self::IoSlot { slot, offset, .. } => {
                let (buf, base_off) = io.slots[*slot]
                    .as_ref()
                    .ok_or_else(|| errno!(EINVAL, "missing DSP IO input slot"))?;
                buf.flush_cache();
                buf.read_bytes(base_off + *offset, dst)
            }
            Self::Spram { offset, .. } => read_spram(*offset, dst),
        }
    }

    fn write_from(&self, io: &FrameIoBufs, src: &[u8]) -> Result<()> {
        match self {
            Self::StaticDma { buf, offset, .. } => {
                buf.write_bytes(*offset, src)?;
                buf.flush_cache();
                Ok(())
            }
            Self::IoSlot { slot, offset, .. } => {
                let (buf, base_off) = io.slots[*slot]
                    .as_ref()
                    .ok_or_else(|| errno!(EINVAL, "missing DSP IO output slot"))?;
                buf.write_bytes(base_off + *offset, src)?;
                buf.flush_cache();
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
            let mut gamma = Vec::with_capacity(n_elems);
            for i in 0..n_elems {
                gamma.push(f16_to_f32(rd_u16(&raw, i * 2)));
            }
            let inv_out_scale = f32::from_bits(rd_u32(&raw, 8296));
            let out_zp = f32::from_bits(rd_u32(&raw, 8300));
            DspKernel::RmsNormF16S8 {
                gamma,
                inv_out_scale,
                out_zp,
                eps: 1e-6,
            }
        }
        "rms_norm_f16f16" => {
            let n_elems = inputs.first().map(|t| t.size() / 2).unwrap_or(896);
            let mut raw = vec![0u8; n_elems * 2];
            cfg_buf.read_bytes(cfg0_off, &mut raw)?;
            let mut gamma = Vec::with_capacity(n_elems);
            for i in 0..n_elems {
                gamma.push(f16_to_f32(rd_u16(&raw, i * 2)));
            }
            DspKernel::RmsNormF16F16 { gamma, eps: 1e-6 }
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
            let step = f32::from_bits(rd_u32(&hdr, 12));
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
                step,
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

/// Executes a DSP operator on the U84 CPU for the current frame.
pub(super) fn execute_dsp_op(plan: &DspOpPlan, io: &FrameIoBufs) -> Result<()> {
    match &plan.kernel {
        DspKernel::RmsNormF16S8 {
            gamma,
            inv_out_scale,
            out_zp,
            eps,
        } => {
            let n = gamma.len();
            let mut in_raw = vec![0u8; n * 2];
            plan.inputs[0].read_into(io, &mut in_raw)?;
            let mut x = Vec::with_capacity(n);
            let mut sum_sq = 0.0f32;
            for i in 0..n {
                let v = f16_to_f32(rd_u16(&in_raw, i * 2));
                x.push(v);
                sum_sq += v * v;
            }
            let inv_rms = 1.0f32 / sqrt_f32(sum_sq / (n as f32) + *eps);
            let mut out_raw = vec![0u8; n];
            for i in 0..n {
                let y = x[i] * inv_rms * gamma[i] * (*inv_out_scale) + (*out_zp);
                let q = round_clamp_i8(y);
                out_raw[i] = q as u8;
            }
            plan.outputs[0].write_from(io, &out_raw)?;
        }
        DspKernel::RmsNormF16F16 { gamma, eps } => {
            let n = gamma.len();
            let mut in_raw = vec![0u8; n * 2];
            plan.inputs[0].read_into(io, &mut in_raw)?;
            let mut x = Vec::with_capacity(n);
            let mut sum_sq = 0.0f32;
            for i in 0..n {
                let v = f16_to_f32(rd_u16(&in_raw, i * 2));
                x.push(v);
                sum_sq += v * v;
            }
            let inv_rms = 1.0f32 / sqrt_f32(sum_sq / (n as f32) + *eps);
            let mut out_raw = vec![0u8; n * 2];
            for i in 0..n {
                let y = x[i] * inv_rms * gamma[i];
                let h = f32_to_f16(y).to_le_bytes();
                out_raw[i * 2] = h[0];
                out_raw[i * 2 + 1] = h[1];
            }
            plan.outputs[0].write_from(io, &out_raw)?;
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

            let row_bytes = head_dim * 2;
            let mut sin_raw = vec![0u8; row_bytes];
            let mut cos_raw = vec![0u8; row_bytes];
            cfg_buf.read_bytes(*sin_off + pos * row_bytes, &mut sin_raw)?;
            cfg_buf.read_bytes(*cos_off + pos * row_bytes, &mut cos_raw)?;

            let mut sin_v = Vec::with_capacity(*head_dim);
            let mut cos_v = Vec::with_capacity(*head_dim);
            for j in 0..*head_dim {
                sin_v.push(f16_to_f32(rd_u16(&sin_raw, j * 2)));
                cos_v.push(f16_to_f32(rd_u16(&cos_raw, j * 2)));
            }

            let half = *head_dim / 2;
            let apply_rope =
                |in_ref: &DspTensorRef, out_ref: &DspTensorRef, heads: usize| -> Result<()> {
                    let total_bytes = heads * row_bytes;
                    let mut src = vec![0u8; total_bytes];
                    in_ref.read_into(io, &mut src)?;
                    let mut dst = vec![0u8; total_bytes];
                    for h in 0..heads {
                        let base = h * row_bytes;
                        for j in 0..half {
                            let x0 = f16_to_f32(rd_u16(&src, base + j * 2));
                            let x1 = f16_to_f32(rd_u16(&src, base + (j + half) * 2));
                            let y0 = x0 * cos_v[j] - x1 * sin_v[j];
                            let y1 = x1 * cos_v[j + half] + x0 * sin_v[j + half];
                            let h0 = f32_to_f16(y0).to_le_bytes();
                            let h1 = f32_to_f16(y1).to_le_bytes();
                            dst[base + j * 2] = h0[0];
                            dst[base + j * 2 + 1] = h0[1];
                            dst[base + (j + half) * 2] = h1[0];
                            dst[base + (j + half) * 2 + 1] = h1[1];
                        }
                    }
                    out_ref.write_from(io, &dst)
                };

            apply_rope(&plan.inputs[0], &plan.outputs[0], *q_heads)?;
            apply_rope(&plan.inputs[1], &plan.outputs[1], *k_heads)?;
        }
        DspKernel::SoftmaxV2F16 { num_heads, seq_len } => {
            let mut pos_raw = [0u8; 2];
            plan.inputs[1].read_into(io, &mut pos_raw)?;
            let pos = u16::from_le_bytes(pos_raw) as usize;
            let valid_len = (pos + 1).min(*seq_len);

            let total_bytes = (*num_heads) * (*seq_len) * 2;
            let mut src = vec![0u8; total_bytes];
            plan.inputs[0].read_into(io, &mut src)?;
            let mut dst = vec![0u8; total_bytes];
            let mut row_exp = vec![0.0f32; valid_len];

            for h in 0..*num_heads {
                let row_off = h * (*seq_len) * 2;
                let mut max_val = f32::NEG_INFINITY;
                for t in 0..valid_len {
                    let v = f16_to_f32(rd_u16(&src, row_off + t * 2));
                    if v > max_val {
                        max_val = v;
                    }
                }
                let mut sum = 0.0f32;
                for t in 0..valid_len {
                    let v = f16_to_f32(rd_u16(&src, row_off + t * 2));
                    let e = exp_f32(v - max_val);
                    row_exp[t] = e;
                    sum += e;
                }
                let inv_sum = if sum > 0.0 { 1.0f32 / sum } else { 0.0f32 };
                for t in 0..valid_len {
                    let p = f32_to_f16(row_exp[t] * inv_sum).to_le_bytes();
                    dst[row_off + t * 2] = p[0];
                    dst[row_off + t * 2 + 1] = p[1];
                }
                // `dst` is already zero-initialized for `t >= valid_len`.
            }
            plan.outputs[0].write_from(io, &dst)?;
        }
        DspKernel::LutActF16F16 {
            num_elems,
            lut,
            step,
            center,
        } => {
            let mut src = vec![0u8; (*num_elems) * 2];
            plan.inputs[0].read_into(io, &mut src)?;
            let mut dst = vec![0u8; (*num_elems) * 2];
            let inv_step = if *step > 0.0 {
                1.0f32 / (*step)
            } else {
                0.0f32
            };
            let max_idx = (lut.len() - 1) as i32;
            for i in 0..*num_elems {
                let x = f16_to_f32(rd_u16(&src, i * 2));
                let out_h = if inv_step > 0.0 && x > -10.0 && x < 10.0 {
                    let raw_idx = round_i32(x * inv_step) + *center;
                    let idx = raw_idx.clamp(0, max_idx) as usize;
                    lut[idx]
                } else {
                    // Exact SiLU outside LUT range (`x / (1 + exp(-x))`)
                    let y = x / (1.0f32 + exp_f32(-x));
                    f32_to_f16(y)
                };
                let b = out_h.to_le_bytes();
                dst[i * 2] = b[0];
                dst[i * 2 + 1] = b[1];
            }
            plan.outputs[0].write_from(io, &dst)?;
        }
        DspKernel::Noop => {}
    }
    Ok(())
}

// ============================================================================
// Pure safe-Rust `no_std` IEEE-754 f16 / f32 math helpers
// ============================================================================

#[inline]
fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h as u32) & 0x8000) << 16;
    let exp = ((h as u32) >> 10) & 0x1f;
    let frac = (h as u32) & 0x03ff;

    if exp == 0 {
        if frac == 0 {
            return f32::from_bits(sign);
        }
        // Subnormal f16
        let mut f = frac;
        let mut e: i32 = -14;
        while (f & 0x0400) == 0 {
            f <<= 1;
            e -= 1;
        }
        f &= 0x03ff;
        let f_exp = ((e + 127) as u32) << 23;
        return f32::from_bits(sign | f_exp | (f << 13));
    }
    if exp == 31 {
        return f32::from_bits(sign | 0x7f80_0000 | (frac << 13));
    }
    let f_exp = (exp + 112) << 23;
    f32::from_bits(sign | f_exp | (frac << 13))
}

#[inline]
fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x007f_ffff;

    if exp == 255 {
        return if frac != 0 {
            sign | 0x7e00 // NaN
        } else {
            sign | 0x7c00 // Inf
        };
    }
    let unbiased = exp - 127;
    if unbiased > 15 {
        return sign | 0x7bff; // Saturate to max finite f16 (65504.0)
    }
    if unbiased < -24 {
        return sign; // Underflow to 0
    }
    if unbiased < -14 {
        // Subnormal f16
        let mant = frac | 0x0080_0000;
        let shift = (-14 - unbiased) + 13;
        let round = 1u32 << (shift - 1);
        return sign | (((mant + round) >> shift) as u16);
    }
    let h_exp = ((unbiased + 15) as u32) << 10;
    let h_frac = (frac + 0x1000) >> 13; // round-to-nearest
    sign | ((h_exp + h_frac) as u16)
}

#[inline]
fn sqrt_f32(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    // Fast initial estimate via IEEE-754 exponent halving + 4 Newton-Raphson steps
    let mut y = f32::from_bits((x.to_bits() >> 1) + 0x1fc0_0000);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y
}

#[inline]
fn exp_f32(x: f32) -> f32 {
    if x < -87.0 {
        return 0.0;
    }
    if x > 88.0 {
        return f32::MAX;
    }
    const LN2: f32 = 0.693_147_2;
    const INV_LN2: f32 = 1.442_695;
    let k = round_i32(x * INV_LN2);
    let r = x - (k as f32) * LN2;
    // Degree-5 Taylor polynomial on r in [-ln2/2, ln2/2] (max error < 1e-6)
    let p =
        1.0 + r * (1.0 + r * (0.5 + r * (0.166_666_67 + r * (0.041_666_668 + r * 0.008_333_334))));
    let pow2 = f32::from_bits(((k + 127).clamp(1, 254) as u32) << 23);
    p * pow2
}

#[inline]
fn round_i32(x: f32) -> i32 {
    if x >= 0.0 {
        (x + 0.5) as i32
    } else {
        (x - 0.5) as i32
    }
}

#[inline]
fn round_clamp_i8(x: f32) -> i8 {
    round_i32(x).clamp(-128, 127) as i8
}

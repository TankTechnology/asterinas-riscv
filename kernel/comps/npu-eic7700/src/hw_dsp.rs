// SPDX-License-Identifier: MPL-2.0

//! Hardware Vision DSP offload planner & per-frame IOVA patcher for `npu::engine`.
//!
//! Mirrors ESWIN's `drivers/soc/eswin/ai_driver/npu/dsp.c`:
//! - During `load_model`, boots each referenced Vision DSP core (`0..3`), loads
//!   each Xtensa `.pkg.lib` operator via `device::dsp::hw`, maps static weight /
//!   config DMA-BUFs into the core's 32-bit SMMU domain, encodes all
//!   `es_dsp_flat1_desc` descriptors into a contiguous mapped `flat1_set` buffer,
//!   and packs the real `es_dsp_h2d_msg` into each `dsp_dev_t.npu_info`.
//! - During `submit_and_wait_frame`, patches runtime `IoSlot` IOVAs into
//!   `flat1_set` before sending `FRAME_READY` to E31; E31 then dispatches
//!   directly to the real Vision DSP cores and receives `DSP_EVAL_DONE` back
//!   over Mailbox 4 without host U84 CPU involvement.

use core::sync::atomic::{AtomicU32, Ordering};

use aster_dmabuf::DmaBuf;

use super::{
    abi::{DLA_MEM_CV, DLA_MEM_HW, DataCube, INVALID_TENSOR_IDX, rd_u32, wr_u32},
    engine::AddrResolver,
    ops_dsp::FrameIoBufs,
};
use alloc::{collections::BTreeMap, string::String, sync::Arc, vec, vec::Vec};

use aster_core::prelude::*;
use aster_dsp_eic7700::{
    abi::{
        BUFFER_CNT_MAXSIZE, FLAT1_BUFFER_ENTRY_SIZE, FLAT1_BUFFERS_OFFSET, Flat1Buffer,
        NUM_DSP_CORES, encode_flat1_desc, flat1_alloc_size, pack_h2d_flat1,
    },
    hw::{DspCoreRuntime, DspMappedBuf, LoadedDspOp, ensure_core_booted},
    smmu::smmu0,
};

const DSP_CFG_HEADER_SIZE: usize = 400; // offsetof(struct dsp_op_desc, dsp_core_id)

#[derive(Debug)]
struct HwDspIoPatch {
    flat1_byte_off: usize,
    io_slot: usize,
    tensor_offset: u32,
    last_addr: AtomicU32,
}

struct HwDspCorePlan {
    core_id: usize,
    flat1_set: DspMappedBuf,
    _ops: Vec<Arc<LoadedDspOp>>,
    static_mapped_paddrs: Vec<usize>,
    io_patches: Vec<HwDspIoPatch>,
}

impl Drop for HwDspCorePlan {
    fn drop(&mut self) {
        if let Ok(core_lock) = ensure_core_booted(self.core_id) {
            let mut core = core_lock.lock();
            for &pa in &self.static_mapped_paddrs {
                core.unmap_dmabuf(pa);
            }
            core.evict_dead_io_dmabufs();
        }
    }
}

/// Hardware Vision DSP resources owned by a loaded NPU model.
pub(super) struct HwDspModelState {
    cores: [Option<HwDspCorePlan>; NUM_DSP_CORES],
}

/// Parsed raw descriptor for one DSP op inside a model before building `flat1_set`.
pub(super) struct RawDspOpItem<'a> {
    pub(super) core_id: usize,
    pub(super) op_idx: u32,
    pub(super) pcer_slot: usize,
    pub(super) op_bytes: &'a [u8],
    pub(super) surf_bytes: &'a [u8],
}

struct StagedOpMeta {
    core_id: usize,
    op_idx: u32,
    pcer_slot: usize,
    op_name: String,
    n_cfg: usize,
    n_in: usize,
    n_out: usize,
    cfg_sizes: Vec<u32>,
    cfg_off: usize,
    in_cubes: Vec<DataCube>,
    out_cubes: Vec<DataCube>,
    flat1_off: usize,
    flat1_len: usize,
}

/// Prepared hardware DSP descriptor metadata to write into `dsp_dev_t`.
#[derive(Clone, Copy, Debug)]
pub(super) struct HwDspEvalParam {
    pub(super) core_id: usize,
    pub(super) pcer_slot: usize,
    pub(super) op_idx: u32,
    pub(super) eval_param: u64,
}

impl HwDspModelState {
    /// Attempts to prepare hardware Vision DSP execution for all DSP ops in a model.
    pub(super) fn build(
        resolver: &mut AddrResolver,
        op_config_idx: i16,
        items: &[RawDspOpItem<'_>],
    ) -> Result<(Self, Vec<HwDspEvalParam>)> {
        let mut core_totals = [0usize; NUM_DSP_CORES];
        let mut staged = Vec::with_capacity(items.len());

        for item in items {
            if item.core_id >= NUM_DSP_CORES {
                return Err(errno!(EINVAL, "DSP core_id out of range"));
            }
            let name_raw = &item.op_bytes[4..132];
            let name_end = name_raw
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(name_raw.len());
            let op_name = core::str::from_utf8(&name_raw[..name_end])
                .map_err(|_| errno!(EINVAL, "invalid UTF-8 DSP operator name"))?;
            let n_cfg = rd_u32(item.op_bytes, 132) as usize;
            let n_in = rd_u32(item.op_bytes, 136) as usize;
            let n_out = rd_u32(item.op_bytes, 140) as usize;
            let total_bufs = n_cfg.saturating_add(n_in).saturating_add(n_out);
            if total_bufs > BUFFER_CNT_MAXSIZE || n_in > 8 || n_out > 8 {
                return Err(errno!(EINVAL, "DSP op buffer counts exceed limits"));
            }
            let mut cfg_sizes = Vec::with_capacity(n_cfg);
            for j in 0..n_cfg {
                cfg_sizes.push(rd_u32(item.op_bytes, 144 + j * 4));
            }
            let cfg_off = rd_u32(item.op_bytes, 408) as usize;

            let mut in_cubes = Vec::with_capacity(n_in);
            for i in 0..n_in {
                in_cubes.push(DataCube::parse(&item.surf_bytes[i * 64..(i + 1) * 64]));
            }
            let mut out_cubes = Vec::with_capacity(n_out);
            for i in 0..n_out {
                out_cubes.push(DataCube::parse(
                    &item.surf_bytes[512 + i * 64..512 + (i + 1) * 64],
                ));
            }

            let flat1_len = flat1_alloc_size(total_bufs);
            let flat1_off = core_totals[item.core_id];
            core_totals[item.core_id] = flat1_off
                .checked_add(flat1_len)
                .ok_or_else(|| errno!(ENOMEM, "DSP flat1 buffer size overflow"))?;

            staged.push(StagedOpMeta {
                core_id: item.core_id,
                op_idx: item.op_idx,
                pcer_slot: item.pcer_slot,
                op_name: String::from(op_name),
                n_cfg,
                n_in,
                n_out,
                cfg_sizes,
                cfg_off,
                in_cubes,
                out_cubes,
                flat1_off,
                flat1_len,
            });
        }

        let (cfg_buf, cfg_base_off) = resolver.resolve_index_buf(op_config_idx)?;
        let mut cores: [Option<HwDspCorePlan>; NUM_DSP_CORES] = core::array::from_fn(|_| None);
        let mut eval_params = Vec::with_capacity(staged.len());

        for core_id in 0..NUM_DSP_CORES {
            if core_totals[core_id] == 0 {
                continue;
            }
            let core_lock = ensure_core_booted(core_id).map_err(|reason| {
                ostd::info!(
                    "ASTERINAS_NPU_HW_DSP_BUILD_ERR core={} stage=boot reason={}",
                    core_id,
                    reason
                );
                errno!(ENODEV, "Vision DSP core boot unavailable")
            })?;
            let mut core = core_lock.lock();

            let mut mapped_by_pa: BTreeMap<usize, u32> = BTreeMap::new();
            let mut map_static = |core: &mut DspCoreRuntime,
                                  buf: &Arc<DmaBuf>|
             -> Result<u32> {
                let pa = buf
                    .contiguous_paddr()
                    .ok_or_else(|| errno!(EINVAL, "NPU DSP static buffer is not contiguous"))?;
                if let Some(&iova) = mapped_by_pa.get(&pa) {
                    return Ok(iova);
                }
                let iova = core.map_dmabuf(buf)?;
                mapped_by_pa.insert(pa, iova);
                Ok(iova)
            };

            let cfg_iova = match map_static(&mut core, &cfg_buf) {
                Ok(v) => v,
                Err(err) => {
                    for &pa in mapped_by_pa.keys() {
                        core.unmap_dmabuf(pa);
                    }
                    return Err(err);
                }
            };

            let flat1_set = match core.alloc_mapped_buf(core_totals[core_id]) {
                Ok(b) => b,
                Err(err) => {
                    for &pa in mapped_by_pa.keys() {
                        core.unmap_dmabuf(pa);
                    }
                    return Err(err);
                }
            };

            let mut flat1_staging = vec![0u8; core_totals[core_id]];
            let mut loaded_ops = Vec::new();
            let mut io_patches = Vec::new();

            let build_res: Result<()> = (|| {
                for op in staged.iter().filter(|s| s.core_id == core_id) {
                    let loaded_op = core.load_operator(None, &op.op_name)?;
                    let funcs = loaded_op.funcs;
                    loaded_ops.push(loaded_op);

                    let total_bufs = op.n_cfg + op.n_in + op.n_out;
                    let mut bufs = Vec::with_capacity(total_bufs);

                    // 1. Parameter (cfg) buffers inside `op_config_idx` DMA-BUF.
                    let mut running_cfg = 0usize;
                    for &sz in &op.cfg_sizes {
                        let off = cfg_base_off
                            .wrapping_add(op.cfg_off)
                            .wrapping_add(DSP_CFG_HEADER_SIZE)
                            .wrapping_add(running_cfg);
                        bufs.push(Flat1Buffer {
                            addr: cfg_iova.wrapping_add(off as u32),
                            size: sz,
                        });
                        running_cfg = running_cfg.wrapping_add(sz as usize);
                    }

                    // 2. Input & Output tensors (static MC, SPRAM CV, or runtime IoSlot).
                    let all_cubes = op.in_cubes.iter().chain(op.out_cubes.iter());
                    for (rel_idx, cube) in all_cubes.enumerate() {
                        let buf_slot = op.n_cfg + rel_idx;
                        let addr = if cube.mem_type == DLA_MEM_CV {
                            let spram_off = resolver.resolve_spram_offset(cube)?;
                            core.sram_iova(spram_off)?
                        } else if cube.mem_type == DLA_MEM_HW {
                            return Err(errno!(EINVAL, "DSP cube cannot be DLA_MEM_HW"));
                        } else {
                            let (buf_opt, off, io_idx) = resolver.resolve_cube_buf(cube)?;
                            if io_idx != INVALID_TENSOR_IDX {
                                if (io_idx as usize) >= 16 {
                                    return Err(errno!(EINVAL, "DSP IO tensor slot out of range"));
                                }
                                io_patches.push(HwDspIoPatch {
                                    flat1_byte_off: op.flat1_off
                                        + FLAT1_BUFFERS_OFFSET
                                        + buf_slot * FLAT1_BUFFER_ENTRY_SIZE,
                                    io_slot: io_idx as usize,
                                    tensor_offset: cube.offset,
                                    last_addr: AtomicU32::new(u32::MAX),
                                });
                                cube.offset
                            } else {
                                let dma = buf_opt.ok_or_else(|| {
                                    errno!(EINVAL, "missing static DSP tensor DMA-BUF")
                                })?;
                                let base_iova = map_static(&mut core, &dma)?;
                                base_iova.wrapping_add(off as u32)
                            }
                        };
                        bufs.push(Flat1Buffer {
                            addr,
                            size: cube.size,
                        });
                    }

                    encode_flat1_desc(
                        funcs,
                        op.n_cfg as u32,
                        (op.n_cfg + op.n_in) as u32,
                        &bufs,
                        &mut flat1_staging[op.flat1_off..op.flat1_off + op.flat1_len],
                    );

                    let flat1_op_iova = flat1_set.iova.wrapping_add(op.flat1_off as u32);
                    let (lo, hi) = pack_h2d_flat1(flat1_op_iova, false, true, true, op.op_idx);
                    let eval_param = (lo as u64) | ((hi as u64) << 32);
                    eval_params.push(HwDspEvalParam {
                        core_id,
                        pcer_slot: op.pcer_slot,
                        op_idx: op.op_idx,
                        eval_param,
                    });
                }
                flat1_set.buf.write_bytes(0, &flat1_staging)?;
                flat1_set.flush();
                Ok(())
            })();

            if let Err(err) = build_res {
                ostd::info!(
                    "ASTERINAS_NPU_HW_DSP_BUILD_ERR core={} stage=plan err={:?}",
                    core_id,
                    err
                );
                for &pa in mapped_by_pa.keys() {
                    core.unmap_dmabuf(pa);
                }
                drop(core);
                drop(flat1_set);
                return Err(err);
            }

            cores[core_id] = Some(HwDspCorePlan {
                core_id,
                flat1_set,
                _ops: loaded_ops,
                static_mapped_paddrs: mapped_by_pa.into_keys().collect(),
                io_patches,
            });
        }

        Ok((Self { cores }, eval_params))
    }

    /// Resolves runtime I/O DMA-BUFs through each active DSP core's cached SMMU
    /// mapping table and patches only changed 32-bit IOVAs into `flat1_set`
    /// before sending `FRAME_READY` to E31.
    pub(super) fn prepare_frame_io(&self, frame_io: &FrameIoBufs) -> Result<()> {
        for core_plan in self.cores.iter().flatten() {
            if core_plan.io_patches.is_empty() {
                continue;
            }
            let core_lock = ensure_core_booted(core_plan.core_id).map_err(|_| errno!(ENODEV))?;
            let mut core = core_lock.lock();
            let mut slot_iovas: [Option<(u32, u32)>; 16] = [None; 16];
            let mut dirty = false;

            for patch in &core_plan.io_patches {
                let (base_iova, base_off) = if let Some(pair) = slot_iovas[patch.io_slot] {
                    pair
                } else {
                    let (buf, base_off) = frame_io.slots[patch.io_slot]
                        .as_ref()
                        .ok_or_else(|| errno!(EINVAL, "missing runtime DSP IO tensor slot"))?;
                    let iova = core.map_cached_io_dmabuf(buf)?;
                    let pair = (iova, *base_off as u32);
                    slot_iovas[patch.io_slot] = Some(pair);
                    pair
                };

                let addr = base_iova
                    .wrapping_add(base_off)
                    .wrapping_add(patch.tensor_offset);
                if patch.last_addr.load(Ordering::Relaxed) != addr {
                    let mut w = [0u8; 4];
                    wr_u32(&mut w, 0, addr);
                    core_plan
                        .flat1_set
                        .buf
                        .write_bytes(patch.flat1_byte_off, &w)?;
                    patch.last_addr.store(addr, Ordering::Relaxed);
                    dirty = true;
                }
            }
            if dirty {
                core_plan.flat1_set.flush();
            }
        }

        Ok(())
    }

    /// Logs hardware DSP firmware state and SMMU events when an NPU frame times out.
    pub(super) fn log_timeout_diagnostics(&self) {
        for core_plan in self.cores.iter().flatten() {
            if let Ok(core_lock) = ensure_core_booted(core_plan.core_id) {
                let core = core_lock.lock();
                let st = core.read_fw_state();
                let perf = core.read_hw_perf();
                ostd::info!(
                    "ASTERINAS_NPU_HW_DSP_DIAG core={} fw_state=({},{},{},{}) exc={:#x} pc={:#x} tasks={} prep_to_npu={} eval_to_npu={} inv_cmd={} ran_time={}",
                    core.core_id(),
                    st.fw_state,
                    st.npu_task_state,
                    st.dsp_task_state,
                    st.func_state,
                    st.exccause,
                    st.pc,
                    perf.task_cnt,
                    perf.send_prepare_to_npu,
                    perf.send_eval_to_npu,
                    perf.invalid_cmd_cnt,
                    perf.total_ran_time,
                );
            }
        }
        if let Ok(smmu_lock) = smmu0() {
            let _ = smmu_lock.lock().drain_eventq();
        }
    }
}

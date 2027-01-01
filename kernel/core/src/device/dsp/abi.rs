// SPDX-License-Identifier: MPL-2.0

//! Exact C-ABI constants and byte-level serializers for the ESWIN EIC7700X
//! Vision DSP subsystem (`dsp_ioctl_if.h`, `es_dsp_internal.h`, `es_dsp_types.h`,
//! `dsp_perf.h`, `dsp_hw_if.h`).
//!
//! All struct sizes and field offsets are verified against ESWIN's Linux 6.6.y
//! LP64 headers.

/// Number of Vision DSP cores on EIC7700X Die 0.
pub(crate) const NUM_DSP_CORES: usize = 4;

/// Maximum buffers per `ES_DSP_TASK_S` / `es_dsp_flat1_desc`.
pub(crate) const BUFFER_CNT_MAXSIZE: usize = 64;

/// Maximum operator name / directory lengths (`es_dsp_op_types.h`).
pub(crate) const OPERATOR_NAME_MAXLEN: usize = 128;
pub(crate) const OPERATOR_DIR_MAXLEN: usize = 256;

/// Default firmware and operator library paths on RockOS / Asterinas rootfs.
pub(crate) const DSP_FIRMWARE_PATH: &str = "/lib/firmware/eic7700_dsp_fw";
pub(crate) const DSP_OP_LIB_DIR: &str = "/lib/firmware/dsp_kernels";

/// Reserved DSP 32-bit IOVA layout (`dsp_main.h`).
pub(crate) const DSP_FIRMWARE_IOVA: u32 = 0xfe00_0000;
pub(crate) const DSP_FIRMWARE_IOVA_SIZE: usize = 0x0040_0000; // 4 MiB
pub(crate) const DSP_IDDR_IOVA: u32 = 0xff9b_0000;
pub(crate) const DSP_IDDR_IOVA_SIZE: usize = 0x0060_0000; // 6 MiB
pub(crate) const DSP_PTS_IOVA: u32 = 0xfffb_1000;
pub(crate) const DSP_PTS_IOVA_SIZE: usize = 0x8000;
pub(crate) const DSP_MBOX_E31_IOVA: u32 = 0xfffb_9000;
pub(crate) const DSP_MBOX_E31_IOVA_SIZE: usize = 0x1000;
pub(crate) const DSP_MBOX_RX_IOVA: u32 = 0xfffd_0000;
pub(crate) const DSP_MBOX_TX_IOVA: u32 = 0xfffe_0000;
pub(crate) const DSP_MBOX_EACH_IOVA_SIZE: usize = 0x1_0000;
pub(crate) const DSP_UART_IOVA: u32 = 0xffff_0000;
pub(crate) const DSP_UART_IOVA_SIZE: usize = 0xa000;
pub(crate) const DSP_UART_MUTEX_IOVA: u32 = 0xffff_a000;
pub(crate) const DSP_UART_MUTEX_IOVA_SIZE: usize = 0x1000;

/// Operator code segment alignment (`DSP_2M_SIZE` in `dsp_hw_if.h`).
pub(crate) const DSP_2M_SHIFT: u32 = 20;
pub(crate) const DSP_2M_SIZE: usize = 0x0020_0000;

/// Host-to-DSP commands (`es_dsp_cmd` in `es_dsp_internal.h`).
pub(crate) const DSP_CMD_FLAT1: u32 = 1;
pub(crate) const DSP_CMD_READY: u32 = 2;
pub(crate) const DSP_CMD_INVALID_ICACHE: u32 = 3;

/// Linux UAPI ioctl numbers (`_IO('e', nr)` in `dsp_ioctl_if.h`).
pub(crate) const DSP_IOCTL_LOAD_OP: u32 = 0x0000_650b;
pub(crate) const DSP_IOCTL_UNLOAD_OP: u32 = 0x0000_650c;
pub(crate) const DSP_IOCTL_SUBMIT_TSK: u32 = 0x0000_650d;
pub(crate) const DSP_IOCTL_QUERY_TASK: u32 = 0x0000_6510;
pub(crate) const DSP_IOCTL_SUBMIT_TSK_ASYNC: u32 = 0x0000_6511;
pub(crate) const DSP_IOCTL_PROCESS_REPORT: u32 = 0x0000_6513;
pub(crate) const DSP_IOCTL_PREPARE_DMA: u32 = 0x0000_6514;
pub(crate) const DSP_IOCTL_UNPREPARE_DMA: u32 = 0x0000_6515;
pub(crate) const DSP_IOCTL_ENABLE_PERF: u32 = 0x0000_6516;
pub(crate) const DSP_IOCTL_GET_PERF_DATA: u32 = 0x0000_6517;
pub(crate) const DSP_IOCTL_GET_FW_PERF_DATA: u32 = 0x0000_6518;
pub(crate) const DSP_IOCTL_SUBMIT_TSKS_ASYNC: u32 = 0x0000_6519;
pub(crate) const DSP_IOCTL_GET_CUR_OP_PERF_DATA: u32 = 0x0000_651a;

/// Verified packed struct sizes (bytes) from `dsp_ioctl_if.h` & `es_dsp_internal.h`.
pub(crate) const FLAT1_DESC_HEADER_SIZE: usize = 64; // sizeof(struct es_dsp_flat1_desc)
pub(crate) const FLAT1_BUFFERS_OFFSET: usize = 20; // offsetof(struct es_dsp_flat1_desc, buffers)
pub(crate) const FLAT1_BUFFER_ENTRY_SIZE: usize = 8; // sizeof(es_dsp_buffer)
pub(crate) const DEV_BUF_SIZE: usize = 32; // sizeof(ES_DEV_BUF_S)
pub(crate) const IOCTL_LOAD_SIZE: usize = 24; // sizeof(dsp_ioctl_load_s)
pub(crate) const IOCTL_UNLOAD_SIZE: usize = 8; // sizeof(dsp_ioctl_unload_s)
pub(crate) const IOCTL_TASK_SIZE: usize = 2108; // sizeof(dsp_ioctl_task_s)
pub(crate) const IOCTL_QUERY_SIZE: usize = 16; // sizeof(dsp_ioctl_query_s)
pub(crate) const IOCTL_ASYNC_PROCESS_SIZE: usize = 20; // sizeof(dsp_ioctl_async_process_s)
pub(crate) const TASK_STATUS_SIZE: usize = 20; // sizeof(dsp_task_status_s)
pub(crate) const DSP_FW_PERF_SIZE: usize = 172; // sizeof(dsp_fw_perf_t)

#[inline]
pub(crate) fn rd_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
pub(crate) fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
pub(crate) fn rd_i32(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
pub(crate) fn rd_u64(b: &[u8], off: usize) -> u64 {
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
pub(crate) fn wr_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub(crate) fn wr_i32(b: &mut [u8], off: usize, v: i32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub(crate) fn wr_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// Resolved Xtensa DSP operator entry-point IOVAs (`struct operator_funcs`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct OperatorFuncs {
    pub(crate) prepare_fn: u32,
    pub(crate) eval_fn: u32,
}

/// Single buffer entry inside `es_dsp_flat1_desc` (`es_dsp_buffer`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Flat1Buffer {
    pub(crate) addr: u32,
    pub(crate) size: u32,
}

/// Encodes a 64-bit `es_dsp_h2d_msg` word pair `(low32, hi32)` for `DSP_CMD_FLAT1`.
pub(crate) const fn pack_h2d_flat1(
    flat1_iova: u32,
    sync_cache: bool,
    allow_eval: bool,
    poll_mode: bool,
    op_idx: u32,
) -> (u32, u32) {
    let hi = (DSP_CMD_FLAT1 & 0x7)
        | ((sync_cache as u32) << 3)
        | ((allow_eval as u32) << 4)
        | ((poll_mode as u32) << 5)
        | ((op_idx & 0x7ff) << 21);
    (flat1_iova, hi)
}

/// Encodes a 64-bit `es_dsp_h2d_msg` word pair `(low32, hi32)` for `DSP_CMD_INVALID_ICACHE`.
pub(crate) const fn pack_h2d_invalid_icache(iova_base: u32, seg_size: usize) -> (u32, u32) {
    let units = ((seg_size >> DSP_2M_SHIFT) as u32) & 0x7fff;
    let hi = (DSP_CMD_INVALID_ICACHE & 0x7) | (units << 6);
    (iova_base, hi)
}

/// Decoded DSP-to-Host mailbox message (`es_dsp_d2h_msg`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct D2hMsg {
    pub(crate) return_value: u32,
    pub(crate) status: u16,
    pub(crate) core_id: u8,
}

impl D2hMsg {
    pub(crate) const fn from_words(d0: u32, d1: u32) -> Self {
        Self {
            return_value: d0,
            status: (d1 & 0x7fff) as u16,
            core_id: ((d1 >> 15) & 0x0f) as u8,
        }
    }

    pub(crate) const fn is_ready(&self) -> bool {
        self.status == 0 && self.return_value == DSP_CMD_READY
    }
}

/// Serializes an `es_dsp_flat1_desc` plus its `buffers` array into a cache-line-aligned
/// byte buffer (`sizeof(es_dsp_flat1_desc) + buffers.len() * 8`, rounded up to 64 B).
pub(crate) fn encode_flat1_desc(
    funcs: OperatorFuncs,
    input_index: u32,
    output_index: u32,
    buffers: &[Flat1Buffer],
    dst: &mut [u8],
) {
    wr_u32(dst, 0, funcs.prepare_fn);
    wr_u32(dst, 4, funcs.eval_fn);
    wr_u32(dst, 8, buffers.len() as u32);
    wr_u32(dst, 12, input_index);
    wr_u32(dst, 16, output_index);
    for (i, buf) in buffers.iter().enumerate() {
        let off = FLAT1_BUFFERS_OFFSET + i * FLAT1_BUFFER_ENTRY_SIZE;
        wr_u32(dst, off, buf.addr);
        wr_u32(dst, off + 4, buf.size);
    }
}

/// Computes the byte allocation size for a `flat1_desc` with `num_buffers` entries.
pub(crate) const fn flat1_alloc_size(num_buffers: usize) -> usize {
    let raw = FLAT1_DESC_HEADER_SIZE + num_buffers * FLAT1_BUFFER_ENTRY_SIZE;
    raw.div_ceil(64) * 64
}

/// Snapshot of DSP firmware diagnostic state in DRAM1 (`DSP_FW_STATE_ADDR`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DspFwState {
    pub(crate) exccause: u32,
    pub(crate) ps: u32,
    pub(crate) pc: u32,
    pub(crate) fw_state: u8,
    pub(crate) npu_task_state: u8,
    pub(crate) dsp_task_state: u8,
    pub(crate) func_state: u8,
}

impl DspFwState {
    pub(crate) const fn from_words(w0: u32, w1: u32, w2: u32, w3: u32) -> Self {
        Self {
            exccause: w0,
            ps: w1,
            pc: w2,
            fw_state: (w3 & 0xff) as u8,
            npu_task_state: ((w3 >> 8) & 0xff) as u8,
            dsp_task_state: ((w3 >> 16) & 0xff) as u8,
            func_state: ((w3 >> 24) & 0xff) as u8,
        }
    }
}

/// Snapshot of DSP hardware performance counters in DRAM1 (`DSP_PERF_START_ADDR`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DspHwPerfInfo {
    pub(crate) core_id: u32,
    pub(crate) op_index: u32,
    pub(crate) op_type: u32,
    pub(crate) flat1_start_time: u32,
    pub(crate) prepare_start_time: u32,
    pub(crate) prepare_end_time: u32,
    pub(crate) eval_start_time: u32,
    pub(crate) eval_end_time: u32,
    pub(crate) notify_start_time: u32,
    pub(crate) flat1_end_time: u32,
    pub(crate) task_cnt: u32,
    pub(crate) send_prepare_to_npu: u32,
    pub(crate) send_eval_to_npu: u32,
    pub(crate) invalid_cmd_cnt: u32,
    pub(crate) total_ran_time: u64,
}

impl DspHwPerfInfo {
    /// Serializes into a 172-byte `dsp_fw_perf_t` matching `dsp_perf.h`.
    pub(crate) fn encode_fw_perf(&self, die: u32, dst: &mut [u8; DSP_FW_PERF_SIZE]) {
        dst.fill(0);
        wr_u32(dst, 0, die);
        wr_u32(dst, 4, self.core_id);
        wr_u32(dst, 8, self.op_index);
        wr_u32(dst, 12, self.op_type);
        // OpName[128] occupies bytes 16..144.
        wr_u32(dst, 144, self.flat1_start_time);
        wr_u32(dst, 148, self.prepare_start_time);
        wr_u32(dst, 152, self.prepare_end_time);
        wr_u32(dst, 156, self.eval_start_time);
        wr_u32(dst, 160, self.eval_end_time);
        wr_u32(dst, 164, self.notify_start_time);
        wr_u32(dst, 168, self.flat1_end_time);
    }
}

/// Parsed `ES_DEV_BUF_S` (32 bytes).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DevBufDesc {
    pub(crate) mem_fd: i32,
    pub(crate) offset: u64,
    pub(crate) size: u64,
}

impl DevBufDesc {
    pub(crate) fn parse(b: &[u8]) -> Self {
        Self {
            mem_fd: rd_u64(b, 0) as i32,
            offset: rd_u64(b, 8),
            size: rd_u64(b, 16),
        }
    }
}

/// Parsed `dsp_ioctl_load_s` (24 bytes packed).
#[derive(Clone, Copy, Debug)]
pub(crate) struct IoctlLoadOp {
    pub(crate) dsp_id: i32,
    pub(crate) op_name_ptr: u64,
    pub(crate) op_lib_dir_ptr: u64,
    pub(crate) op_handle: i32,
}

impl IoctlLoadOp {
    pub(crate) fn parse(b: &[u8; IOCTL_LOAD_SIZE]) -> Self {
        Self {
            dsp_id: rd_i32(b, 0),
            op_name_ptr: rd_u64(b, 4),
            op_lib_dir_ptr: rd_u64(b, 12),
            op_handle: rd_i32(b, 20),
        }
    }

    pub(crate) fn encode(&self, b: &mut [u8; IOCTL_LOAD_SIZE]) {
        wr_i32(b, 0, self.dsp_id);
        wr_u64(b, 4, self.op_name_ptr);
        wr_u64(b, 12, self.op_lib_dir_ptr);
        wr_i32(b, 20, self.op_handle);
    }
}

/// Parsed `dsp_ioctl_task_s` (2108 bytes packed).
#[derive(Clone, Debug)]
pub(crate) struct IoctlTask {
    pub(crate) task_num: u32,
    pub(crate) operator_handle: i32,
    pub(crate) buffers: [DevBufDesc; BUFFER_CNT_MAXSIZE],
    pub(crate) buffer_cnt_cfg: u32,
    pub(crate) buffer_cnt_input: u32,
    pub(crate) buffer_cnt_output: u32,
    pub(crate) poll_mode: bool,
    pub(crate) task_handle: i32,
    pub(crate) callback: u64,
    pub(crate) cb_arg: u64,
    pub(crate) reserved: u32,
    pub(crate) result: i32,
}

impl IoctlTask {
    pub(crate) fn parse(b: &[u8; IOCTL_TASK_SIZE]) -> Self {
        // `task` starts at offset 4 inside `dsp_ioctl_task_s`.
        let t = &b[4..2104];
        let mut buffers = [DevBufDesc::default(); BUFFER_CNT_MAXSIZE];
        for (i, dst) in buffers.iter_mut().enumerate() {
            let off = 4 + i * DEV_BUF_SIZE;
            *dst = DevBufDesc::parse(&t[off..off + DEV_BUF_SIZE]);
        }
        Self {
            task_num: rd_u32(b, 0),
            operator_handle: rd_i32(t, 0),
            buffers,
            buffer_cnt_cfg: rd_u32(t, 2052),
            buffer_cnt_input: rd_u32(t, 2056),
            buffer_cnt_output: rd_u32(t, 2060),
            // `prio` (2064) and `syncCache` (2068) are ignored by ESWIN's ioctl
            // submission path, which always synchronizes cache lines for U84 tasks.
            poll_mode: rd_u32(t, 2072) != 0,
            task_handle: rd_i32(t, 2076),
            callback: rd_u64(t, 2080),
            cb_arg: rd_u64(t, 2088),
            reserved: rd_u32(t, 2096),
            result: rd_i32(b, 2104),
        }
    }

    pub(crate) fn write_back_handles(&self, b: &mut [u8; IOCTL_TASK_SIZE]) {
        // `task.taskHandle` is at offset 4 + 2076 = 2080; `result` is at 2104.
        wr_i32(b, 4 + 2076, self.task_handle);
        wr_i32(b, 2104, self.result);
    }
}

/// Parsed `dsp_ioctl_query_s` (16 bytes packed).
#[derive(Clone, Copy, Debug)]
pub(crate) struct IoctlQueryTask {
    pub(crate) dsp_id: i32,
    pub(crate) finish: i32,
    pub(crate) block: bool,
    pub(crate) task_handle: i32,
}

impl IoctlQueryTask {
    pub(crate) fn parse(b: &[u8; IOCTL_QUERY_SIZE]) -> Self {
        Self {
            dsp_id: rd_i32(b, 0),
            finish: rd_i32(b, 4),
            block: rd_u32(b, 8) != 0,
            task_handle: rd_i32(b, 12),
        }
    }

    pub(crate) fn encode(&self, b: &mut [u8; IOCTL_QUERY_SIZE]) {
        wr_i32(b, 0, self.dsp_id);
        wr_i32(b, 4, self.finish);
        wr_u32(b, 8, self.block as u32);
        wr_i32(b, 12, self.task_handle);
    }
}

/// Parsed `dsp_ioctl_async_process_s` (20 bytes packed).
#[derive(Clone, Copy, Debug)]
pub(crate) struct IoctlAsyncProcess {
    pub(crate) timeout_ms: i32,
    pub(crate) task_num: u32,
    pub(crate) return_num: u32,
    pub(crate) task_ptr: u64,
}

impl IoctlAsyncProcess {
    pub(crate) fn parse(b: &[u8; IOCTL_ASYNC_PROCESS_SIZE]) -> Self {
        Self {
            timeout_ms: rd_i32(b, 0),
            task_num: rd_u32(b, 4),
            return_num: rd_u32(b, 8),
            task_ptr: rd_u64(b, 12),
        }
    }

    pub(crate) fn encode(&self, b: &mut [u8; IOCTL_ASYNC_PROCESS_SIZE]) {
        wr_i32(b, 0, self.timeout_ms);
        wr_u32(b, 4, self.task_num);
        wr_u32(b, 8, self.return_num);
        wr_u64(b, 12, self.task_ptr);
    }
}

/// Encodes `dsp_task_status_s` (20 bytes packed).
pub(crate) fn encode_task_status(
    callback: u64,
    cb_arg: u64,
    finish: i32,
    dst: &mut [u8; TASK_STATUS_SIZE],
) {
    wr_u64(dst, 0, callback);
    wr_u64(dst, 8, cb_arg);
    wr_i32(dst, 16, finish);
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;
    use crate::prelude::vec;

    #[ktest]
    fn dsp_h2d_and_d2h_message_packing() {
        let (lo, hi) = pack_h2d_flat1(0x3000_1200, false, true, true, 42);
        assert_eq!(lo, 0x3000_1200);
        assert_eq!(hi & 0x7, DSP_CMD_FLAT1);
        assert_eq!((hi >> 3) & 1, 0);
        assert_eq!((hi >> 4) & 1, 1);
        assert_eq!((hi >> 5) & 1, 1);
        assert_eq!((hi >> 21) & 0x7ff, 42);

        let (inv_lo, inv_hi) = pack_h2d_invalid_icache(0x3020_0000, DSP_2M_SIZE);
        assert_eq!(inv_lo, 0x3020_0000);
        assert_eq!(inv_hi & 0x7, DSP_CMD_INVALID_ICACHE);
        assert_eq!((inv_hi >> 6) & 0x7fff, 2);

        // Bit 31 (MBOX_WRITE_FIFO_BIT) in d1 must not corrupt `status` or `core_id`.
        let ready = D2hMsg::from_words(DSP_CMD_READY, 0x8000_0000 | (2u32 << 15));
        assert!(ready.is_ready());
        assert_eq!(ready.core_id, 2);
        assert_eq!(ready.status, 0);
    }

    #[ktest]
    fn dsp_flat1_and_ioctl_abi_roundtrip() {
        let mut flat = vec![0u8; flat1_alloc_size(3)];
        assert_eq!(flat.len(), 128);
        let bufs = [
            Flat1Buffer {
                addr: 0x3000_0000,
                size: 0x100,
            },
            Flat1Buffer {
                addr: 0x3010_0000,
                size: 0x200,
            },
            Flat1Buffer {
                addr: 0x3020_0000,
                size: 0x300,
            },
        ];
        encode_flat1_desc(
            OperatorFuncs {
                prepare_fn: 0x3100_0040,
                eval_fn: 0x3100_0180,
            },
            1,
            2,
            &bufs,
            &mut flat,
        );
        assert_eq!(rd_u32(&flat, 0), 0x3100_0040);
        assert_eq!(rd_u32(&flat, 4), 0x3100_0180);
        assert_eq!(rd_u32(&flat, 8), 3);
        assert_eq!(rd_u32(&flat, 12), 1);
        assert_eq!(rd_u32(&flat, 16), 2);
        assert_eq!(rd_u32(&flat, 20), 0x3000_0000);
        assert_eq!(rd_u32(&flat, 24), 0x100);
        assert_eq!(rd_u32(&flat, 36), 0x3020_0000);
        assert_eq!(rd_u32(&flat, 40), 0x300);

        let mut raw_load = [0u8; IOCTL_LOAD_SIZE];
        let load_in = IoctlLoadOp {
            dsp_id: 1,
            op_name_ptr: 0x1234_5678_9abc,
            op_lib_dir_ptr: 0xdead_beef_0000,
            op_handle: 7,
        };
        load_in.encode(&mut raw_load);
        let load_out = IoctlLoadOp::parse(&raw_load);
        assert_eq!(load_out.dsp_id, 1);
        assert_eq!(load_out.op_name_ptr, 0x1234_5678_9abc);
        assert_eq!(load_out.op_lib_dir_ptr, 0xdead_beef_0000);
        assert_eq!(load_out.op_handle, 7);
    }
}

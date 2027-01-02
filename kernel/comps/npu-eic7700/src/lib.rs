// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700X 19.95 TOPS NPU (`/dev/npu0`) bring-up and driver.
//!
//! Opt-in via `asterinas.npu=1` on the kernel command line.
//! - Phase 1: EIC7700X NPU PMU/CRG power-up, CODA LLC0/LLC1 3.75 MiB SPRAM
//!   (`0x5900_0000`), hardware identity probe (`0x51d5_0000`), `/dev/npu0`.
//! - Phase 2: 10-core SiFive E31 `.nim` firmware loader (`e31.rs`),
//!   `/dev/dma_heap/{system,mmz_nid_0_part_0}` (`dmabuf.rs`), `ES_NPU_IOCTL_*`.

#![no_std]
#![deny(unsafe_code)]
#![cfg_attr(target_arch = "riscv64", feature(format_args_nl))]

#[cfg(target_arch = "riscv64")]
extern crate alloc;

#[cfg(target_arch = "riscv64")]
#[macro_use]
extern crate ostd_pod;

#[cfg(target_arch = "riscv64")]
macro_rules! __log_prefix {
    () => {
        "npu-eic7700: "
    };
}

#[cfg(target_arch = "riscv64")]
mod abi;
#[cfg(target_arch = "riscv64")]
mod dmabuf;
#[cfg(target_arch = "riscv64")]
mod e31;
#[cfg(target_arch = "riscv64")]
mod engine;
#[cfg(target_arch = "riscv64")]
mod hw_dsp;
#[cfg(target_arch = "riscv64")]
mod mbox;
#[cfg(target_arch = "riscv64")]
mod ops_conv_event;
#[cfg(target_arch = "riscv64")]
mod ops_dsp;
#[cfg(target_arch = "riscv64")]
mod ops_edma;
#[cfg(target_arch = "riscv64")]
mod ops_sdp;

#[cfg(target_arch = "riscv64")]
mod driver {
    use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec, vec::Vec};
    use core::fmt::Debug;

    use aster_core::{
        context::{read_user_bytes, read_user_val, write_user_bytes, write_user_val},
        device::{Device, DeviceType, registry::char},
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
    use device_id::{DeviceId, MajorId, MinorId};
    use ostd::{
        io::IoMem,
        mm::{VmIoOnce, VmReader, VmWriter},
        sync::Mutex,
    };
    use spin::Once;

    use crate::{
        dmabuf::{NPU_SPRAM_USABLE_SIZE, export_npu_sram_fd},
        engine::FrameExecOutcome,
    };

    const NPU_MAJOR: u16 = 240;
    const NPU_MINOR: u32 = 0;

    // EIC7700 Die-0 CRG, SYSCON & PMU physical addresses
    const CRG_BASE: usize = 0x5182_8000;
    const CRG_NPU_ACLK_CTRL: usize = 0x178;
    const CRG_NPU_CORE_CTRL: usize = 0x180;
    const CRG_NPU_RST_CTRL: usize = 0x418;

    const SYSCON_BASE: usize = 0x5181_0000;
    const SYSCON_LLC_INTERLEAVE_OFF: usize = 0x324;

    // EIC7700 PMU NPU domain (d0_pmu_npu @ 0x5180_8000 + 0x1b4):
    //   +0x0c (0x5180_81c0) PD_SW_RESET       (0 = released, 1 = reset)
    //   +0x10 (0x5180_81c4) PD_SW_ISO         (1 = unclamped/on, 0 = clamped/off)
    //   +0x14 (0x5180_81c8) PD_SW_CLK_DISABLE (0 = enabled, 1 = disabled)
    const PMU_NPU_SW_RESET: usize = 0x5180_81c0;
    const PMU_NPU_SW_ISO_OFF: usize = 0x4;
    const PMU_NPU_SW_CLK_DIS_OFF: usize = 0x8;

    // NPU MMIO and SPRAM physical addresses
    const NPU_MMIO_BASE: usize = 0x51c0_0000;
    const NPU_VERSION_OFF: usize = 0x15_0000;
    const NPU_LLC0_OFF: usize = 0x18_8000;
    const NPU_LLC1_OFF: usize = 0x18_9000;
    const NPU_TOP_CSR_OFF: usize = 0x19_8000;
    const NPU_SPRAM_BASE: usize = 0x5900_0000;

    // CODA LLC cache-to-SPRAM registers (relative to LLC0/LLC1 base)
    const CODA_CCUCTCR: usize = 0x0010;
    const CODA_CCUCAOR: usize = 0x0018;
    const CODA_CCUSPCR0: usize = 0x0020;
    const CODA_CCUSPCR1: usize = 0x0024;
    const CODA_CCUSPBR0: usize = 0x0028;
    const CODA_CCUSPBR1: usize = 0x002c;
    const CODA_CCUCMCR: usize = 0x0100;
    const CODA_CCUCMAR: usize = 0x0104;
    const CODA_CCUCMWVR: usize = 0x0118;
    const CODA_CCUUEDR: usize = 0x0154;
    const CODA_CCUIDR: usize = 0x01c0;

    // NPU reset bits in CRG_NPU_RST_CTRL (0x418):
    // bit 0: AXI, 1: CFG, 2: CORE, 3: E31CORE, 4: E31BUS, 5: E31DBG, 6: LLC
    const NPU_RST_NON_E31CORE_MASK: u32 =
        (1 << 0) | (1 << 1) | (1 << 2) | (1 << 4) | (1 << 5) | (1 << 6);

    // ESWIN NPU ioctls (`drivers/soc/eswin/ai_driver/common/hetero_ioctl.h`)
    const ES_NPU_IOCTL_GET_VERSION: u32 = 0x8004_6e00;
    const ES_NPU_IOCTL_GET_PROPERTY: u32 = 0x8004_6e01;
    const ES_NPU_IOCTL_GET_NUM_DEV: u32 = 0x8004_6e02;
    const ES_NPU_IOCTL_MODEL_LOAD: u32 = 0xc004_6e03;
    const ES_NPU_IOCTL_MODEL_UNLOAD: u32 = 0xc004_6e04;
    const ES_NPU_IOCTL_TASK_SUBMIT: u32 = 0xc004_6e05;
    const ES_NPU_IOCTL_GET_EVENT: u32 = 0x8004_6e08;
    const ES_NPU_IOCTL_SET_EVENT: u32 = 0xc004_6e09;
    const ES_NPU_IOCTL_GET_SRAM_FD: u32 = 0x8004_6e0a;
    const ES_NPU_IOCTL_HANDLE_PERF: u32 = 0x8004_6e0b;
    const ES_NPU_IOCTL_GET_PERF_DATA: u32 = 0x8004_6e0c;
    const ES_NPU_IOCTL_MUTEX_LOCK: u32 = 0x8004_6e0d;
    const ES_NPU_IOCTL_MUTEX_UNLOCK: u32 = 0xc004_6e0e;
    const ES_NPU_IOCTL_PREPARE_DMA_BUF: u32 = 0xc004_6e0f;
    const ES_NPU_IOCTL_UNPREPARE_DMA_BUF: u32 = 0xc004_6e10;
    const ES_NPU_IOCTL_MUTEX_TRYLOCK: u32 = 0xc004_6e11;
    const ES_NPU_IOCTL_QUERY_TASK_STATUS: u32 = 0xc004_6e12;

    const SYNC_EXECUTE_TASK: u32 = 1;

    const NPU_VERSION_STR: &[u8] = b"1.1.0\0";

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Pod)]
    struct WinIoctlArgs {
        // offset 0..16: union { shm_fd: u64; { frame_idx: u32, tensor_size: u16, dump_enable: u8, pad: u8, dump_info: u64 }; event_source_val: u16 }
        word0: u64,
        word1: u64,
        data: u64,       // offset 16
        pret: u64,       // offset 24
        stream_id: u32,  // offset 32
        model_idx: u16,  // offset 36
        _pad: u16,       // offset 38
        version: u32,    // offset 40
        hetero_cmd: u32, // offset 44
    }

    impl WinIoctlArgs {
        fn shm_fd(&self) -> i32 {
            self.word0 as i32
        }
        fn tensor_size(&self) -> usize {
            ((self.word0 >> 32) & 0xffff) as usize
        }
        fn event_source_val(&self) -> u16 {
            (self.word0 & 0xffff) as u16
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Pod)]
    struct SramInfo {
        fd: i32,
        size: u32,
    }

    pub(crate) struct NpuHwIo {
        pub(super) crg_rst: IoMem,
        pub(super) top_io: IoMem,
        pub(crate) spram_io: Option<IoMem>,
    }

    static NPU_HW_IO: Once<NpuHwIo> = Once::new();

    pub(crate) fn hw_io() -> Option<&'static NpuHwIo> {
        NPU_HW_IO.get()
    }

    fn has_npu_cmdline() -> bool {
        ostd::boot::boot_info()
            .kernel_cmdline
            .split_whitespace()
            .any(|word| word == "asterinas.npu=1")
    }

    fn init_coda_llc_spram(llc: &IoMem) -> bool {
        const SPRAM_WAYS: u32 = 16;
        const MAX_SETS: u32 = 1024; // 2 MiB / 16 ways / 128 B line = 1024 sets

        let way_mask: u32 = (1u32 << SPRAM_WAYS) - 1;
        let _ = llc.write_once(CODA_CCUCMWVR, &way_mask);
        let _ = llc.write_once(CODA_CCUCMCR, &0u32);
        for _ in 0..10_000 {
            if llc.read_once::<u32>(CODA_CCUCMAR).unwrap_or(0) & 0x1 == 0 {
                break;
            }
            core::hint::spin_loop();
        }
        let _ = llc.write_once(CODA_CCUCMCR, &0x1_0000u32);
        for _ in 0..10_000 {
            if llc.read_once::<u32>(CODA_CCUCMAR).unwrap_or(0) & 0x1 == 0 {
                break;
            }
            core::hint::spin_loop();
        }

        let _ = llc.write_once(CODA_CCUSPBR0, &0u32);
        let _ = llc.write_once(CODA_CCUSPBR1, &0u32);
        let spcr0_ways = (SPRAM_WAYS - 1) << 16;
        let spcr1 = MAX_SETS * SPRAM_WAYS - 1;
        let _ = llc.write_once(CODA_CCUSPCR0, &spcr0_ways);
        let _ = llc.write_once(CODA_CCUSPCR1, &spcr1);
        let _ = llc.write_once(CODA_CCUSPCR0, &(spcr0_ways | 0x1));
        let _ = llc.write_once(CODA_CCUCTCR, &0x3u32);
        let _ = llc.write_once(CODA_CCUUEDR, &0x3u32);
        let _ = llc.write_once(CODA_CCUCAOR, &0x4u32);
        llc.read_once::<u32>(CODA_CCUSPCR0).unwrap_or(0) & 0x1 != 0
    }

    fn probe_eic7700_npu() -> core::result::Result<(), &'static str> {
        let crg_clk =
            IoMem::acquire(CRG_BASE + CRG_NPU_ACLK_CTRL..CRG_BASE + CRG_NPU_CORE_CTRL + 4)
                .map_err(|_| "crg_clk_unavailable")?;
        let crg_rst = IoMem::acquire(CRG_BASE + CRG_NPU_RST_CTRL..CRG_BASE + CRG_NPU_RST_CTRL + 4)
            .map_err(|_| "crg_rst_unavailable")?;
        let pmu_npu = IoMem::acquire(PMU_NPU_SW_RESET..PMU_NPU_SW_RESET + 0x0c).ok();
        let syscon = IoMem::acquire(
            SYSCON_BASE + SYSCON_LLC_INTERLEAVE_OFF..SYSCON_BASE + SYSCON_LLC_INTERLEAVE_OFF + 4,
        )
        .ok();

        let aclk_before = crg_clk.read_once::<u32>(0x0).unwrap_or(0);
        let llc_before = crg_clk.read_once::<u32>(0x4).unwrap_or(0);
        let core_before = crg_clk.read_once::<u32>(0x8).unwrap_or(0);
        let rst_before = crg_rst.read_once::<u32>(0x0).unwrap_or(0);
        let syscon_before = syscon
            .as_ref()
            .and_then(|m| m.read_once::<u32>(0).ok())
            .unwrap_or(0);

        // Match `eic770x-pmu.c`: PD_SW_ISO=1 (unclamped), PD_SW_CLK_DISABLE=0, PD_SW_RESET=0.
        if let Some(ref pmu) = pmu_npu {
            let _ = pmu.write_once(PMU_NPU_SW_ISO_OFF, &1u32);
            let _ = pmu.write_once(PMU_NPU_SW_CLK_DIS_OFF, &0u32);
            let _ = pmu.write_once(0, &0u32);
        }

        let _ = crg_clk.write_once(0x0, &(aclk_before | (1 << 31) | (1 << 30)));
        let _ = crg_clk.write_once(0x4, &(llc_before | (1 << 31)));
        let _ = crg_clk.write_once(0x8, &(core_before | (1 << 31) | (1 << 30)));
        for _ in 0..2_000 {
            core::hint::spin_loop();
        }

        let _ = crg_rst.write_once(0x0, &(NPU_RST_NON_E31CORE_MASK & !(1u32 << 1)));
        for _ in 0..2_000 {
            core::hint::spin_loop();
        }
        let _ = crg_rst.write_once(0x0, &NPU_RST_NON_E31CORE_MASK);
        for _ in 0..10_000 {
            core::hint::spin_loop();
        }

        if let Some(ref sc) = syscon {
            let _ = sc.write_once(0, &(syscon_before | 1));
        }

        let ver_io = IoMem::acquire(
            NPU_MMIO_BASE + NPU_VERSION_OFF..NPU_MMIO_BASE + NPU_VERSION_OFF + 0x100,
        )
        .map_err(|_| "npu_ver_mmio_unavailable")?;
        let top_io = IoMem::acquire(
            NPU_MMIO_BASE + NPU_TOP_CSR_OFF..NPU_MMIO_BASE + NPU_TOP_CSR_OFF + 0x100,
        )
        .map_err(|_| "npu_top_mmio_unavailable")?;
        let llc0_io =
            IoMem::acquire(NPU_MMIO_BASE + NPU_LLC0_OFF..NPU_MMIO_BASE + NPU_LLC0_OFF + 0x1000)
                .map_err(|_| "npu_llc0_mmio_unavailable")?;
        let llc1_io =
            IoMem::acquire(NPU_MMIO_BASE + NPU_LLC1_OFF..NPU_MMIO_BASE + NPU_LLC1_OFF + 0x1000)
                .map_err(|_| "npu_llc1_mmio_unavailable")?;

        let version = ver_io.read_once::<u32>(0).unwrap_or(0);
        let top_ctrl = top_io.read_once::<u32>(0x0).unwrap_or(0);
        let top_int_st = top_io.read_once::<u32>(0x10).unwrap_or(0);
        let llc0_idr = llc0_io.read_once::<u32>(CODA_CCUIDR).unwrap_or(0);
        let llc1_idr = llc1_io.read_once::<u32>(CODA_CCUIDR).unwrap_or(0);

        let llc0_ok = if llc0_idr != 0 {
            init_coda_llc_spram(&llc0_io)
        } else {
            false
        };
        let llc1_ok = if llc1_idr != 0 {
            init_coda_llc_spram(&llc1_io)
        } else {
            false
        };
        let mut spram_rw_ok = false;
        let spram_io = if llc0_ok && llc1_ok {
            IoMem::acquire(NPU_SPRAM_BASE..NPU_SPRAM_BASE + NPU_SPRAM_USABLE_SIZE as usize).ok()
        } else {
            None
        };
        if let Some(ref spram_io) = spram_io {
            let pattern: [u32; 4] = [0x4e50_5530, 0xdead_beef, 0x1995_7095, 0xcafe_babe];
            for (i, &w) in pattern.iter().enumerate() {
                let _ = spram_io.write_once(i * 4, &w);
            }
            let mut matched = true;
            for (i, &w) in pattern.iter().enumerate() {
                if spram_io.read_once::<u32>(i * 4).unwrap_or(0) != w {
                    matched = false;
                }
                let _ = spram_io.write_once(i * 4, &0u32);
            }
            spram_rw_ok = matched;
        }

        let rst_after = crg_rst.read_once::<u32>(0x0).unwrap_or(0);
        NPU_HW_IO.call_once(|| NpuHwIo {
            crg_rst,
            top_io,
            spram_io,
        });

        aster_logger::println!(
            "ASTERINAS_NPU_PROBE status=ready version={:#x} top_ctrl={:#x} top_int={:#x} llc0_idr={:#x} llc1_idr={:#x} llc_spram=({},{}) spram_rw={} rst={:#x}->{:#x} clk=({:#x},{:#x},{:#x})",
            version,
            top_ctrl,
            top_int_st,
            llc0_idr,
            llc1_idr,
            llc0_ok,
            llc1_ok,
            spram_rw_ok,
            rst_before,
            rst_after,
            aclk_before,
            llc_before,
            core_before,
        );
        Ok(())
    }

    pub(crate) fn read_spram(offset: usize, dst: &mut [u8]) -> Result<()> {
        let hw = NPU_HW_IO
            .get()
            .ok_or_else(|| errno!(ENODEV, "npu hw not initialized"))?;
        let spram = hw
            .spram_io
            .as_ref()
            .ok_or_else(|| errno!(ENODEV, "npu spram unavailable"))?;
        let mut i = 0usize;
        if (offset & 7) == 0 {
            while i + 8 <= dst.len() {
                let w = spram
                    .read_once::<u64>(offset + i)
                    .map_err(|_| errno!(EIO, "spram read64 failed"))?;
                dst[i..i + 8].copy_from_slice(&w.to_le_bytes());
                i += 8;
            }
        }
        while i + 4 <= dst.len() {
            let w = spram
                .read_once::<u32>(offset + i)
                .map_err(|_| errno!(EIO, "spram read failed"))?;
            dst[i..i + 4].copy_from_slice(&w.to_le_bytes());
            i += 4;
        }
        while i < dst.len() {
            dst[i] = spram
                .read_once::<u8>(offset + i)
                .map_err(|_| errno!(EIO, "spram read byte failed"))?;
            i += 1;
        }
        Ok(())
    }

    pub(crate) fn write_spram(offset: usize, src: &[u8]) -> Result<()> {
        let hw = NPU_HW_IO
            .get()
            .ok_or_else(|| errno!(ENODEV, "npu hw not initialized"))?;
        let spram = hw
            .spram_io
            .as_ref()
            .ok_or_else(|| errno!(ENODEV, "npu spram unavailable"))?;
        let mut i = 0usize;
        if (offset & 7) == 0 {
            while i + 8 <= src.len() {
                let w = u64::from_le_bytes([
                    src[i],
                    src[i + 1],
                    src[i + 2],
                    src[i + 3],
                    src[i + 4],
                    src[i + 5],
                    src[i + 6],
                    src[i + 7],
                ]);
                spram
                    .write_once(offset + i, &w)
                    .map_err(|_| errno!(EIO, "spram write64 failed"))?;
                i += 8;
            }
        }
        while i + 4 <= src.len() {
            let w = u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]]);
            spram
                .write_once(offset + i, &w)
                .map_err(|_| errno!(EIO, "spram write failed"))?;
            i += 4;
        }
        while i < src.len() {
            spram
                .write_once(offset + i, &src[i])
                .map_err(|_| errno!(EIO, "spram write byte failed"))?;
            i += 1;
        }
        Ok(())
    }

    struct NpuFile {
        pending_events: Mutex<VecDeque<(i16, u16)>>,
        loaded_models: Mutex<Vec<u16>>,
        pollee: Pollee,
    }

    impl Drop for NpuFile {
        fn drop(&mut self) {
            let ids: Vec<u16> = core::mem::take(&mut *self.loaded_models.lock());
            for id in ids {
                let _ = crate::engine::unload_model(id);
            }
        }
    }

    impl Debug for NpuFile {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("NpuFile").finish()
        }
    }

    impl NpuFile {
        fn new() -> Self {
            Self {
                pending_events: Mutex::new(VecDeque::new()),
                loaded_models: Mutex::new(Vec::new()),
                pollee: Pollee::new(),
            }
        }

        fn push_outcome_events(&self, outcome: &FrameExecOutcome) {
            let mut q = self.pending_events.lock();
            if outcome.event_count > 0 {
                for i in 0..outcome.event_count {
                    q.push_back((outcome.events[i], outcome.hw_error));
                }
            } else {
                q.push_back((0, outcome.hw_error));
            }
            drop(q);
            self.pollee.notify(IoEvents::IN | IoEvents::RDNORM);
        }

        fn check_io_events(&self) -> IoEvents {
            let mut events = IoEvents::OUT;
            if !self.pending_events.lock().is_empty() {
                events |= IoEvents::IN | IoEvents::RDNORM;
            }
            events
        }
    }

    impl Pollable for NpuFile {
        fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
            self.pollee
                .poll_with(mask, poller, || self.check_io_events())
        }
    }

    impl FileOps for NpuFile {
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

    impl PerOpenFileOps for NpuFile {
        fn check_seekable(&self) -> Result<()> {
            Err(errno!(ESPIPE))
        }

        fn is_offset_aware(&self) -> bool {
            false
        }

        fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
            match raw_ioctl.cmd() {
                ES_NPU_IOCTL_GET_VERSION => {
                    write_user_bytes(raw_ioctl.arg(), NPU_VERSION_STR)?;
                    Ok(0)
                }
                ES_NPU_IOCTL_GET_NUM_DEV => {
                    write_user_val(raw_ioctl.arg(), &1u32)?;
                    Ok(0)
                }
                ES_NPU_IOCTL_GET_PROPERTY => {
                    let mask = crate::e31::active_mask();
                    write_user_val(raw_ioctl.arg(), &mask)?;
                    Ok(0)
                }
                ES_NPU_IOCTL_GET_SRAM_FD => {
                    let win_arg: WinIoctlArgs = read_user_val(raw_ioctl.arg())?;
                    let fd_num = export_npu_sram_fd(NPU_SPRAM_USABLE_SIZE as usize)?;
                    let info = SramInfo {
                        fd: fd_num,
                        size: NPU_SPRAM_USABLE_SIZE,
                    };
                    write_user_val(win_arg.data as usize, &info)?;
                    Ok(0)
                }
                ES_NPU_IOCTL_MODEL_LOAD => {
                    let win_arg: WinIoctlArgs = read_user_val(raw_ioctl.arg())?;
                    let model_id = crate::engine::load_model(win_arg.shm_fd())?;
                    self.loaded_models.lock().push(model_id);
                    let ret_u64 = model_id as u64;
                    write_user_val(win_arg.pret as usize, &ret_u64)?;
                    Ok(0)
                }
                ES_NPU_IOCTL_MODEL_UNLOAD => {
                    let win_arg: WinIoctlArgs = read_user_val(raw_ioctl.arg())?;
                    self.loaded_models
                        .lock()
                        .retain(|&id| id != win_arg.model_idx);
                    crate::engine::unload_model(win_arg.model_idx)?;
                    Ok(0)
                }
                ES_NPU_IOCTL_TASK_SUBMIT => {
                    let win_arg: WinIoctlArgs = read_user_val(raw_ioctl.arg())?;
                    let tensor_size = win_arg.tensor_size();
                    if tensor_size == 0 || tensor_size > 64 * 1024 {
                        return Err(errno!(EINVAL, "invalid NPU io tensor_size"));
                    }
                    let mut io_raw = vec![0u8; tensor_size];
                    read_user_bytes(win_arg.data as usize, &mut io_raw)?;
                    let xpu_guard = NPU_XPU_HANDLE
                        .get()
                        .map(|h| h.begin_job(tensor_size as u64));
                    let outcome = crate::engine::submit_and_wait_frame(win_arg.model_idx, &io_raw)?;
                    if let Some(g) = xpu_guard {
                        g.complete();
                    }
                    if win_arg.hetero_cmd == SYNC_EXECUTE_TASK {
                        let ev_id = if outcome.event_count > 0 {
                            outcome.events[0] as i64 as u64
                        } else {
                            0u64
                        };
                        let hw_err = outcome.hw_error as u64;
                        if win_arg.data != 0 {
                            write_user_val(win_arg.data as usize, &ev_id)?;
                        }
                        if win_arg.pret != 0 {
                            write_user_val(win_arg.pret as usize, &hw_err)?;
                        }
                    } else {
                        self.push_outcome_events(&outcome);
                    }
                    Ok(0)
                }
                ES_NPU_IOCTL_GET_EVENT => {
                    let win_arg: WinIoctlArgs = read_user_val(raw_ioctl.arg())?;
                    let mut q = self.pending_events.lock();
                    let mut ev_slots = [-1i16; 4];
                    let mut err_slots = [0u16; 4];
                    let mut got_any = false;
                    for i in 0..4 {
                        if let Some((ev, err)) = q.pop_front() {
                            ev_slots[i] = ev;
                            err_slots[i] = err;
                            got_any = true;
                        } else {
                            break;
                        }
                    }
                    drop(q);
                    if !got_any {
                        return Err(errno!(EFAULT, "no pending NPU event"));
                    }
                    let mut ev_u64 = 0u64;
                    let mut err_u64 = 0u64;
                    for i in 0..4 {
                        ev_u64 |= ((ev_slots[i] as u16) as u64) << (i * 16);
                        err_u64 |= (err_slots[i] as u64) << (i * 16);
                    }
                    write_user_val(win_arg.data as usize, &ev_u64)?;
                    write_user_val(win_arg.pret as usize, &err_u64)?;
                    Ok(0)
                }
                ES_NPU_IOCTL_SET_EVENT => {
                    let win_arg: WinIoctlArgs = read_user_val(raw_ioctl.arg())?;
                    crate::engine::send_event_source(
                        win_arg.model_idx,
                        win_arg.event_source_val(),
                    )?;
                    Ok(0)
                }
                ES_NPU_IOCTL_QUERY_TASK_STATUS => {
                    let win_arg: WinIoctlArgs = read_user_val(raw_ioctl.arg())?;
                    let busy: u8 = 0;
                    write_user_val(win_arg.data as usize, &busy)?;
                    Ok(0)
                }
                ES_NPU_IOCTL_MUTEX_LOCK
                | ES_NPU_IOCTL_MUTEX_UNLOCK
                | ES_NPU_IOCTL_MUTEX_TRYLOCK
                | ES_NPU_IOCTL_PREPARE_DMA_BUF
                | ES_NPU_IOCTL_UNPREPARE_DMA_BUF
                | ES_NPU_IOCTL_HANDLE_PERF
                | ES_NPU_IOCTL_GET_PERF_DATA => Ok(0),
                other => {
                    aster_logger::println!("ASTERINAS_NPU_IOCTL unhandled cmd={:#x}", other);
                    Err(errno!(ENOTTY, "unsupported NPU ioctl"))
                }
            }
        }
    }

    #[derive(Debug)]
    struct NpuDevice {
        id: DeviceId,
    }

    impl Device for NpuDevice {
        fn type_(&self) -> DeviceType {
            DeviceType::Char
        }

        fn id(&self) -> DeviceId {
            self.id
        }

        fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
            DevtmpfsNodeMeta::new_world_rw("npu0").ok()
        }

        fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
            // Lazily initialize mailbox and boot all 10 E31 cores on first open.
            if let Err(reason) = crate::mbox::mailbox() {
                aster_logger::println!("ASTERINAS_NPU_MBOX status=deferred reason={}", reason);
            }
            if let Err(reason) = crate::e31::ensure_e31_booted() {
                aster_logger::println!("ASTERINAS_NPU_E31 status=deferred reason={}", reason);
            }
            Ok(Box::new(NpuFile::new()))
        }
    }

    static NPU_XPU_HANDLE: Once<aster_core::device::xpu::XpuEngineHandle> = Once::new();

    pub(super) fn init_npu() {
        if !has_npu_cmdline() {
            return;
        }

        match probe_eic7700_npu() {
            Ok(()) => {
                let dev = Arc::new(NpuDevice {
                    id: DeviceId::new(MajorId::new(NPU_MAJOR), MinorId::new(NPU_MINOR)),
                });
                match char::register(dev) {
                    Ok(()) => {
                        NPU_XPU_HANDLE.call_once(|| {
                            aster_core::device::xpu::register_xpu_engine(
                                aster_core::device::xpu::XpuEngineDescriptor {
                                    id: "npu0",
                                    kind: aster_core::device::xpu::XpuEngineKind::Npu,
                                    device_path: "/dev/npu0",
                                    domain_name: "platform-dram-window",
                                    capabilities: aster_core::device::xpu::XpuCapabilityFlags::MATRIX_ML
                                        | aster_core::device::xpu::XpuCapabilityFlags::DMABUF_ZERO_COPY,
                                    max_concurrent_jobs: 1,
                                },
                            )
                        });
                        aster_logger::println!(
                            "ASTERINAS_NPU_DEV status=registered node=/dev/npu0"
                        );
                    }
                    Err(err) => {
                        aster_logger::println!("ASTERINAS_NPU_DEV status=failed err={:?}", err);
                    }
                }
            }
            Err(reason) => {
                aster_logger::println!("ASTERINAS_NPU_PROBE status=unavailable reason={}", reason);
            }
        }
    }
}

use component::{ComponentInitError, init_component};
#[cfg(target_arch = "riscv64")]
pub(crate) use driver::{hw_io, read_spram, write_spram};

#[init_component(process)]
fn init_process() -> Result<(), ComponentInitError> {
    #[cfg(target_arch = "riscv64")]
    driver::init_npu();
    Ok(())
}

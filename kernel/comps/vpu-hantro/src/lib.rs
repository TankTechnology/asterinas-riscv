// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700X Hardware VPU (VeriSilicon Hantro VC8000D + VCMD 1.2.1 + JDEC) driver.
//!
//! - **M1**: FDT probe (`eswin,video-decoder0`), lazy SYSCRG clock/reset power-up,
//!   AXIFE pass-through, VC8000D ASIC/Build/VCMD ID readback, PLIC0 IRQ 236.
//! - **M2**: Full safe-Rust `/dev/es_vdec` (+ `/dev/hantrodec` alias) driver with
//!   2 MiB Uncached DRAM VCMD command/status ring pools, `mmap`, all VCMD `'v'`
//!   and VDEC/DMA-Heap `'k'` ioctls, and zero-copy DMA-Heap IOVA bridge.

#![no_std]
#![deny(unsafe_code)]

#[cfg(target_arch = "riscv64")]
extern crate alloc;

#[cfg(target_arch = "riscv64")]
#[macro_use]
extern crate ostd_pod;

#[cfg(target_arch = "riscv64")]
macro_rules! __log_prefix {
    () => {
        "vpu-hantro: "
    };
}

#[cfg(target_arch = "riscv64")]
mod crg;
#[cfg(target_arch = "riscv64")]
mod mem;
#[cfg(target_arch = "riscv64")]
mod regs;
#[cfg(target_arch = "riscv64")]
mod vcmd;

#[cfg(target_arch = "riscv64")]
mod driver {
    use alloc::{boxed::Box, sync::Arc};
    use core::{
        sync::atomic::{AtomicU32, AtomicU64, Ordering},
        time::Duration,
    };

    use aster_core::{
        context::{read_user_val, write_user_bytes, write_user_val},
        device::{
            Device, DeviceType,
            registry::char,
            xpu::{
                XpuCapabilityFlags, XpuEngineDescriptor, XpuEngineHandle, XpuEngineKind,
                register_xpu_engine,
            },
        },
        events::IoEvents,
        fs::{
            devtmpfs::DevtmpfsNodeMeta,
            file::{Mappable, MappableObject, MappedObject, PerOpenFileOps, StatusFlags},
            vfs::{inode::FileOps, path::Path},
        },
        prelude::*,
        process::signal::{PollHandle, Pollable},
        time::wait::wait_until_or_timeout,
        util::ioctl::RawIoctl,
        vm::vmar::{FileMmapRequest, MapHandle},
    };
    use device_id::{DeviceId, MajorId, MinorId};
    use ostd::{
        arch::{
            boot::DEVICE_TREE,
            irq::{IRQ_CHIP, InterruptSourceInFdt, MappedIrqLine},
        },
        io::IoMem,
        irq::IrqLine,
        mm::{FallibleVmWrite, VmReader, VmWriter},
        sync::{Mutex, WaitQueue},
    };
    use spin::Once;

    use crate::{
        crg::{VpuCrg, VpuCrgSnapshot},
        mem::{DmaBufCfg, VpuMemTable},
        regs::{
            AXIFE_IOSIZE, VCMD_IOSIZE, VDEC_IOSIZE, VDEC_OFFSET, VDEC0_DEFAULT_BASE,
            VDEC0_MMIO_SIZE, VpuHwIdentity, enable_axife, read_and_clear_vcmd_irq,
            read_vpu_identity,
        },
        vcmd::{CMDBUF_POOL_TOTAL_SIZE, CMDBUF_UNIT_SIZE, VcmdEngine},
    };

    const VPU_MAJOR: u16 = 242;
    const VPU_MINOR_ES_VDEC: u32 = 0;
    const VPU_MINOR_HANTRODEC: u32 = 1;

    // Linux ioctl numbers for `/dev/es_vdec` & `/dev/hantrodec`
    // Magic 'k' (0x6b) from RockOS `hantrodec.h`
    const HANTRODEC_IOCGHWOFFSET: u32 = 0x8008_6b03; // _IOR('k', 3, unsigned long *)
    const HANTRODEC_IOCGHWIOSIZE: u32 = 0x8008_6b04; // _IOR('k', 4, struct regsize_desc *)
    const HANTRODEC_IOC_MC_OFFSETS: u32 = 0x8008_6b07; // _IOR('k', 7, unsigned long *)
    const HANTRODEC_IOC_MC_CORES: u32 = 0x8008_6b08; // _IOR('k', 8, unsigned int *)
    const HANTRODEC_IOX_ASIC_ID: u32 = 0xc008_6b14; // _IOWR('k', 20, struct core_param *)
    const HANTRODEC_IOCG_CORE_ID: u32 = 0x8008_6b15; // _IOR('k', 21, unsigned long)
    const HANTRODEC_IOX_ASIC_BUILD_ID: u32 = 0xc008_6b18; // _IOWR('k', 24, __u32 *)
    const HANTRODEC_IOX_SUBSYS: u32 = 0xc008_6b19; // _IOWR('k', 25, struct subsys_desc *)
    const HANTRODEC_IOC_APBFILTER_CONFIG: u32 = 0x8008_6b1f; // _IOR('k', 31, struct apbfilter_cfg *)
    const HANTRODEC_IOC_AXIFE_CONFIG: u32 = 0x8008_6b20; // _IOR('k', 32, struct axife_cfg *)
    const HANTRODEC_IOC_DMA_HEAP_GET_IOVA: u32 = 0x8008_6b21; // _IOR('k', 33, struct dmabuf_cfg *)
    const HANTRODEC_IOC_DMA_HEAP_PUT_IOVA: u32 = 0x8008_6b22; // _IOR('k', 34, unsigned int *)
    const HANTRODEC_IOC_ATTACH_USER_MEM: u32 = 0xc008_6b24; // _IOWR('k', 36, user_memory_desc *)
    const HANTRODEC_IOC_DETACH_USER_MEM: u32 = 0x8008_6b25; // _IOR('k', 37, user_memory_desc *)
    const HANTRODEC_IOC_SYNC_USER_MEM_CACHE: u32 = 0x8008_6b26; // _IOR('k', 38, user_memory_desc *)

    // Magic 'v' (0x76) from RockOS `hantrovcmd.h`
    const HANTRO_VCMD_IOCH_GET_CMDBUF_PARAMETER: u32 = 0xc008_7614; // _IOWR('v', 20, ...)
    const HANTRO_VCMD_IOCH_GET_CMDBUF_POOL_SIZE: u32 = 0xc008_7615; // _IOWR('v', 21, unsigned long)
    const HANTRO_VCMD_IOCH_SET_CMDBUF_POOL_BASE: u32 = 0xc008_7616; // _IOWR('v', 22, unsigned long)
    const HANTRO_VCMD_IOCH_GET_VCMD_PARAMETER: u32 = 0xc008_7618; // _IOWR('v', 24, ...)
    const HANTRO_VCMD_IOCH_RESERVE_CMDBUF: u32 = 0xc008_7619; // _IOWR('v', 25, ...)
    const HANTRO_VCMD_IOCH_LINK_RUN_CMDBUF: u32 = 0x8008_761a; // _IOR('v', 26, u16 *) [takes exchange_parameter]
    const HANTRO_VCMD_IOCH_WAIT_CMDBUF: u32 = 0x8008_761b; // _IOR('v', 27, u16 *)
    const HANTRO_VCMD_IOCH_RELEASE_CMDBUF: u32 = 0x8008_761c; // _IOR('v', 28, u16 *)
    const HANTRO_VCMD_IOCH_POLLING_CMDBUF: u32 = 0x8008_7628; // _IOR('v', 40, u16 *)

    // Linux `struct cmdbuf_mem_parameter` (72 B on riscv64 LP64)
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Pod)]
    struct CmdbufMemParameter {
        virt_cmdbuf_addr: u64,
        phy_cmdbuf_addr: u64,
        mmu_phy_cmdbuf_addr: u64,
        cmdbuf_total_size: u32,
        cmdbuf_unit_size: u16,
        _pad0: u16,
        virt_status_cmdbuf_addr: u64,
        phy_status_cmdbuf_addr: u64,
        mmu_phy_status_cmdbuf_addr: u64,
        status_cmdbuf_total_size: u32,
        status_cmdbuf_unit_size: u16,
        _pad1: u16,
        base_ddr_addr: u64,
    }

    // Linux `struct config_parameter` (24 B on riscv64)
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Pod)]
    struct ConfigParameter {
        module_type: u16,
        vcmd_core_num: u16,
        submodule_main_addr: u16,
        submodule_dec400_addr: u16,
        submodule_l2cache_addr: u16,
        submodule_mmu_addr: u16,
        submodule_mmu_write_addr: u16,
        submodule_axife_addr: u16,
        config_status_cmdbuf_id: u16,
        _pad: u16,
        vcmd_hw_version_id: u32,
    }

    // Linux `struct exchange_parameter` (24 B on riscv64)
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Pod)]
    struct ExchangeParameter {
        executing_time: u64,
        module_type: u16,
        cmdbuf_size: u16,
        priority: u16,
        cmdbuf_id: u16,
        core_id: u16,
        nid: u16,
        _pad: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Pod)]
    struct CoreParam {
        slice: u32,
        id: u32,
        core_type: u32,
        size: u32,
        asic_id: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Pod)]
    struct RegsizeDesc {
        slice: u32,
        id: u32,
        core_type: u32,
        size: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Pod)]
    struct SubsysDesc {
        subsys_num: u32,
        subsys_vcmd_num: u32,
    }

    struct VpuFdtConfig {
        base_addr: usize,
        irq_source: Option<InterruptSourceInFdt>,
    }

    struct VpuHardware {
        _crg: VpuCrg,
        _vdec_io: IoMem,
        identity: VpuHwIdentity,
        crg_before: VpuCrgSnapshot,
        crg_after: VpuCrgSnapshot,
        irq_pin: Option<u32>,
        _irq_line: Option<MappedIrqLine>,
        vcmd: VcmdEngine,
    }

    static VPU_FDT_CFG: Once<VpuFdtConfig> = Once::new();
    static VPU_HARDWARE: Mutex<Option<VpuHardware>> = Mutex::new(None);
    static VPU_IRQ_COUNT: AtomicU64 = AtomicU64::new(0);
    static VPU_IRQ_STATUS_LATCH: AtomicU32 = AtomicU32::new(0);
    static VPU_IRQ_WAIT_QUEUE: WaitQueue = WaitQueue::new();
    static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);

    fn probe_vpu_fdt() -> Option<VpuFdtConfig> {
        let tree = DEVICE_TREE.get()?;
        let node = tree.find_compatible(&["eswin,video-decoder0"])?;

        let mut base_addr = VDEC0_DEFAULT_BASE;
        if let Some(reg) = node.reg().and_then(|mut iter| iter.next()) {
            base_addr = reg.starting_address as usize;
        }

        // In EIC7700X DTB (`eswin-win2030-die0-soc.dtsi`), `interrupt-parent = <&plic0>`
        // lives on `vdec0`, while `interrupts = <236>` lives on child `vdec0@50100000`.
        let child_vdec = node
            .children()
            .find(|c| c.name.starts_with("vdec") && c.property("interrupts").is_some())
            .or_else(|| node.children().find(|c| c.property("interrupts").is_some()));

        if let Some(child) = child_vdec
            && let Some(prop) = child.property("base-addr")
            && prop.value.len() >= 4
        {
            let addr = u32::from_be_bytes(prop.value[0..4].try_into().unwrap()) as usize;
            if addr != 0 {
                base_addr = addr;
            }
        }

        let intr_prop = node
            .property("interrupts")
            .or_else(|| child_vdec.and_then(|c| c.property("interrupts")));
        let parent_prop = child_vdec
            .and_then(|c| c.property("interrupt-parent"))
            .or_else(|| node.property("interrupt-parent"))
            .or_else(|| {
                tree.find_node("/soc")
                    .and_then(|n| n.property("interrupt-parent"))
            })
            .or_else(|| {
                tree.find_node("/")
                    .and_then(|n| n.property("interrupt-parent"))
            });

        let irq_source = intr_prop.zip(parent_prop).and_then(|(intr, parent)| {
            if intr.value.len() < 4 || parent.value.len() < 4 {
                return None;
            }
            let pin = u32::from_be_bytes(intr.value[0..4].try_into().ok()?);
            let interrupt_parent = u32::from_be_bytes(parent.value[0..4].try_into().ok()?);
            Some(InterruptSourceInFdt {
                interrupt_parent,
                arguments: [pin],
            })
        });

        Some(VpuFdtConfig {
            base_addr,
            irq_source,
        })
    }

    /// Lazily powers up EIC7700X Video Cluster clocks/resets, probes VC8000D/VCMD
    /// hardware identity, binds PLIC0 IRQ 236, and initializes the VCMD 1.2.1
    /// command/status ring pools with a live DMA self-test.
    fn ensure_vpu_hw_ready() -> core::result::Result<(), &'static str> {
        let mut guard = VPU_HARDWARE.lock();
        if guard.is_some() {
            return Ok(());
        }

        let cfg = VPU_FDT_CFG.get().ok_or("vpu_fdt_node_missing")?;
        let crg = VpuCrg::acquire()?;
        let (crg_before, crg_after) = crg.power_up()?;

        let vdec_io = IoMem::acquire(cfg.base_addr..cfg.base_addr + VDEC0_MMIO_SIZE)
            .map_err(|_| "vpu_mmio_acquire_failed")?;

        enable_axife(&vdec_io)?;
        let _ = read_and_clear_vcmd_irq(&vdec_io);
        let identity = read_vpu_identity(&vdec_io, cfg.base_addr)?;

        let mut irq_pin = None;
        let mut irq_line_opt = None;
        if let Some(source) = cfg.irq_source
            && let Some(irq_chip) = IRQ_CHIP.get()
            && let Ok(irq_line) = IrqLine::alloc()
            && let Ok(mut mapped) = irq_chip.map_fdt_pin_to(source, irq_line)
        {
            let isr_io = vdec_io.clone();
            mapped.on_active(move |_| {
                let st = read_and_clear_vcmd_irq(&isr_io);
                if st != 0 {
                    VPU_IRQ_STATUS_LATCH.fetch_or(st, Ordering::AcqRel);
                }
                VPU_IRQ_COUNT.fetch_add(1, Ordering::Release);
                VPU_IRQ_WAIT_QUEUE.wake_all();
            });
            irq_pin = Some(source.arguments[0]);
            irq_line_opt = Some(mapped);
        }

        let vcmd = VcmdEngine::init(
            vdec_io.clone(),
            &VPU_IRQ_WAIT_QUEUE,
            &VPU_IRQ_COUNT,
            &VPU_IRQ_STATUS_LATCH,
        )?;
        let rep = vcmd.init_report;

        ostd::info!(
            "ASTERINAS_VPU_PROBE base={:#x} irq={:?} irq_cnt={} vcmd_id={:#010x} asic_id={:#010x} build_id={:#010x} vcmd_dma_ok={} dma_asic_id={:#010x} hw_exe={} cmd_pool={:#x} st_pool={:#x}",
            identity.base_addr,
            irq_pin,
            VPU_IRQ_COUNT.load(Ordering::Relaxed),
            identity.vcmd_hw_id,
            identity.asic_id,
            identity.hw_build_id,
            rep.dma_selftest_ok,
            rep.dma_asic_id,
            rep.hw_exe_count,
            rep.cmdbuf_pool_paddr,
            rep.status_pool_paddr,
        );

        *guard = Some(VpuHardware {
            _crg: crg,
            _vdec_io: vdec_io,
            identity,
            crg_before,
            crg_after,
            irq_pin,
            _irq_line: irq_line_opt,
            vcmd,
        });

        Ok(())
    }

    #[derive(Debug)]
    struct HantroDecDevice {
        id: DeviceId,
        node_name: &'static str,
    }

    impl Device for HantroDecDevice {
        fn type_(&self) -> DeviceType {
            DeviceType::Char
        }

        fn id(&self) -> DeviceId {
            self.id
        }

        fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
            DevtmpfsNodeMeta::new_world_rw(self.node_name).ok()
        }

        fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
            if let Err(reason) = ensure_vpu_hw_ready() {
                ostd::warn!("ASTERINAS_VPU_PROBE status=failed reason={}", reason);
                return Err(Error::new(Errno::ENODEV));
            }
            Ok(Box::new(HantroDecFile::new()))
        }
    }

    #[derive(Debug)]
    struct HantroDecFile {
        owner_id: u64,
        read_done: Mutex<bool>,
        mem_table: Mutex<VpuMemTable>,
    }

    impl HantroDecFile {
        fn new() -> Self {
            Self {
                owner_id: NEXT_OWNER_ID.fetch_add(1, Ordering::Relaxed),
                read_done: Mutex::new(false),
                mem_table: Mutex::new(VpuMemTable::default()),
            }
        }
    }

    impl Drop for HantroDecFile {
        fn drop(&mut self) {
            if let Some(ref mut hw) = *VPU_HARDWARE.lock() {
                hw.vcmd.cleanup_owner(self.owner_id, &VPU_IRQ_STATUS_LATCH);
            }
            self.mem_table.lock().clear();
        }
    }

    impl Pollable for HantroDecFile {
        fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
            mask & (IoEvents::IN | IoEvents::OUT)
        }
    }

    impl Mappable for HantroDecFile {
        fn map(&self, offset: usize, mut handle: MapHandle) -> Result<Box<dyn MappedObject>> {
            let guard = VPU_HARDWARE.lock();
            let Some(ref hw) = *guard else {
                return Err(Error::new(Errno::ENODEV));
            };
            let cmd_pool = hw.vcmd.cmdbuf_pool();
            let st_pool = hw.vcmd.status_pool();
            if offset == cmd_pool.paddr() {
                Ok(cmd_pool.map_into_userspace(&mut handle))
            } else if offset == st_pool.paddr() {
                Ok(st_pool.map_into_userspace(&mut handle))
            } else {
                Err(errno!(ENXIO, "unknown VCMD mmap physical offset"))
            }
        }
    }

    impl FileOps for HantroDecFile {
        fn read_at(
            &self,
            _offset: usize,
            writer: &mut VmWriter,
            _status_flags: StatusFlags,
        ) -> Result<usize> {
            let mut done = self.read_done.lock();
            if *done {
                return Ok(0);
            }
            *done = true;

            let guard = VPU_HARDWARE.lock();
            let Some(ref hw) = *guard else {
                return Err(Error::new(Errno::ENODEV));
            };
            let id = hw.identity;
            let rep = hw.vcmd.init_report;
            let text = alloc::format!(
                "vpu=eic7700x-vc8000d base={:#x} irq={:?} irq_count={}\n\
             vcmd_hw_id={:#010x} vcmd_ok={} vcmd_iosize={:#x}\n\
             vcmd_dma_selftest_ok={} dma_asic_id={:#010x} hw_exe={} last_irq_status={:#x}\n\
             cmdbuf_pool={:#x} status_pool={:#x} pool_size={:#x} unit_size={:#x}\n\
             asic_id={:#010x} hw_build_id={:#010x}\n\
             synth_cfg={:#010x} synth_cfg2={:#010x} synth_cfg3={:#010x} axife_cfg={:#010x}\n\
             crg_before=aclk:{:#x},root:{:#x},clken:{:#x},jd:{:#x},vd:{:#x},vc_rst:{:#x},jd_rst:{:#x},vd_rst:{:#x}\n\
             crg_after=aclk:{:#x},root:{:#x},clken:{:#x},jd:{:#x},vd:{:#x},vc_rst:{:#x},jd_rst:{:#x},vd_rst:{:#x}\n",
                id.base_addr,
                hw.irq_pin,
                VPU_IRQ_COUNT.load(Ordering::Relaxed),
                id.vcmd_hw_id,
                id.vcmd_detected(),
                VCMD_IOSIZE,
                rep.dma_selftest_ok,
                rep.dma_asic_id,
                rep.hw_exe_count,
                rep.last_irq_status,
                rep.cmdbuf_pool_paddr,
                rep.status_pool_paddr,
                CMDBUF_POOL_TOTAL_SIZE,
                CMDBUF_UNIT_SIZE,
                id.asic_id,
                id.hw_build_id,
                id.synth_cfg,
                id.synth_cfg2,
                id.synth_cfg3,
                id.axife_cfg,
                hw.crg_before.vc_aclk,
                hw.crg_before.vcdec_root,
                hw.crg_before.vc_clken,
                hw.crg_before.jd_clk,
                hw.crg_before.vd_clk,
                hw.crg_before.vc_rst,
                hw.crg_before.jd_rst,
                hw.crg_before.vd_rst,
                hw.crg_after.vc_aclk,
                hw.crg_after.vcdec_root,
                hw.crg_after.vc_clken,
                hw.crg_after.jd_clk,
                hw.crg_after.vd_clk,
                hw.crg_after.vc_rst,
                hw.crg_after.jd_rst,
                hw.crg_after.vd_rst,
            );
            let bytes = text.as_bytes();
            let to_write = bytes.len().min(writer.avail());
            writer.write_fallible(&mut VmReader::from(&bytes[..to_write]))?;
            Ok(to_write)
        }

        fn write_at(
            &self,
            _offset: usize,
            _reader: &mut VmReader,
            _status_flags: StatusFlags,
        ) -> Result<usize> {
            Err(Error::new(Errno::EPERM))
        }
    }

    impl PerOpenFileOps for HantroDecFile {
        fn check_seekable(&self) -> Result<()> {
            Err(errno!(ESPIPE))
        }

        fn is_offset_aware(&self) -> bool {
            false
        }

        fn mappable(&self, _request: FileMmapRequest) -> Result<MappableObject<'_>> {
            Ok(MappableObject::Device(self))
        }

        fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
            let cmd = raw_ioctl.cmd();
            let arg = raw_ioctl.arg();

            match cmd {
                // ===== Magic 'v' (VCMD) =====
                HANTRO_VCMD_IOCH_GET_CMDBUF_PARAMETER => {
                    let guard = VPU_HARDWARE.lock();
                    let Some(ref hw) = *guard else {
                        return Err(Error::new(Errno::ENODEV));
                    };
                    let cmd_pa = hw.vcmd.cmdbuf_pool().paddr() as u64;
                    let st_pa = hw.vcmd.status_pool().paddr() as u64;
                    let param = CmdbufMemParameter {
                        virt_cmdbuf_addr: 0,
                        phy_cmdbuf_addr: cmd_pa,
                        mmu_phy_cmdbuf_addr: cmd_pa,
                        cmdbuf_total_size: CMDBUF_POOL_TOTAL_SIZE as u32,
                        cmdbuf_unit_size: CMDBUF_UNIT_SIZE as u16,
                        _pad0: 0,
                        virt_status_cmdbuf_addr: 0,
                        phy_status_cmdbuf_addr: st_pa,
                        mmu_phy_status_cmdbuf_addr: st_pa,
                        status_cmdbuf_total_size: CMDBUF_POOL_TOTAL_SIZE as u32,
                        status_cmdbuf_unit_size: CMDBUF_UNIT_SIZE as u16,
                        _pad1: 0,
                        base_ddr_addr: 0,
                    };
                    write_user_val(arg, &param)?;
                    Ok(0)
                }
                HANTRO_VCMD_IOCH_GET_CMDBUF_POOL_SIZE => {
                    let sz = CMDBUF_POOL_TOTAL_SIZE as u64;
                    write_user_val(arg, &sz)?;
                    Ok(0)
                }
                HANTRO_VCMD_IOCH_SET_CMDBUF_POOL_BASE => Ok(0),
                HANTRO_VCMD_IOCH_GET_VCMD_PARAMETER => {
                    let mut param: ConfigParameter = read_user_val(arg)?;
                    let guard = VPU_HARDWARE.lock();
                    let Some(ref hw) = *guard else {
                        return Err(Error::new(Errno::ENODEV));
                    };
                    // VCMD_TYPE_DECODER == 2
                    if param.module_type == 2 {
                        let (main_off, axife_off) = VcmdEngine::submodule_offsets();
                        param.vcmd_core_num = 1;
                        param.submodule_main_addr = main_off;
                        param.submodule_dec400_addr = 0xffff;
                        param.submodule_l2cache_addr = 0xffff;
                        param.submodule_mmu_addr = 0xffff;
                        param.submodule_mmu_write_addr = 0xffff;
                        param.submodule_axife_addr = axife_off;
                        param.config_status_cmdbuf_id = 0;
                        param.vcmd_hw_version_id = hw.identity.vcmd_hw_id;
                    } else {
                        param.vcmd_core_num = 0;
                        param.submodule_main_addr = 0xffff;
                        param.submodule_dec400_addr = 0xffff;
                        param.submodule_l2cache_addr = 0xffff;
                        param.submodule_mmu_addr = 0xffff;
                        param.submodule_mmu_write_addr = 0xffff;
                        param.submodule_axife_addr = 0xffff;
                        param.config_status_cmdbuf_id = 0;
                        param.vcmd_hw_version_id = hw.identity.vcmd_hw_id;
                    }
                    write_user_val(arg, &param)?;
                    Ok(0)
                }
                HANTRO_VCMD_IOCH_RESERVE_CMDBUF => {
                    let mut ex: ExchangeParameter = read_user_val(arg)?;
                    let cmdbuf_id = {
                        let mut guard = VPU_HARDWARE.lock();
                        let Some(ref mut hw) = *guard else {
                            return Err(Error::new(Errno::ENODEV));
                        };
                        hw.vcmd.reserve_cmdbuf(self.owner_id)?
                    };
                    ex.cmdbuf_id = cmdbuf_id;
                    ex.cmdbuf_size = CMDBUF_UNIT_SIZE as u16;
                    ex.core_id = 0;
                    write_user_val(arg, &ex)?;
                    Ok(0)
                }
                HANTRO_VCMD_IOCH_LINK_RUN_CMDBUF => {
                    let mut ex: ExchangeParameter = read_user_val(arg)?;
                    {
                        let mut guard = VPU_HARDWARE.lock();
                        let Some(ref mut hw) = *guard else {
                            return Err(Error::new(Errno::ENODEV));
                        };
                        hw.vcmd.link_and_run_cmdbuf(
                            self.owner_id,
                            ex.cmdbuf_id,
                            ex.cmdbuf_size as usize,
                            &VPU_IRQ_STATUS_LATCH,
                        )?;
                    }
                    ex.core_id = 0;
                    write_user_val(arg, &ex)?;
                    Ok(0)
                }
                HANTRO_VCMD_IOCH_WAIT_CMDBUF => {
                    let req_id: u16 = read_user_val(arg)?;
                    let xpu_guard = VPU_XPU_HANDLE.get().map(|h| h.begin_job(0));
                    let start = aster_time::read_monotonic_time();
                    let deadline = start + Duration::from_millis(2000);
                    let spin_until = start + Duration::from_micros(150);
                    loop {
                        let irq_seq = VPU_IRQ_COUNT.load(Ordering::Acquire);
                        let ready = {
                            let mut guard = VPU_HARDWARE.lock();
                            let Some(ref mut hw) = *guard else {
                                return Err(Error::new(Errno::ENODEV));
                            };
                            hw.vcmd
                                .check_ready(self.owner_id, req_id, &VPU_IRQ_STATUS_LATCH)
                        };
                        if let Some(done_id) = ready {
                            write_user_val(arg, &done_id)?;
                            if let Some(g) = xpu_guard {
                                g.complete();
                            }
                            return Ok(0);
                        }
                        let now = aster_time::read_monotonic_time();
                        if now >= deadline {
                            return Err(errno!(ETIMEDOUT, "VCMD wait_cmdbuf timed out"));
                        }
                        if now < spin_until {
                            core::hint::spin_loop();
                        } else {
                            let _ = wait_until_or_timeout(
                                &VPU_IRQ_WAIT_QUEUE,
                                || {
                                    if VPU_IRQ_COUNT.load(Ordering::Acquire) != irq_seq {
                                        Some(())
                                    } else {
                                        None
                                    }
                                },
                                Duration::from_millis(2),
                            );
                        }
                    }
                }
                HANTRO_VCMD_IOCH_RELEASE_CMDBUF => {
                    let cmdbuf_id: u16 = read_user_val(arg)?;
                    let mut guard = VPU_HARDWARE.lock();
                    if let Some(ref mut hw) = *guard {
                        hw.vcmd.release_cmdbuf(self.owner_id, cmdbuf_id);
                    }
                    Ok(0)
                }
                HANTRO_VCMD_IOCH_POLLING_CMDBUF => {
                    let mut guard = VPU_HARDWARE.lock();
                    if let Some(ref mut hw) = *guard {
                        let _ = hw.vcmd.poll_hw_completion(&VPU_IRQ_STATUS_LATCH);
                    }
                    Ok(0)
                }

                // ===== Magic 'k' (VDEC / DMA-Heap) =====
                HANTRODEC_IOCGHWOFFSET => {
                    let guard = VPU_HARDWARE.lock();
                    let Some(ref hw) = *guard else {
                        return Err(Error::new(Errno::ENODEV));
                    };
                    let off = (hw.identity.base_addr + VDEC_OFFSET) as u64;
                    write_user_val(arg, &off)?;
                    Ok(0)
                }
                HANTRODEC_IOCGHWIOSIZE => {
                    let mut desc: RegsizeDesc = read_user_val(arg)?;
                    desc.size = match desc.core_type {
                        0 => VDEC_IOSIZE as u32,
                        _ => AXIFE_IOSIZE as u32,
                    };
                    write_user_val(arg, &desc)?;
                    Ok(0)
                }
                HANTRODEC_IOC_MC_OFFSETS => {
                    let guard = VPU_HARDWARE.lock();
                    let Some(ref hw) = *guard else {
                        return Err(Error::new(Errno::ENODEV));
                    };
                    let off = (hw.identity.base_addr + VDEC_OFFSET) as u64;
                    write_user_val(arg, &off)?;
                    Ok(0)
                }
                HANTRODEC_IOC_MC_CORES => {
                    let cores: u32 = 1;
                    write_user_val(arg, &cores)?;
                    Ok(0)
                }
                HANTRODEC_IOX_ASIC_ID => {
                    let mut cp: CoreParam = read_user_val(arg)?;
                    let guard = VPU_HARDWARE.lock();
                    let Some(ref hw) = *guard else {
                        return Err(Error::new(Errno::ENODEV));
                    };
                    cp.asic_id = hw.identity.asic_id;
                    cp.size = VDEC_IOSIZE as u32;
                    write_user_val(arg, &cp)?;
                    Ok(0)
                }
                HANTRODEC_IOCG_CORE_ID => Ok(0),
                HANTRODEC_IOX_ASIC_BUILD_ID => {
                    let guard = VPU_HARDWARE.lock();
                    let Some(ref hw) = *guard else {
                        return Err(Error::new(Errno::ENODEV));
                    };
                    let build_id = hw.identity.hw_build_id;
                    write_user_val(arg, &build_id)?;
                    Ok(0)
                }
                HANTRODEC_IOX_SUBSYS => {
                    let desc = SubsysDesc {
                        subsys_num: 1,
                        subsys_vcmd_num: 1,
                    };
                    write_user_val(arg, &desc)?;
                    Ok(0)
                }
                HANTRODEC_IOC_APBFILTER_CONFIG => {
                    let zeros = [0u8; 32];
                    write_user_bytes(arg, &zeros)?;
                    Ok(0)
                }
                HANTRODEC_IOC_AXIFE_CONFIG => {
                    let guard = VPU_HARDWARE.lock();
                    let Some(ref hw) = *guard else {
                        return Err(Error::new(Errno::ENODEV));
                    };
                    let mut buf = [0u8; 12];
                    buf[8..12].copy_from_slice(&hw.identity.axife_cfg.to_le_bytes());
                    write_user_bytes(arg, &buf)?;
                    Ok(0)
                }
                HANTRODEC_IOC_DMA_HEAP_GET_IOVA => {
                    let mut cfg: DmaBufCfg = read_user_val(arg)?;
                    cfg.iova = self.mem_table.lock().get_iova(cfg.dmabuf_fd)?;
                    write_user_val(arg, &cfg)?;
                    Ok(0)
                }
                HANTRODEC_IOC_DMA_HEAP_PUT_IOVA => {
                    let dmabuf_fd: i32 = read_user_val(arg)?;
                    self.mem_table.lock().put_iova(dmabuf_fd)?;
                    Ok(0)
                }
                HANTRODEC_IOC_ATTACH_USER_MEM
                | HANTRODEC_IOC_DETACH_USER_MEM
                | HANTRODEC_IOC_SYNC_USER_MEM_CACHE => Ok(0),
                other => {
                    ostd::warn!("ASTERINAS_VPU_IOCTL unhandled cmd={:#x}", other);
                    Err(Error::new(Errno::ENOTTY))
                }
            }
        }
    }

    static VPU_XPU_HANDLE: Once<XpuEngineHandle> = Once::new();

    pub(super) fn init_vpu() {
        let Some(cfg) = probe_vpu_fdt() else {
            return;
        };
        let base_addr = cfg.base_addr;
        let irq_pin = cfg.irq_source.map(|s| s.arguments[0]);
        VPU_FDT_CFG.call_once(|| cfg);

        VPU_XPU_HANDLE.call_once(|| {
            register_xpu_engine(XpuEngineDescriptor {
                id: "vpu0",
                kind: XpuEngineKind::Vpu,
                device_path: "/dev/es_vdec",
                domain_name: "hantro-vc8000d-axi40",
                capabilities: XpuCapabilityFlags::VIDEO_DECODE
                    | XpuCapabilityFlags::DMABUF_ZERO_COPY
                    | XpuCapabilityFlags::SYNC_FENCE,
                max_concurrent_jobs: 4,
            })
        });

        for &(minor, node_name) in &[
            (VPU_MINOR_ES_VDEC, "es_vdec"),
            (VPU_MINOR_HANTRODEC, "hantrodec"),
        ] {
            let dev = Arc::new(HantroDecDevice {
                id: DeviceId::new(MajorId::new(VPU_MAJOR), MinorId::new(minor)),
                node_name,
            });
            if let Err(err) = char::register(dev) {
                ostd::warn!(
                    "ASTERINAS_VPU_DEV status=failed node=/dev/{} err={:?}",
                    node_name,
                    err
                );
            }
        }
        ostd::info!(
            "ASTERINAS_VPU_DEV status=registered nodes=/dev/es_vdec,/dev/hantrodec base={:#x} irq={:?} mode=lazy-hw-init",
            base_addr,
            irq_pin,
        );
    }
}

use component::{ComponentInitError, init_component};

#[init_component(process)]
fn init_process() -> Result<(), ComponentInitError> {
    #[cfg(target_arch = "riscv64")]
    driver::init_vpu();
    Ok(())
}

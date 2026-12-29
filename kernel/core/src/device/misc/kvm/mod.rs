// SPDX-License-Identifier: MPL-2.0

//! Linux `/dev/kvm` hardware virtualization device for RISC-V H-extension (`10:232`).

mod mmio;
mod sbi;
mod uapi;

use core::{
    fmt::{self, Display},
    sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

use device_id::{DeviceId, MinorId};
use ostd::{
    arch::{
        cpu::extension::{IsaExtensions, cpu_machine_info, has_extensions},
        vm::{
            DEFAULT_HSTATUS, DEFAULT_SSTATUS, GStageSpace, RiscvVcpu, is_supported, kick_cpu,
            read_time,
        },
    },
    mm::{UFrame, VmIo},
    sync::WaitQueue,
    task::Task,
};

use self::{
    mmio::{DecodedMmio, complete_mmio_load, decode_mmio_insn, read_gpr, write_gpr},
    sbi::{HVIP_VSEIP, HVIP_VSSIP, HVIP_VSTIP, SbiOutcome},
    uapi::*,
};
use crate::{
    context::current_userspace,
    device::{Device, DeviceType, registry::char},
    events::{IoEvents, Observer},
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{
            AccessMode, FileCommon, FileLike, MappableObject, PerOpenFileOps, StatusFlags,
            file_table::{FdFlags, FileDesc, FileTableInsert},
            mkmod,
        },
        pseudofs::AnonInodeFs,
        vfs::{inode::FileOps, path::Path},
    },
    prelude::*,
    process::{
        Process,
        posix_thread::AsPosixThread,
        signal::{HandlePendingSignal, PollHandle, Pollable},
    },
    util::ioctl::RawIoctl,
    vm::{
        page_cache::{VmoHandle, VmoMapMode, VmoOptions},
        vmar::FileMmapRequest,
    },
};

const MAX_VCPUS: u32 = 8;
const MAX_MEMSLOTS: usize = 32;

// RISC-V `scause` codes for H-extension traps.
const SCAUSE_INTERRUPT_BIT: usize = 1usize << 63;
const SCAUSE_ILLEGAL_INSTRUCTION: usize = 2;
const SCAUSE_LOAD_ACCESS_FAULT: usize = 5;
const SCAUSE_STORE_ACCESS_FAULT: usize = 7;
const SCAUSE_VIRTUAL_SUPERVISOR_ECALL: usize = 10;
const SCAUSE_GUEST_INST_PAGE_FAULT: usize = 20;
const SCAUSE_GUEST_LOAD_PAGE_FAULT: usize = 21;
const SCAUSE_VIRTUAL_INSTRUCTION: usize = 22;
const SCAUSE_GUEST_STORE_PAGE_FAULT: usize = 23;

const INSN_WFI: u32 = 0x1050_0073;
const CSR_SEED: u32 = 0x015;
const CSR_STIMECMP: u32 = 0x14d;

static SEED_COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

/// Registers `/dev/kvm` (`10:232`) if the host RISC-V CPU supports the H-extension.
pub(super) fn init_in_first_kthread() {
    if !is_supported() {
        info!("kvm: RISC-V H-extension not detected; skipping /dev/kvm registration");
        return;
    }

    let dev = KvmCharDevice::new();
    if let Err(err) = char::register(dev) {
        warn!("kvm: failed to register /dev/kvm: {:?}", err);
    } else {
        info!("kvm: registered /dev/kvm (RISC-V H-extension Sv39x4)");
    }
}

#[derive(Debug)]
struct KvmCharDevice {
    id: DeviceId,
}

impl KvmCharDevice {
    fn new() -> Arc<Self> {
        let major = super::MISC_MAJOR.get().unwrap().get();
        let minor = MinorId::new(KVM_MINOR);
        Arc::new(Self {
            id: DeviceId::new(major, minor),
        })
    }
}

impl Device for KvmCharDevice {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        DevtmpfsNodeMeta::with_mode("kvm", mkmod!(a+rw)).ok()
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(KvmDevFile))
    }
}

fn check_extension(cap: usize) -> i32 {
    match cap {
        KVM_CAP_USER_MEMORY
        | KVM_CAP_ONE_REG
        | KVM_CAP_IMMEDIATE_EXIT
        | KVM_CAP_MP_STATE
        | KVM_CAP_READONLY_MEM
        | KVM_CAP_DESTROY_MEMORY_REGION_WORKS
        | KVM_CAP_JOIN_MEMORY_REGIONS_WORKS
        | KVM_CAP_INTERNAL_ERROR_DATA
        | KVM_CAP_IOEVENTFD
        | KVM_CAP_IOEVENTFD_NO_LENGTH
        | KVM_CAP_IOEVENTFD_ANY_LENGTH
        | KVM_CAP_IRQFD => 1,
        KVM_CAP_NR_VCPUS => ostd::cpu::num_cpus().min(MAX_VCPUS as usize) as i32,
        KVM_CAP_MAX_VCPUS | KVM_CAP_MAX_VCPU_ID => MAX_VCPUS as i32,
        KVM_CAP_NR_MEMSLOTS => MAX_MEMSLOTS as i32,
        _ => 0,
    }
}

fn install_anon_file(file: Arc<dyn FileLike>) -> Result<i32> {
    let current_task = Task::current().ok_or_else(|| errno!(EAGAIN, "no current task"))?;
    let thread_local = current_task
        .as_thread_local()
        .ok_or_else(|| errno!(EAGAIN, "no thread-local storage"))?;
    let file_table = thread_local.borrow_file_table();
    Ok(file_table.lock_and_insert(file, FdFlags::CLOEXEC)?.into())
}

/// Per-open handle for `/dev/kvm`.
struct KvmDevFile;

impl Pollable for KvmDevFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for KvmDevFile {
    fn read_at(
        &self,
        _offset: usize,
        _writer: &mut VmWriter,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EINVAL, "/dev/kvm does not support read"))
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _status_flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EINVAL, "/dev/kvm does not support write"))
    }
}

impl PerOpenFileOps for KvmDevFile {
    fn check_seekable(&self) -> Result<()> {
        Err(errno!(ESPIPE, "/dev/kvm is not seekable"))
    }

    fn is_offset_aware(&self) -> bool {
        false
    }

    fn ioctl(&self, _path: &Path, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            KVM_GET_API_VERSION => Ok(KVM_API_VERSION),
            KVM_CHECK_EXTENSION => Ok(check_extension(raw_ioctl.arg())),
            KVM_GET_VCPU_MMAP_SIZE => Ok(PAGE_SIZE as i32),
            KVM_CREATE_VM => {
                let vm = KvmVmFile::new()?;
                install_anon_file(vm)
            }
            _ => Err(errno!(ENOTTY, "unsupported /dev/kvm ioctl")),
        }
    }
}

#[derive(Clone, Debug)]
struct MemSlot {
    guest_phys_addr: u64,
    memory_size: u64,
    userspace_addr: u64,
    readonly: bool,
    log_dirty_pages: bool,
    dirty_bitmap: Vec<u64>,
}

#[derive(Clone, Copy, Debug)]
struct MemSlotInfo {
    guest_phys_addr: u64,
    userspace_addr: u64,
    readonly: bool,
    log_dirty_pages: bool,
}

impl MemSlot {
    fn info(&self) -> MemSlotInfo {
        MemSlotInfo {
            guest_phys_addr: self.guest_phys_addr,
            userspace_addr: self.userspace_addr,
            readonly: self.readonly,
            log_dirty_pages: self.log_dirty_pages,
        }
    }

    fn bitmap_words(memory_size: u64) -> usize {
        let npages = (memory_size / PAGE_SIZE as u64) as usize;
        npages.div_ceil(64)
    }
}

struct IoEventFdEntry {
    addr: u64,
    len: u32,
    datamatch: u64,
    has_datamatch: bool,
    file: Arc<dyn FileLike>,
}

struct IrqFdObserver {
    vm: Weak<KvmVmState>,
}

impl Observer<IoEvents> for IrqFdObserver {
    fn on_events(&self, events: &IoEvents) {
        if events.contains(IoEvents::IN)
            && let Some(vm) = self.vm.upgrade()
            && let Some(vcpu0) = vm.vcpu0.lock().clone()
        {
            // Avoid synchronous cross-CPU IPIs (`inter_processor_call`) while
            // an external eventfd spinlock may be held by the notifier.
            vcpu0
                .pending_irq_bits
                .fetch_or(HVIP_VSEIP, Ordering::Release);
            vcpu0.wake_wq.wake_all();
        }
    }
}

struct IrqFdEntry {
    gsi: u32,
    file: Arc<dyn FileLike>,
    _observer: Arc<IrqFdObserver>,
    _poller: PollHandle,
}

struct KvmVmState {
    gstage: GStageSpace,
    memslots: Mutex<BTreeMap<u32, MemSlot>>,
    vcpus: Mutex<BTreeMap<u32, Arc<KvmVcpuFile>>>,
    /// Lock-free / IRQ-safe handle to vCPU 0 for `KVM_IRQFD` wakeup injection.
    vcpu0: SpinLock<Option<Arc<KvmVcpuFile>>>,
    ioeventfds: Mutex<Vec<IoEventFdEntry>>,
    irqfds: Mutex<Vec<IrqFdEntry>>,
    /// `htimedelta` so guest `time` starts near 0 at VM creation.
    time_offset: u64,
}

impl KvmVmState {
    fn new() -> Result<Arc<Self>> {
        let gstage =
            GStageSpace::new().map_err(|_| errno!(ENOMEM, "failed to allocate G-stage"))?;
        let time_offset = 0u64.wrapping_sub(read_time());
        Ok(Arc::new(Self {
            gstage,
            memslots: Mutex::new(BTreeMap::new()),
            vcpus: Mutex::new(BTreeMap::new()),
            vcpu0: SpinLock::new(None),
            ioeventfds: Mutex::new(Vec::new()),
            irqfds: Mutex::new(Vec::new()),
            time_offset,
        }))
    }

    fn handle_irqfd(self: &Arc<Self>, req: KvmIrqFd) -> Result<()> {
        let current_task = Task::current().ok_or_else(|| errno!(EAGAIN, "no current task"))?;
        let thread_local = current_task
            .as_thread_local()
            .ok_or_else(|| errno!(EAGAIN, "no thread-local storage"))?;
        let fd = FileDesc::try_from(req.fd as i32)?;
        let file = {
            let ft = thread_local.borrow_file_table();
            ft.read().get_file(fd)?.clone()
        };

        let mut list = self.irqfds.lock();
        if (req.flags & KVM_IRQFD_FLAG_DEASSIGN) != 0 {
            list.retain(|e| !(e.gsi == req.gsi && Arc::ptr_eq(&e.file, &file)));
            return Ok(());
        }

        if list
            .iter()
            .any(|e| e.gsi == req.gsi && Arc::ptr_eq(&e.file, &file))
        {
            return Err(errno!(EBUSY, "irqfd already assigned"));
        }

        let observer = Arc::new(IrqFdObserver {
            vm: Arc::downgrade(self),
        });
        let mut poller = PollHandle::new(Arc::downgrade(&observer) as _);
        let initial = file.poll(IoEvents::IN, Some(&mut poller));
        list.push(IrqFdEntry {
            gsi: req.gsi,
            file,
            _observer: observer,
            _poller: poller,
        });
        drop(list);

        if initial.contains(IoEvents::IN)
            && let Some(vcpu0) = self.vcpu0.lock().clone()
        {
            vcpu0.set_pending_irq_bit(HVIP_VSEIP);
        }
        Ok(())
    }

    fn handle_ioeventfd(&self, req: KvmIoEventFd) -> Result<()> {
        if (req.flags & KVM_IOEVENTFD_FLAG_PIO) != 0 {
            return Err(errno!(EINVAL, "PIO ioeventfd not supported on RISC-V"));
        }
        if !matches!(req.len, 0 | 1 | 2 | 4 | 8) {
            return Err(errno!(EINVAL, "invalid ioeventfd length"));
        }
        let has_datamatch = (req.flags & KVM_IOEVENTFD_FLAG_DATAMATCH) != 0;
        let current_task = Task::current().ok_or_else(|| errno!(EAGAIN, "no current task"))?;
        let thread_local = current_task
            .as_thread_local()
            .ok_or_else(|| errno!(EAGAIN, "no thread-local storage"))?;
        let fd = FileDesc::try_from(req.fd)?;
        let file = {
            let ft = thread_local.borrow_file_table();
            ft.read().get_file(fd)?.clone()
        };

        let mut list = self.ioeventfds.lock();
        if (req.flags & KVM_IOEVENTFD_FLAG_DEASSIGN) != 0 {
            list.retain(|e| {
                !(e.addr == req.addr
                    && e.len == req.len
                    && e.has_datamatch == has_datamatch
                    && (!has_datamatch || e.datamatch == req.datamatch)
                    && Arc::ptr_eq(&e.file, &file))
            });
            return Ok(());
        }

        list.push(IoEventFdEntry {
            addr: req.addr,
            len: req.len,
            datamatch: req.datamatch,
            has_datamatch,
            file,
        });
        Ok(())
    }

    fn try_signal_ioeventfd(&self, addr: u64, len: u32, data: [u8; 8]) -> bool {
        let mask = match len {
            1 => 0xffu64,
            2 => 0xffffu64,
            4 => 0xffff_ffffu64,
            _ => u64::MAX,
        };
        let val = u64::from_le_bytes(data) & mask;
        let matched: Option<Arc<dyn FileLike>> = {
            let list = self.ioeventfds.lock();
            list.iter()
                .find(|e| {
                    e.addr == addr
                        && (e.len == 0 || e.len == len)
                        && (!e.has_datamatch || (e.datamatch & mask) == val)
                })
                .map(|e| e.file.clone())
        };
        if let Some(file) = matched {
            let inc = 1u64.to_le_bytes();
            let mut reader = VmReader::from(inc.as_slice()).to_fallible();
            let _ = file.write(&mut reader);
            true
        } else {
            false
        }
    }

    fn set_user_memory_region(&self, region: KvmUserspaceMemoryRegion) -> Result<()> {
        let slot_id = region.slot & 0xffff;
        if slot_id as usize >= MAX_MEMSLOTS {
            return Err(errno!(EINVAL, "memslot id out of range"));
        }
        if !region.guest_phys_addr.is_multiple_of(PAGE_SIZE as u64)
            || !region.memory_size.is_multiple_of(PAGE_SIZE as u64)
            || !region.userspace_addr.is_multiple_of(PAGE_SIZE as u64)
        {
            return Err(errno!(EINVAL, "memslot address/size must be page-aligned"));
        }

        let readonly = (region.flags & KVM_MEM_READONLY) != 0;
        let log_dirty_pages = (region.flags & KVM_MEM_LOG_DIRTY_PAGES) != 0;

        let mut wp_range: Option<(usize, usize)> = None;
        {
            let mut slots = self.memslots.lock();

            // In-place flags-only update (e.g., enabling/disabling KVM_MEM_LOG_DIRTY_PAGES).
            if region.memory_size != 0
                && let Some(existing) = slots.get_mut(&slot_id)
                && existing.guest_phys_addr == region.guest_phys_addr
                && existing.memory_size == region.memory_size
                && existing.userspace_addr == region.userspace_addr
            {
                let was_logging = existing.log_dirty_pages;
                existing.readonly = readonly;
                existing.log_dirty_pages = log_dirty_pages;
                if log_dirty_pages && !was_logging {
                    existing.dirty_bitmap = vec![0u64; MemSlot::bitmap_words(existing.memory_size)];
                    wp_range = Some((
                        existing.guest_phys_addr as usize,
                        existing.memory_size as usize,
                    ));
                } else if !log_dirty_pages && was_logging {
                    existing.dirty_bitmap.clear();
                } else if readonly {
                    wp_range = Some((
                        existing.guest_phys_addr as usize,
                        existing.memory_size as usize,
                    ));
                }
                drop(slots);
                if let Some((gpa, size)) = wp_range {
                    self.gstage.write_protect_range(gpa, size);
                }
                return Ok(());
            }

            if let Some(old) = slots.remove(&slot_id) {
                self.gstage
                    .unmap_range(old.guest_phys_addr as usize, old.memory_size as usize);
            }

            if region.memory_size == 0 {
                return Ok(());
            }

            let new_end = region
                .guest_phys_addr
                .checked_add(region.memory_size)
                .ok_or_else(|| errno!(EINVAL, "memslot overflow"))?;
            for other in slots.values() {
                let other_end = other.guest_phys_addr + other.memory_size;
                if region.guest_phys_addr < other_end && new_end > other.guest_phys_addr {
                    return Err(errno!(EEXIST, "overlapping KVM memory region"));
                }
            }

            let dirty_bitmap = if log_dirty_pages {
                vec![0u64; MemSlot::bitmap_words(region.memory_size)]
            } else {
                Vec::new()
            };

            slots.insert(
                slot_id,
                MemSlot {
                    guest_phys_addr: region.guest_phys_addr,
                    memory_size: region.memory_size,
                    userspace_addr: region.userspace_addr,
                    readonly,
                    log_dirty_pages,
                    dirty_bitmap,
                },
            );
        }
        Ok(())
    }

    fn find_memslot(&self, gpa: u64) -> Option<MemSlotInfo> {
        let slots = self.memslots.lock();
        for slot in slots.values() {
            if gpa >= slot.guest_phys_addr && gpa < slot.guest_phys_addr + slot.memory_size {
                return Some(slot.info());
            }
        }
        None
    }

    fn mark_page_dirty(&self, gpa: u64) {
        let mut slots = self.memslots.lock();
        for slot in slots.values_mut() {
            if gpa >= slot.guest_phys_addr && gpa < slot.guest_phys_addr + slot.memory_size {
                if slot.log_dirty_pages {
                    let page_idx = ((gpa - slot.guest_phys_addr) / PAGE_SIZE as u64) as usize;
                    let word = page_idx / 64;
                    if let Some(entry) = slot.dirty_bitmap.get_mut(word) {
                        *entry |= 1u64 << (page_idx % 64);
                    }
                }
                return;
            }
        }
    }

    fn get_dirty_log(&self, req: KvmDirtyLog) -> Result<()> {
        let slot_id = req.slot & 0xffff;
        if req.dirty_bitmap == 0 {
            return Err(errno!(EINVAL, "null dirty_bitmap pointer"));
        }

        let (snapshot, dirty_gpas) = {
            let mut slots = self.memslots.lock();
            let slot = slots
                .get_mut(&slot_id)
                .ok_or_else(|| errno!(ENOENT, "memslot does not exist"))?;
            if !slot.log_dirty_pages {
                return Err(errno!(EINVAL, "dirty logging not enabled for memslot"));
            }

            let mut dirty_gpas = Vec::new();
            for (word_idx, &word) in slot.dirty_bitmap.iter().enumerate() {
                let mut w = word;
                while w != 0 {
                    let bit = w.trailing_zeros() as usize;
                    let page_idx = word_idx * 64 + bit;
                    let gpa = (slot.guest_phys_addr as usize) + page_idx * PAGE_SIZE;
                    dirty_gpas.push(gpa);
                    w &= w - 1;
                }
            }

            let snapshot = slot.dirty_bitmap.clone();
            slot.dirty_bitmap.fill(0);
            (snapshot, dirty_gpas)
        };

        if !dirty_gpas.is_empty() {
            self.gstage.write_protect_pages(&dirty_gpas);
        }

        let user_base = req.dirty_bitmap as usize;
        for (i, word) in snapshot.iter().enumerate() {
            current_userspace!().write_val(user_base + i * 8, word)?;
        }
        Ok(())
    }

    fn inject_ipi_mask(&self, hart_mask: u64, hart_mask_base: u64) {
        let vcpus = self.vcpus.lock();
        for (&id, vcpu) in vcpus.iter() {
            let id_u64 = id as u64;
            if hart_mask_base == u64::MAX
                || (id_u64 >= hart_mask_base
                    && (id_u64 - hart_mask_base) < 64
                    && ((hart_mask >> (id_u64 - hart_mask_base)) & 1) != 0)
            {
                vcpu.set_pending_irq_bit(HVIP_VSSIP);
            }
        }
    }

    fn hsm_start(&self, hart_id: u64, start_addr: u64, opaque: u64) -> isize {
        let target = {
            let vcpus = self.vcpus.lock();
            vcpus.get(&(hart_id as u32)).cloned()
        };
        let Some(vcpu) = target else {
            return -3; // SBI_ERR_INVALID_PARAM
        };
        if vcpu
            .mp_state
            .compare_exchange(
                KVM_MP_STATE_STOPPED,
                KVM_MP_STATE_RUNNABLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return -7; // SBI_ERR_ALREADY_AVAILABLE
        }
        *vcpu.hsm_start_req.lock() = Some((start_addr as usize, hart_id as usize, opaque as usize));
        vcpu.kick();
        0
    }

    fn hsm_status(&self, hart_id: u64) -> isize {
        let target = {
            let vcpus = self.vcpus.lock();
            vcpus.get(&(hart_id as u32)).cloned()
        };
        let Some(vcpu) = target else {
            return -3; // SBI_ERR_INVALID_PARAM
        };
        if vcpu.mp_state.load(Ordering::Acquire) == KVM_MP_STATE_RUNNABLE {
            0 // STARTED
        } else {
            1 // STOPPED
        }
    }
}

/// Anonymous file descriptor for a KVM VM (`KVM_CREATE_VM`).
struct KvmVmFile {
    state: Arc<KvmVmState>,
    common: FileCommon,
}

impl KvmVmFile {
    fn new() -> Result<Arc<Self>> {
        let state = KvmVmState::new()?;
        let path = AnonInodeFs::new_path(|_| "anon_inode:kvm-vm".to_string());
        Ok(Arc::new(Self {
            state,
            common: FileCommon::new(path, AccessMode::O_RDWR, StatusFlags::empty()),
        }))
    }
}

impl Pollable for KvmVmFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileLike for KvmVmFile {
    fn read(&self, _writer: &mut VmWriter) -> Result<usize> {
        Err(errno!(EINVAL, "kvm-vm fd does not support read"))
    }

    fn write(&self, _reader: &mut VmReader) -> Result<usize> {
        Err(errno!(EINVAL, "kvm-vm fd does not support write"))
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            KVM_CHECK_EXTENSION => Ok(check_extension(raw_ioctl.arg())),
            KVM_SET_USER_MEMORY_REGION | KVM_SET_USER_MEMORY_REGION2 => {
                let region: KvmUserspaceMemoryRegion =
                    current_userspace!().read_val(raw_ioctl.arg())?;
                self.state.set_user_memory_region(region)?;
                Ok(0)
            }
            KVM_CREATE_VCPU => {
                let vcpu_id = raw_ioctl.arg() as u32;
                if vcpu_id >= MAX_VCPUS {
                    return Err(errno!(EINVAL, "vCPU id exceeds MAX_VCPUS"));
                }
                let vcpu = KvmVcpuFile::new(vcpu_id, self.state.clone())?;
                {
                    let mut vcpus = self.state.vcpus.lock();
                    if vcpus.contains_key(&vcpu_id) {
                        return Err(errno!(EEXIST, "vCPU id already exists"));
                    }
                    vcpus.insert(vcpu_id, vcpu.clone());
                }
                if vcpu_id == 0 {
                    *self.state.vcpu0.lock() = Some(vcpu.clone());
                }
                install_anon_file(vcpu)
            }
            KVM_GET_DIRTY_LOG => {
                let req: KvmDirtyLog = current_userspace!().read_val(raw_ioctl.arg())?;
                self.state.get_dirty_log(req)?;
                Ok(0)
            }
            KVM_IRQFD => {
                let req: KvmIrqFd = current_userspace!().read_val(raw_ioctl.arg())?;
                self.state.handle_irqfd(req)?;
                Ok(0)
            }
            KVM_IOEVENTFD => {
                let req: KvmIoEventFd = current_userspace!().read_val(raw_ioctl.arg())?;
                self.state.handle_ioeventfd(req)?;
                Ok(0)
            }
            KVM_CREATE_DEVICE => Err(errno!(ENODEV, "in-kernel irqchip/device not supported")),
            _ => Err(errno!(ENOTTY, "unsupported kvm-vm ioctl")),
        }
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo;
        impl Display for FdInfo {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                writeln!(f, "pos:\t0")
            }
        }
        Box::new(FdInfo)
    }
}

struct KvmVcpuInner {
    vcpu: RiscvVcpu,
    pending_mmio: Option<DecodedMmio>,
    pending_sbi_userspace: bool,
    timer_deadline: Option<u64>,
    satp_mode: u64,
    /// Per-vCPU enabled `KVM_RISCV_ISA_EXT_*` bitmask (indices `0..62`).
    isa_ext_enabled: u64,
}

/// Anonymous file descriptor for a KVM vCPU (`KVM_CREATE_VCPU`).
struct KvmVcpuFile {
    vcpu_id: u32,
    vm: Arc<KvmVmState>,
    run_vmo: VmoHandle,
    run_frame: UFrame,
    /// Lock-free MP state (`KVM_MP_STATE_RUNNABLE` / `KVM_MP_STATE_STOPPED`).
    mp_state: AtomicU32,
    /// Pending SBI HSM `HART_START` entry `(sepc, a0, a1)`.
    hsm_start_req: SpinLock<Option<(usize, usize, usize)>>,
    /// Host CPU ID currently executing this vCPU in guest mode (`-1` if not in guest mode).
    running_cpu: AtomicI32,
    /// Wait queue for stopped or `wfi`-idling vCPUs.
    wake_wq: WaitQueue,
    /// Cross-vCPU pending IRQ bits (`HVIP_VSEIP`, `HVIP_VSSIP`).
    pending_irq_bits: AtomicUsize,
    inner: Mutex<KvmVcpuInner>,
    common: FileCommon,
}

impl KvmVcpuFile {
    fn new(vcpu_id: u32, vm: Arc<KvmVmState>) -> Result<Arc<Self>> {
        let mut vcpu = RiscvVcpu::new().map_err(|_| errno!(ENODEV, "H-extension unavailable"))?;
        vcpu.htimedelta = vm.time_offset;
        let run_vmo = VmoOptions::new(PAGE_SIZE).alloc()?;
        let (run_page, _) = run_vmo
            .try_commit_page(0, VmoMapMode::SharedWrite)
            .map_err(|_| errno!(ENOMEM, "failed to commit kvm_run page"))?;
        let run_frame: UFrame = run_page.into();
        let path = AnonInodeFs::new_path(|_| "anon_inode:kvm-vcpu".to_string());
        let mp_state = if vcpu_id == 0 {
            KVM_MP_STATE_RUNNABLE
        } else {
            KVM_MP_STATE_STOPPED
        };

        Ok(Arc::new(Self {
            vcpu_id,
            vm,
            run_vmo,
            run_frame,
            mp_state: AtomicU32::new(mp_state),
            hsm_start_req: SpinLock::new(None),
            running_cpu: AtomicI32::new(-1),
            wake_wq: WaitQueue::new(),
            pending_irq_bits: AtomicUsize::new(0),
            inner: Mutex::new(KvmVcpuInner {
                vcpu,
                pending_mmio: None,
                pending_sbi_userspace: false,
                timer_deadline: None,
                satp_mode: 8, // Sv39
                isa_ext_enabled: Self::host_isa_ext_mask(),
            }),
            common: FileCommon::new(path, AccessMode::O_RDWR, StatusFlags::empty()),
        }))
    }

    fn kick(&self) {
        self.wake_wq.wake_all();
        let cpu = self.running_cpu.load(Ordering::Acquire);
        if cpu >= 0 {
            kick_cpu(cpu as usize);
        }
    }

    fn set_pending_irq_bit(&self, bit: usize) {
        self.pending_irq_bits.fetch_or(bit, Ordering::Release);
        self.kick();
    }

    fn clear_pending_irq_bit(&self, bit: usize) {
        self.pending_irq_bits.fetch_and(!bit, Ordering::Release);
    }

    fn write_run_header(&self, exit_reason: u32) -> Result<()> {
        let mut hdr: KvmRunHeader = self.run_frame.read_val(0)?;
        hdr.exit_reason = exit_reason;
        self.run_frame.write_val(0, &hdr)?;
        Ok(())
    }

    fn run_vcpu(&self) -> Result<i32> {
        let mut inner = self.inner.lock();

        // Check `immediate_exit` set by userspace before entry.
        let hdr: KvmRunHeader = self.run_frame.read_val(0)?;
        if hdr.immediate_exit != 0 {
            self.write_run_header(KVM_EXIT_INTR)?;
            return Err(errno!(EINTR, "KVM immediate_exit requested"));
        }

        // Complete pending userspace MMIO load/store from the previous exit.
        if let Some(pending) = inner.pending_mmio.take() {
            if !pending.is_write {
                let mmio: KvmRunMmio = self.run_frame.read_val(KVM_RUN_UNION_OFFSET)?;
                complete_mmio_load(&mut inner.vcpu.arch.regs, pending, mmio.data);
            }
            inner.vcpu.arch.status.sepc =
                inner.vcpu.arch.status.sepc.wrapping_add(pending.insn_len);
        }

        // Complete pending userspace SBI call from the previous exit.
        if inner.pending_sbi_userspace {
            inner.pending_sbi_userspace = false;
            let sbi: KvmRunRiscvSbi = self.run_frame.read_val(KVM_RUN_UNION_OFFSET)?;
            inner.vcpu.arch.regs.a0 = sbi.ret[0] as usize;
            inner.vcpu.arch.regs.a1 = sbi.ret[1] as usize;
        }

        let current_process =
            Process::current().ok_or_else(|| errno!(EAGAIN, "no current process"))?;
        let current_task = Task::current().ok_or_else(|| errno!(EAGAIN, "no current task"))?;

        loop {
            // Check `immediate_exit` set by userspace on every iteration (e.g. QEMU stop/migrate).
            if self.run_frame.read_val::<u8>(1)? != 0 {
                self.write_run_header(KVM_EXIT_INTR)?;
                return Err(errno!(EINTR, "KVM immediate_exit requested"));
            }

            // Check pending POSIX signals for the vCPU thread.
            if let Some(posix_thread) = current_task.as_posix_thread()
                && posix_thread.has_pending()
            {
                self.write_run_header(KVM_EXIT_INTR)?;
                return Err(errno!(EINTR, "signal pending during KVM_RUN"));
            }

            // If secondary vCPU is STOPPED (HSM), sleep cleanly on `wake_wq` until started or signaled.
            if self.mp_state.load(Ordering::Acquire) != KVM_MP_STATE_RUNNABLE {
                drop(inner);
                let _ = self.wake_wq.wait_until_or_timeout(
                    || {
                        let runnable =
                            self.mp_state.load(Ordering::Acquire) == KVM_MP_STATE_RUNNABLE;
                        let sig = current_task
                            .as_posix_thread()
                            .is_some_and(|t| t.has_pending());
                        let imm = self.run_frame.read_val::<u8>(1).unwrap_or(0) != 0;
                        (runnable || sig || imm).then_some(())
                    },
                    &Duration::from_millis(20),
                );
                inner = self.inner.lock();
                continue;
            }

            // Apply pending SBI HSM `HART_START` reset state if queued by another vCPU.
            if let Some((sepc, a0, a1)) = self.hsm_start_req.lock().take() {
                inner.vcpu.arch.status.sepc = sepc;
                inner.vcpu.arch.status.sstatus = DEFAULT_SSTATUS;
                inner.vcpu.arch.status.hstatus = DEFAULT_HSTATUS;
                inner.vcpu.supp.csrs.vsatp = 0;
                inner.vcpu.supp.csrs.vsie = 0;
                inner.vcpu.supp.csrs.vsstatus = 1 << 13;
                inner.vcpu.arch.regs.a0 = a0;
                inner.vcpu.arch.regs.a1 = a1;
                inner.pending_mmio = None;
                inner.pending_sbi_userspace = false;
            }

            // Check software timer deadline for hosts without Sstc.
            if let Some(deadline) = inner.timer_deadline {
                let now = read_time().wrapping_add(inner.vcpu.htimedelta);
                if now >= deadline {
                    inner.vcpu.supp.csrs.hvip |= HVIP_VSTIP;
                    inner.timer_deadline = None;
                }
            }

            // Atomically consume pending edge-triggered VSSIP before entering guest mode so
            // a new IPI arriving during `vcpu.run()` is never erased on exit; mirror level VSEIP.
            let consumed_vssip = self
                .pending_irq_bits
                .fetch_and(!HVIP_VSSIP, Ordering::AcqRel)
                & HVIP_VSSIP;
            let level_vseip = self.pending_irq_bits.load(Ordering::Acquire) & HVIP_VSEIP;
            inner.vcpu.supp.csrs.hvip =
                (inner.vcpu.supp.csrs.hvip & !HVIP_VSEIP) | level_vseip | consumed_vssip;

            let exit = inner.vcpu.run(&self.vm.gstage, &self.running_cpu);

            // Host interrupt: already delivered upon IRQ re-enable in `RiscvVcpu::run`.
            if (exit.scause & SCAUSE_INTERRUPT_BIT) != 0 {
                Task::yield_now();
                continue;
            }

            match exit.scause {
                SCAUSE_VIRTUAL_SUPERVISOR_ECALL => {
                    let vm = self.vm.clone();
                    let mut deadline = inner.timer_deadline;
                    let outcome = sbi::handle_ecall(
                        &mut inner.vcpu,
                        &mut deadline,
                        &mut |mask, base| vm.inject_ipi_mask(mask, base),
                        &mut |hart, addr, opaque| vm.hsm_start(hart, addr, opaque),
                        &mut |hart| vm.hsm_status(hart),
                    );
                    inner.timer_deadline = deadline;
                    match outcome {
                        SbiOutcome::Resume => continue,
                        SbiOutcome::SystemEvent(ev) => {
                            self.run_frame.write_val(KVM_RUN_UNION_OFFSET, &ev)?;
                            self.write_run_header(KVM_EXIT_SYSTEM_EVENT)?;
                            return Ok(0);
                        }
                        SbiOutcome::ForwardUserspace(sbi_req) => {
                            inner.pending_sbi_userspace = true;
                            self.run_frame.write_val(KVM_RUN_UNION_OFFSET, &sbi_req)?;
                            self.write_run_header(KVM_EXIT_RISCV_SBI)?;
                            return Ok(0);
                        }
                    }
                }
                SCAUSE_LOAD_ACCESS_FAULT | SCAUSE_STORE_ACCESS_FAULT => {
                    let is_store = exit.scause == SCAUSE_STORE_ACCESS_FAULT;
                    if let Ok(gpa) = mmio::translate_gva_to_gpa(
                        &self.vm.gstage,
                        inner.vcpu.supp.csrs.vsatp,
                        exit.stval,
                    ) {
                        let gpa_u64 = gpa as u64;
                        if let Some(slot) = self.vm.find_memslot(gpa_u64) {
                            if !is_store || !slot.readonly {
                                let gpa_page = gpa & !(PAGE_SIZE - 1);
                                let hva = (slot.userspace_addr as usize)
                                    + (gpa_page - slot.guest_phys_addr as usize);
                                let frame = {
                                    let vmar_guard = current_process.lock_vmar();
                                    let vmar = vmar_guard
                                        .as_ref()
                                        .ok_or_else(|| errno!(EFAULT, "process has no VMAR"))?;
                                    vmar.pin_user_page(hva, !slot.readonly)?
                                };
                                self.vm
                                    .gstage
                                    .map_page(gpa_page, frame, !slot.readonly, true)
                                    .map_err(|_| errno!(ENOMEM, "failed to map G-stage page"))?;
                                continue;
                            }
                        }
                        let decoded = decode_mmio_insn(
                            &self.vm.gstage,
                            inner.vcpu.supp.csrs.vsatp,
                            inner.vcpu.arch.status.sepc,
                            exit.htinst,
                            gpa_u64,
                            is_store,
                            &inner.vcpu.arch.regs,
                        )?;
                        if decoded.is_write
                            && self.vm.try_signal_ioeventfd(
                                decoded.phys_addr,
                                decoded.len,
                                decoded.data,
                            )
                        {
                            inner.vcpu.arch.status.sepc =
                                inner.vcpu.arch.status.sepc.wrapping_add(decoded.insn_len);
                            continue;
                        }
                        inner.pending_mmio = Some(decoded);
                        let mmio = KvmRunMmio {
                            phys_addr: decoded.phys_addr,
                            data: decoded.data,
                            len: decoded.len,
                            is_write: u8::from(decoded.is_write),
                            _pad: [0; 3],
                        };
                        self.run_frame.write_val(KVM_RUN_UNION_OFFSET, &mmio)?;
                        self.write_run_header(KVM_EXIT_MMIO)?;
                        return Ok(0);
                    }
                    warn!(
                        "kvm: vcpu {} unhandled access fault scause={:#x} sepc={:#x} stval={:#x} vsatp={:#x}",
                        self.vcpu_id,
                        exit.scause,
                        inner.vcpu.arch.status.sepc,
                        exit.stval,
                        inner.vcpu.supp.csrs.vsatp
                    );
                    self.write_run_header(KVM_EXIT_UNKNOWN)?;
                    return Ok(0);
                }
                SCAUSE_GUEST_INST_PAGE_FAULT
                | SCAUSE_GUEST_LOAD_PAGE_FAULT
                | SCAUSE_GUEST_STORE_PAGE_FAULT => {
                    let is_store = exit.scause == SCAUSE_GUEST_STORE_PAGE_FAULT;
                    let gpa = if exit.scause == SCAUSE_GUEST_INST_PAGE_FAULT {
                        (exit.htval as u64) << 2
                    } else {
                        ((exit.htval as u64) << 2) | ((exit.stval as u64) & 0x3)
                    };

                    if let Some(slot) = self.vm.find_memslot(gpa) {
                        if is_store && slot.readonly {
                            // Store to read-only memslot -> treat as MMIO exit.
                            let decoded = decode_mmio_insn(
                                &self.vm.gstage,
                                inner.vcpu.supp.csrs.vsatp,
                                inner.vcpu.arch.status.sepc,
                                exit.htinst,
                                gpa,
                                true,
                                &inner.vcpu.arch.regs,
                            )?;
                            inner.pending_mmio = Some(decoded);
                            let mmio = KvmRunMmio {
                                phys_addr: decoded.phys_addr,
                                data: decoded.data,
                                len: decoded.len,
                                is_write: 1,
                                _pad: [0; 3],
                            };
                            self.run_frame.write_val(KVM_RUN_UNION_OFFSET, &mmio)?;
                            self.write_run_header(KVM_EXIT_MMIO)?;
                            return Ok(0);
                        }

                        // Demand-page or un-write-protect the RAM memslot into G-stage Sv39x4.
                        let gpa_page = (gpa as usize) & !(PAGE_SIZE - 1);
                        if is_store && slot.log_dirty_pages {
                            self.vm.mark_page_dirty(gpa_page as u64);
                            if self.vm.gstage.mark_writable(gpa_page) {
                                continue;
                            }
                        }

                        let map_writable = !slot.readonly && (!slot.log_dirty_pages || is_store);
                        let hva = (slot.userspace_addr as usize)
                            + (gpa_page - slot.guest_phys_addr as usize);
                        let frame = {
                            let vmar_guard = current_process.lock_vmar();
                            let vmar = vmar_guard
                                .as_ref()
                                .ok_or_else(|| errno!(EFAULT, "process has no VMAR"))?;
                            vmar.pin_user_page(hva, !slot.readonly)?
                        };
                        self.vm
                            .gstage
                            .map_page(gpa_page, frame, map_writable, true)
                            .map_err(|_| errno!(ENOMEM, "failed to map G-stage page"))?;
                        continue;
                    }

                    if exit.scause == SCAUSE_GUEST_INST_PAGE_FAULT {
                        self.write_run_header(KVM_EXIT_FAIL_ENTRY)?;
                        return Ok(0);
                    }

                    // Unmapped GPA load/store -> decode MMIO and check ioeventfd / exit to VMM.
                    let decoded = decode_mmio_insn(
                        &self.vm.gstage,
                        inner.vcpu.supp.csrs.vsatp,
                        inner.vcpu.arch.status.sepc,
                        exit.htinst,
                        gpa,
                        is_store,
                        &inner.vcpu.arch.regs,
                    )?;
                    if decoded.is_write
                        && self.vm.try_signal_ioeventfd(
                            decoded.phys_addr,
                            decoded.len,
                            decoded.data,
                        )
                    {
                        inner.vcpu.arch.status.sepc =
                            inner.vcpu.arch.status.sepc.wrapping_add(decoded.insn_len);
                        continue;
                    }
                    inner.pending_mmio = Some(decoded);
                    let mmio = KvmRunMmio {
                        phys_addr: decoded.phys_addr,
                        data: decoded.data,
                        len: decoded.len,
                        is_write: u8::from(decoded.is_write),
                        _pad: [0; 3],
                    };
                    self.run_frame.write_val(KVM_RUN_UNION_OFFSET, &mmio)?;
                    self.write_run_header(KVM_EXIT_MMIO)?;
                    return Ok(0);
                }
                SCAUSE_ILLEGAL_INSTRUCTION | SCAUSE_VIRTUAL_INSTRUCTION => {
                    let insn = exit.stval as u32;
                    // Handle guest `wfi` (`0x10500073`): advance `sepc += 4` and sleep briefly
                    // on `wake_wq` so peer IPI / PLIC IRQ wakes this vCPU immediately.
                    if insn == INSN_WFI {
                        inner.vcpu.arch.status.sepc = inner.vcpu.arch.status.sepc.wrapping_add(4);
                        if (inner.vcpu.supp.csrs.hvip & inner.vcpu.supp.csrs.vsie) == 0
                            && self.pending_irq_bits.load(Ordering::Acquire) == 0
                        {
                            drop(inner);
                            let _ = self.wake_wq.wait_until_or_timeout(
                                || {
                                    let irq = self.pending_irq_bits.load(Ordering::Acquire) != 0;
                                    let sig = current_task
                                        .as_posix_thread()
                                        .is_some_and(|t| t.has_pending());
                                    (irq || sig).then_some(())
                                },
                                &Duration::from_millis(2),
                            );
                            inner = self.inner.lock();
                        }
                        continue;
                    }
                    // Emulate Zkr `seed` (CSR 0x015): return OPST=ES16 (0b10 << 30) | 16-bit entropy.
                    if (insn & 0x7f) == 0x73 && ((insn >> 20) & 0xfff) == CSR_SEED {
                        let rd = ((insn >> 7) & 0x1f) as usize;
                        if rd != 0 {
                            let c =
                                SEED_COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
                            let mut x = read_time().wrapping_add(c);
                            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                            let ent16 = ((x ^ (x >> 31)) & 0xffff) as usize;
                            write_gpr(&mut inner.vcpu.arch.regs, rd, (0b10usize << 30) | ent16);
                        }
                        inner.vcpu.arch.status.sepc = inner.vcpu.arch.status.sepc.wrapping_add(4);
                        continue;
                    }
                    // Emulate `stimecmp` (CSR 0x14d) for hosts without hardware Sstc (e.g. EIC7700).
                    if (insn & 0x7f) == 0x73 && ((insn >> 20) & 0xfff) == CSR_STIMECMP {
                        let funct3 = (insn >> 12) & 0x7;
                        let rd = ((insn >> 7) & 0x1f) as usize;
                        let rs1 = ((insn >> 15) & 0x1f) as usize;
                        let old = inner.vcpu.vstimecmp;
                        let src = read_gpr(&inner.vcpu.arch.regs, rs1) as u64;
                        let new_val = match funct3 {
                            1 => Some(src),                        // CSRRW
                            2 => (rs1 != 0).then_some(old | src),  // CSRRS
                            3 => (rs1 != 0).then_some(old & !src), // CSRRC
                            _ => None,
                        };
                        if rd != 0 {
                            write_gpr(&mut inner.vcpu.arch.regs, rd, old as usize);
                        }
                        if let Some(cmp) = new_val {
                            inner.vcpu.vstimecmp = cmp;
                            inner.vcpu.supp.csrs.hvip &= !HVIP_VSTIP;
                            let now = read_time().wrapping_add(inner.vcpu.htimedelta);
                            if cmp <= now {
                                inner.vcpu.supp.csrs.hvip |= HVIP_VSTIP;
                                inner.timer_deadline = None;
                            } else {
                                inner.timer_deadline = Some(cmp);
                            }
                        }
                        inner.vcpu.arch.status.sepc = inner.vcpu.arch.status.sepc.wrapping_add(4);
                        continue;
                    }
                    warn!(
                        "kvm: vcpu {} unhandled insn trap scause={:#x} sepc={:#x} stval={:#x}",
                        self.vcpu_id, exit.scause, inner.vcpu.arch.status.sepc, exit.stval
                    );
                    self.write_run_header(KVM_EXIT_UNKNOWN)?;
                    return Ok(0);
                }
                _ => {
                    let gpa_probe = mmio::translate_gva_to_gpa(
                        &self.vm.gstage,
                        inner.vcpu.supp.csrs.vsatp,
                        exit.stval,
                    );
                    warn!(
                        "kvm: vcpu {} unhandled exit scause={:#x} sepc={:#x} stval={:#x} htval={:#x} htinst={:#x} vsatp={:#x} hstatus={:#x} gpa_probe={:x?}",
                        self.vcpu_id,
                        exit.scause,
                        inner.vcpu.arch.status.sepc,
                        exit.stval,
                        exit.htval,
                        exit.htinst,
                        inner.vcpu.supp.csrs.vsatp,
                        inner.vcpu.arch.status.hstatus,
                        gpa_probe
                    );
                    self.write_run_header(KVM_EXIT_UNKNOWN)?;
                    return Ok(0);
                }
            }
        }
    }

    /// Mapping of safe-to-passthrough Linux `KVM_RISCV_ISA_EXT_*` IDs to OSTD [`IsaExtensions`].
    const ISA_EXT_MAP: &[(u64, IsaExtensions)] = &[
        (KVM_RISCV_ISA_EXT_A, IsaExtensions::A),
        (KVM_RISCV_ISA_EXT_C, IsaExtensions::C),
        (KVM_RISCV_ISA_EXT_D, IsaExtensions::D),
        (KVM_RISCV_ISA_EXT_F, IsaExtensions::F),
        (KVM_RISCV_ISA_EXT_I, IsaExtensions::I),
        (KVM_RISCV_ISA_EXT_M, IsaExtensions::M),
        (KVM_RISCV_ISA_EXT_SVPBMT, IsaExtensions::SVPBMT),
        (KVM_RISCV_ISA_EXT_SSTC, IsaExtensions::SSTC),
        (KVM_RISCV_ISA_EXT_SVINVAL, IsaExtensions::SVINVAL),
        (KVM_RISCV_ISA_EXT_ZIHINTPAUSE, IsaExtensions::ZIHINTPAUSE),
        (KVM_RISCV_ISA_EXT_ZICBOM, IsaExtensions::ZICBOM),
        (KVM_RISCV_ISA_EXT_ZICBOZ, IsaExtensions::ZICBOZ),
        (KVM_RISCV_ISA_EXT_ZBB, IsaExtensions::ZBB),
        (KVM_RISCV_ISA_EXT_SVNAPOT, IsaExtensions::SVNAPOT),
        (KVM_RISCV_ISA_EXT_ZBA, IsaExtensions::ZBA),
        (KVM_RISCV_ISA_EXT_ZBS, IsaExtensions::ZBS),
        (KVM_RISCV_ISA_EXT_ZICNTR, IsaExtensions::ZICNTR),
        (KVM_RISCV_ISA_EXT_ZICSR, IsaExtensions::ZICSR),
        (KVM_RISCV_ISA_EXT_ZIFENCEI, IsaExtensions::ZIFENCEI),
        (KVM_RISCV_ISA_EXT_ZIHPM, IsaExtensions::ZIHPM),
        (KVM_RISCV_ISA_EXT_ZICOND, IsaExtensions::ZICOND),
        (KVM_RISCV_ISA_EXT_ZBC, IsaExtensions::ZBC),
        (KVM_RISCV_ISA_EXT_ZBKB, IsaExtensions::ZBKB),
        (KVM_RISCV_ISA_EXT_ZBKC, IsaExtensions::ZBKC),
        (KVM_RISCV_ISA_EXT_ZBKX, IsaExtensions::ZBKX),
        (KVM_RISCV_ISA_EXT_ZKND, IsaExtensions::ZKND),
        (KVM_RISCV_ISA_EXT_ZKNE, IsaExtensions::ZKNE),
        (KVM_RISCV_ISA_EXT_ZKNH, IsaExtensions::ZKNH),
        (KVM_RISCV_ISA_EXT_ZKR, IsaExtensions::ZKR),
        (KVM_RISCV_ISA_EXT_ZKSED, IsaExtensions::ZKSED),
        (KVM_RISCV_ISA_EXT_ZKSH, IsaExtensions::ZKSH),
        (KVM_RISCV_ISA_EXT_ZKT, IsaExtensions::ZKT),
        (KVM_RISCV_ISA_EXT_ZFH, IsaExtensions::ZFH),
        (KVM_RISCV_ISA_EXT_ZFHMIN, IsaExtensions::ZFHMIN),
        (KVM_RISCV_ISA_EXT_ZIHINTNTL, IsaExtensions::ZIHINTNTL),
        (KVM_RISCV_ISA_EXT_ZFA, IsaExtensions::ZFA),
        (KVM_RISCV_ISA_EXT_ZTSO, IsaExtensions::ZTSO),
        (KVM_RISCV_ISA_EXT_ZACAS, IsaExtensions::ZACAS),
        (KVM_RISCV_ISA_EXT_ZIMOP, IsaExtensions::ZIMOP),
        (KVM_RISCV_ISA_EXT_ZCA, IsaExtensions::ZCA),
        (KVM_RISCV_ISA_EXT_ZCB, IsaExtensions::ZCB),
        (KVM_RISCV_ISA_EXT_ZCD, IsaExtensions::ZCD),
        (KVM_RISCV_ISA_EXT_ZCF, IsaExtensions::ZCF),
        (KVM_RISCV_ISA_EXT_ZCMOP, IsaExtensions::ZCMOP),
        (KVM_RISCV_ISA_EXT_ZAWRS, IsaExtensions::ZAWRS),
    ];

    /// Bitmask of `KVM_RISCV_ISA_EXT_*` IDs supported by this host for guest passthrough.
    fn host_isa_ext_mask() -> u64 {
        let mut mask = (1u64 << KVM_RISCV_ISA_EXT_I)
            | (1u64 << KVM_RISCV_ISA_EXT_ZICSR)
            | (1u64 << KVM_RISCV_ISA_EXT_ZIFENCEI);
        for &(id, ext) in Self::ISA_EXT_MAP {
            if id < 64 && has_extensions(ext) {
                mask |= 1u64 << id;
            }
        }
        mask
    }

    /// Bitmask of `KVM_RISCV_SBI_EXT_*` IDs implemented in-kernel.
    const SBI_EXT_MASK: u64 = (1u64 << KVM_RISCV_SBI_EXT_V01)
        | (1u64 << KVM_RISCV_SBI_EXT_TIME)
        | (1u64 << KVM_RISCV_SBI_EXT_IPI)
        | (1u64 << KVM_RISCV_SBI_EXT_RFENCE)
        | (1u64 << KVM_RISCV_SBI_EXT_SRST)
        | (1u64 << KVM_RISCV_SBI_EXT_HSM);

    /// Synchronizes `vcpu.supp.cfg.henvcfg` from `inner.isa_ext_enabled`.
    fn sync_henvcfg(inner: &mut KvmVcpuInner) {
        let mut henvcfg = 0usize;
        let en = inner.isa_ext_enabled;
        if (en & (1u64 << KVM_RISCV_ISA_EXT_SSTC)) != 0 {
            henvcfg |= 1usize << 63; // STCE
        }
        if (en & (1u64 << KVM_RISCV_ISA_EXT_SVPBMT)) != 0 {
            henvcfg |= 1usize << 62; // PBMTE
        }
        if (en & (1u64 << KVM_RISCV_ISA_EXT_ZICBOM)) != 0 {
            henvcfg |= (0x3usize << 4) | (1usize << 6); // CBIE | CBCFE
        }
        if (en & (1u64 << KVM_RISCV_ISA_EXT_ZICBOZ)) != 0 {
            henvcfg |= 1usize << 7; // CBZE
        }
        inner.vcpu.supp.cfg.henvcfg = henvcfg;
    }

    fn guest_isa_bitmap(isa_ext_enabled: u64) -> u64 {
        let mut isa = 0u64;
        for (bit, ext_id) in [
            (0, KVM_RISCV_ISA_EXT_A),
            (2, KVM_RISCV_ISA_EXT_C),
            (3, KVM_RISCV_ISA_EXT_D),
            (5, KVM_RISCV_ISA_EXT_F),
            (8, KVM_RISCV_ISA_EXT_I),
            (12, KVM_RISCV_ISA_EXT_M),
        ] {
            if (isa_ext_enabled & (1u64 << ext_id)) != 0 {
                isa |= 1u64 << bit;
            }
        }
        // Always include I (bit 8), S (bit 18, Supervisor/MMU), and U (bit 20, User).
        isa | (1u64 << 8) | (1u64 << 18) | (1u64 << 20)
    }

    fn get_one_reg(&self, reg_id: u64) -> Result<u64> {
        let inner = self.inner.lock();
        let reg_type = reg_id & KVM_REG_RISCV_TYPE_MASK;
        let subtype = reg_id & KVM_REG_RISCV_SUBTYPE_MASK;
        let idx = reg_id & 0xffff;

        match reg_type {
            KVM_REG_RISCV_CONFIG => {
                let info = cpu_machine_info();
                match idx {
                    KVM_REG_RISCV_CONFIG_ISA => Ok(Self::guest_isa_bitmap(inner.isa_ext_enabled)),
                    KVM_REG_RISCV_CONFIG_ZICBOM_BLOCK_SIZE => {
                        if has_extensions(IsaExtensions::ZICBOM) {
                            Ok(64)
                        } else {
                            Ok(0)
                        }
                    }
                    KVM_REG_RISCV_CONFIG_MVENDORID => Ok(info.mvendorid),
                    KVM_REG_RISCV_CONFIG_MARCHID => Ok(info.marchid),
                    KVM_REG_RISCV_CONFIG_MIMPID => Ok(info.mimpid),
                    KVM_REG_RISCV_CONFIG_ZICBOZ_BLOCK_SIZE => Ok(info.zicboz_block_size as u64),
                    KVM_REG_RISCV_CONFIG_SATP_MODE => Ok(inner.satp_mode),
                    _ => Err(errno!(ENOENT, "unknown RISCV CONFIG reg")),
                }
            }
            KVM_REG_RISCV_CORE => match idx {
                KVM_REG_RISCV_CORE_PC => Ok(inner.vcpu.arch.status.sepc as u64),
                1..=31 => Ok(read_gpr(&inner.vcpu.arch.regs, idx as usize) as u64),
                KVM_REG_RISCV_CORE_MODE => {
                    Ok(u64::from((inner.vcpu.arch.status.sstatus & (1 << 8)) != 0))
                }
                _ => Err(errno!(ENOENT, "unknown RISCV CORE reg")),
            },
            KVM_REG_RISCV_CSR => {
                if subtype != KVM_REG_RISCV_CSR_GENERAL {
                    return Err(errno!(ENOENT, "unsupported RISCV CSR subtype"));
                }
                match idx {
                    KVM_REG_RISCV_CSR_SSTATUS => Ok(inner.vcpu.supp.csrs.vsstatus as u64),
                    KVM_REG_RISCV_CSR_SIE => Ok(inner.vcpu.supp.csrs.vsie as u64),
                    KVM_REG_RISCV_CSR_STVEC => Ok(inner.vcpu.supp.csrs.vstvec as u64),
                    KVM_REG_RISCV_CSR_SSCRATCH => Ok(inner.vcpu.supp.csrs.vsscratch as u64),
                    KVM_REG_RISCV_CSR_SEPC => Ok(inner.vcpu.supp.csrs.vsepc as u64),
                    KVM_REG_RISCV_CSR_SCAUSE => Ok(inner.vcpu.supp.csrs.vscause as u64),
                    KVM_REG_RISCV_CSR_STVAL => Ok(inner.vcpu.supp.csrs.vstval as u64),
                    KVM_REG_RISCV_CSR_SIP => Ok(inner.vcpu.supp.csrs.hvip as u64),
                    KVM_REG_RISCV_CSR_SATP => Ok(inner.vcpu.supp.csrs.vsatp as u64),
                    KVM_REG_RISCV_CSR_SCOUNTEREN => Ok(inner.vcpu.arch.status.scounteren as u64),
                    KVM_REG_RISCV_CSR_SENVCFG => Ok(inner.vcpu.arch.status.senvcfg as u64),
                    _ => Err(errno!(ENOENT, "unknown RISCV CSR reg")),
                }
            }
            KVM_REG_RISCV_TIMER => match idx {
                KVM_REG_RISCV_TIMER_FREQUENCY => Ok(ostd::arch::tsc_freq()),
                KVM_REG_RISCV_TIMER_TIME => Ok(read_time().wrapping_add(inner.vcpu.htimedelta)),
                KVM_REG_RISCV_TIMER_COMPARE => Ok(inner.vcpu.vstimecmp),
                KVM_REG_RISCV_TIMER_STATE => Ok(u64::from(inner.timer_deadline.is_some())),
                _ => Err(errno!(ENOENT, "unknown RISCV TIMER reg")),
            },
            KVM_REG_RISCV_FP_F | KVM_REG_RISCV_FP_D => match idx {
                0..=31 => Ok(inner.vcpu.fp_reg(idx as usize)),
                32 => Ok(inner.vcpu.fcsr() as u64),
                _ => Err(errno!(ENOENT, "unknown RISCV FP reg")),
            },
            KVM_REG_RISCV_ISA_EXT => match subtype {
                KVM_REG_RISCV_ISA_SINGLE => {
                    if idx >= KVM_RISCV_ISA_EXT_MAX {
                        return Err(errno!(ENOENT, "unknown RISCV ISA extension"));
                    }
                    let enabled = (inner.isa_ext_enabled & (1u64 << idx)) != 0;
                    Ok(u64::from(enabled))
                }
                KVM_REG_RISCV_ISA_MULTI_EN => {
                    if idx == 0 {
                        Ok(inner.isa_ext_enabled)
                    } else {
                        Ok(0)
                    }
                }
                KVM_REG_RISCV_ISA_MULTI_DIS => {
                    if idx == 0 {
                        let host_mask = Self::host_isa_ext_mask();
                        Ok(host_mask & !inner.isa_ext_enabled)
                    } else {
                        Ok(0)
                    }
                }
                _ => Err(errno!(ENOENT, "unsupported RISCV ISA_EXT subtype")),
            },
            KVM_REG_RISCV_SBI_EXT => match subtype {
                KVM_REG_RISCV_SBI_SINGLE => {
                    let avail = idx < 64 && (Self::SBI_EXT_MASK & (1u64 << idx)) != 0;
                    Ok(u64::from(avail))
                }
                KVM_REG_RISCV_SBI_MULTI_EN => {
                    if idx == 0 {
                        Ok(Self::SBI_EXT_MASK)
                    } else {
                        Ok(0)
                    }
                }
                KVM_REG_RISCV_SBI_MULTI_DIS => Ok(0),
                _ => Err(errno!(ENOENT, "unsupported RISCV SBI_EXT subtype")),
            },
            _ => Err(errno!(ENOENT, "unknown KVM_REG_RISCV register")),
        }
    }

    fn set_one_reg(&self, reg_id: u64, val: u64) -> Result<()> {
        let mut inner = self.inner.lock();
        let reg_type = reg_id & KVM_REG_RISCV_TYPE_MASK;
        let subtype = reg_id & KVM_REG_RISCV_SUBTYPE_MASK;
        let idx = reg_id & 0xffff;

        match reg_type {
            KVM_REG_RISCV_CONFIG => match idx {
                KVM_REG_RISCV_CONFIG_ISA
                | KVM_REG_RISCV_CONFIG_ZICBOM_BLOCK_SIZE
                | KVM_REG_RISCV_CONFIG_MVENDORID
                | KVM_REG_RISCV_CONFIG_MARCHID
                | KVM_REG_RISCV_CONFIG_MIMPID
                | KVM_REG_RISCV_CONFIG_ZICBOZ_BLOCK_SIZE => Ok(()),
                KVM_REG_RISCV_CONFIG_SATP_MODE => {
                    inner.satp_mode = val;
                    Ok(())
                }
                _ => Err(errno!(ENOENT, "unknown RISCV CONFIG reg")),
            },
            KVM_REG_RISCV_CORE => match idx {
                KVM_REG_RISCV_CORE_PC => {
                    inner.vcpu.arch.status.sepc = val as usize;
                    Ok(())
                }
                1..=31 => {
                    write_gpr(&mut inner.vcpu.arch.regs, idx as usize, val as usize);
                    Ok(())
                }
                KVM_REG_RISCV_CORE_MODE => {
                    if val != 0 {
                        inner.vcpu.arch.status.sstatus |= 1 << 8; // SPP = VS
                    } else {
                        inner.vcpu.arch.status.sstatus &= !(1 << 8); // SPP = VU
                    }
                    Ok(())
                }
                _ => Err(errno!(ENOENT, "unknown RISCV CORE reg")),
            },
            KVM_REG_RISCV_CSR => {
                if subtype != KVM_REG_RISCV_CSR_GENERAL {
                    return Err(errno!(ENOENT, "unsupported RISCV CSR subtype"));
                }
                match idx {
                    KVM_REG_RISCV_CSR_SSTATUS => inner.vcpu.supp.csrs.vsstatus = val as usize,
                    KVM_REG_RISCV_CSR_SIE => inner.vcpu.supp.csrs.vsie = val as usize,
                    KVM_REG_RISCV_CSR_STVEC => inner.vcpu.supp.csrs.vstvec = val as usize,
                    KVM_REG_RISCV_CSR_SSCRATCH => inner.vcpu.supp.csrs.vsscratch = val as usize,
                    KVM_REG_RISCV_CSR_SEPC => inner.vcpu.supp.csrs.vsepc = val as usize,
                    KVM_REG_RISCV_CSR_SCAUSE => inner.vcpu.supp.csrs.vscause = val as usize,
                    KVM_REG_RISCV_CSR_STVAL => inner.vcpu.supp.csrs.vstval = val as usize,
                    KVM_REG_RISCV_CSR_SIP => inner.vcpu.supp.csrs.hvip = val as usize,
                    KVM_REG_RISCV_CSR_SATP => inner.vcpu.supp.csrs.vsatp = val as usize,
                    KVM_REG_RISCV_CSR_SCOUNTEREN => {
                        inner.vcpu.arch.status.scounteren = val as usize;
                    }
                    KVM_REG_RISCV_CSR_SENVCFG => inner.vcpu.arch.status.senvcfg = val as usize,
                    _ => return Err(errno!(ENOENT, "unknown RISCV CSR reg")),
                }
                Ok(())
            }
            KVM_REG_RISCV_TIMER => match idx {
                KVM_REG_RISCV_TIMER_FREQUENCY => Ok(()),
                KVM_REG_RISCV_TIMER_TIME => {
                    inner.vcpu.htimedelta = val.wrapping_sub(read_time());
                    Ok(())
                }
                KVM_REG_RISCV_TIMER_COMPARE => {
                    inner.vcpu.vstimecmp = val;
                    Ok(())
                }
                KVM_REG_RISCV_TIMER_STATE => {
                    if val != 0 {
                        inner.timer_deadline = Some(inner.vcpu.vstimecmp);
                    } else {
                        inner.timer_deadline = None;
                    }
                    Ok(())
                }
                _ => Err(errno!(ENOENT, "unknown RISCV TIMER reg")),
            },
            KVM_REG_RISCV_FP_F | KVM_REG_RISCV_FP_D => match idx {
                0..=31 => {
                    inner.vcpu.set_fp_reg(idx as usize, val);
                    Ok(())
                }
                32 => {
                    inner.vcpu.set_fcsr(val as u32);
                    Ok(())
                }
                _ => Err(errno!(ENOENT, "unknown RISCV FP reg")),
            },
            KVM_REG_RISCV_ISA_EXT => {
                let host_mask = Self::host_isa_ext_mask();
                match subtype {
                    KVM_REG_RISCV_ISA_SINGLE => {
                        if idx >= KVM_RISCV_ISA_EXT_MAX {
                            return Err(errno!(ENOENT, "unknown RISCV ISA extension"));
                        }
                        let bit = 1u64 << idx;
                        if val != 0 {
                            if (host_mask & bit) == 0 {
                                return Err(errno!(
                                    ENOENT,
                                    "RISCV ISA extension not supported by host"
                                ));
                            }
                            inner.isa_ext_enabled |= bit;
                        } else {
                            inner.isa_ext_enabled &= !bit;
                        }
                        Self::sync_henvcfg(&mut inner);
                        Ok(())
                    }
                    KVM_REG_RISCV_ISA_MULTI_EN => {
                        if idx == 0 {
                            inner.isa_ext_enabled |= val & host_mask;
                            Self::sync_henvcfg(&mut inner);
                        }
                        Ok(())
                    }
                    KVM_REG_RISCV_ISA_MULTI_DIS => {
                        if idx == 0 {
                            inner.isa_ext_enabled &= !val;
                            Self::sync_henvcfg(&mut inner);
                        }
                        Ok(())
                    }
                    _ => Err(errno!(ENOENT, "unsupported RISCV ISA_EXT subtype")),
                }
            }
            KVM_REG_RISCV_SBI_EXT => Ok(()),
            _ => Err(errno!(ENOENT, "unknown KVM_REG_RISCV register")),
        }
    }

    fn build_reg_list() -> Vec<u64> {
        let mut regs = Vec::new();
        let base = KVM_REG_RISCV | KVM_REG_SIZE_U64;
        for idx in 0..=6 {
            regs.push(base | KVM_REG_RISCV_CONFIG | idx);
        }
        for idx in 0..=32 {
            regs.push(base | KVM_REG_RISCV_CORE | idx);
        }
        for idx in 0..=10 {
            regs.push(base | KVM_REG_RISCV_CSR | KVM_REG_RISCV_CSR_GENERAL | idx);
        }
        for idx in 0..=3 {
            regs.push(base | KVM_REG_RISCV_TIMER | idx);
        }
        if has_extensions(IsaExtensions::D) {
            for idx in 0..=31 {
                regs.push(base | KVM_REG_RISCV_FP_D | idx);
            }
            regs.push(KVM_REG_RISCV | 0x0020_0000_0000_0000 | KVM_REG_RISCV_FP_D | 32);
        } else if has_extensions(IsaExtensions::F) {
            for idx in 0..=32 {
                regs.push(KVM_REG_RISCV | 0x0020_0000_0000_0000 | KVM_REG_RISCV_FP_F | idx);
            }
        }
        let host_mask = Self::host_isa_ext_mask();
        for idx in 0..KVM_RISCV_ISA_EXT_MAX {
            if (host_mask & (1u64 << idx)) != 0 {
                regs.push(base | KVM_REG_RISCV_ISA_EXT | KVM_REG_RISCV_ISA_SINGLE | idx);
            }
        }
        for idx in [
            KVM_RISCV_SBI_EXT_V01,
            KVM_RISCV_SBI_EXT_TIME,
            KVM_RISCV_SBI_EXT_IPI,
            KVM_RISCV_SBI_EXT_RFENCE,
            KVM_RISCV_SBI_EXT_SRST,
            KVM_RISCV_SBI_EXT_HSM,
        ] {
            regs.push(base | KVM_REG_RISCV_SBI_EXT | KVM_REG_RISCV_SBI_SINGLE | idx);
        }
        regs
    }
}

impl Pollable for KvmVcpuFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileLike for KvmVcpuFile {
    fn read(&self, _writer: &mut VmWriter) -> Result<usize> {
        Err(errno!(EINVAL, "kvm-vcpu fd does not support read"))
    }

    fn write(&self, _reader: &mut VmReader) -> Result<usize> {
        Err(errno!(EINVAL, "kvm-vcpu fd does not support write"))
    }

    fn mappable(&self, request: FileMmapRequest) -> Result<MappableObject<'_>> {
        if request.offset() != 0 || request.size() > PAGE_SIZE {
            return Err(errno!(EINVAL, "invalid kvm_run mmap offset or size"));
        }
        Ok(MappableObject::Vmo(self.run_vmo.clone_handle()))
    }

    fn ioctl(&self, raw_ioctl: RawIoctl) -> Result<i32> {
        match raw_ioctl.cmd() {
            KVM_RUN => self.run_vcpu(),
            KVM_GET_ONE_REG => {
                let req: KvmOneReg = current_userspace!().read_val(raw_ioctl.arg())?;
                let val = self.get_one_reg(req.id)?;
                if (req.id & KVM_REG_SIZE_MASK) == 0x0020_0000_0000_0000 {
                    current_userspace!().write_val(req.addr as usize, &(val as u32))?;
                } else {
                    current_userspace!().write_val(req.addr as usize, &val)?;
                }
                Ok(0)
            }
            KVM_SET_ONE_REG => {
                let req: KvmOneReg = current_userspace!().read_val(raw_ioctl.arg())?;
                let val = if (req.id & KVM_REG_SIZE_MASK) == 0x0020_0000_0000_0000 {
                    let v: u32 = current_userspace!().read_val(req.addr as usize)?;
                    v as u64
                } else {
                    current_userspace!().read_val(req.addr as usize)?
                };
                self.set_one_reg(req.id, val)?;
                Ok(0)
            }
            KVM_GET_REG_LIST => {
                let user_ptr = raw_ioctl.arg();
                let n: u64 = current_userspace!().read_val(user_ptr)?;
                let regs = Self::build_reg_list();
                current_userspace!().write_val(user_ptr, &(regs.len() as u64))?;
                if (n as usize) < regs.len() {
                    return Err(errno!(E2BIG, "kvm_reg_list buffer too small"));
                }
                for (i, reg) in regs.iter().enumerate() {
                    current_userspace!().write_val(user_ptr + 8 + i * 8, reg)?;
                }
                Ok(0)
            }
            KVM_INTERRUPT => {
                let req: KvmInterrupt = current_userspace!().read_val(raw_ioctl.arg())?;
                match req.irq {
                    KVM_INTERRUPT_SET => self.set_pending_irq_bit(HVIP_VSEIP),
                    KVM_INTERRUPT_UNSET => self.clear_pending_irq_bit(HVIP_VSEIP),
                    _ => return Err(errno!(EINVAL, "invalid RISC-V KVM_INTERRUPT value")),
                }
                Ok(0)
            }
            KVM_SET_SIGNAL_MASK => Ok(0),
            KVM_GET_MP_STATE => {
                let st = KvmMpState {
                    mp_state: self.mp_state.load(Ordering::Acquire),
                };
                current_userspace!().write_val(raw_ioctl.arg(), &st)?;
                Ok(0)
            }
            KVM_SET_MP_STATE => {
                let st: KvmMpState = current_userspace!().read_val(raw_ioctl.arg())?;
                self.mp_state.store(st.mp_state, Ordering::Release);
                if st.mp_state == KVM_MP_STATE_RUNNABLE {
                    self.kick();
                }
                Ok(0)
            }
            _ => Err(errno!(ENOTTY, "unsupported kvm-vcpu ioctl")),
        }
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _fd_flags: FdFlags) -> Box<dyn Display> {
        struct FdInfo;
        impl Display for FdInfo {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                writeln!(f, "pos:\t0")
            }
        }
        Box::new(FdInfo)
    }
}

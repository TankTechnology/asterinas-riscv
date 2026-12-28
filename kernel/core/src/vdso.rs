// SPDX-License-Identifier: MPL-2.0

//! Virtual Dynamic Shared Object (vDSO).
//!
//! vDSO enables user space applications to execute routines that access kernel space data without
//! the need for user mode and kernel mode switching. This is particularly useful for frequently
//! invoked, read-only operations such as obtaining the current time, which can be efficiently and
//! securely handled within the user space.
//!
//! This module manages the vDSO mechanism through the [`Vdso`] structure, which contains a
//! [`VdsoData`] instance with necessary time-related information, and a Virtual Memory Object
//! ([`VmoHandle`]) that encapsulates both the data and the vDSO routines. The VMO is intended to be
//! mapped into the address space of every user space process for efficient access.

use alloc::sync::Arc;
use core::time::Duration;

use aster_time::{Instant, read_monotonic_time};
use aster_util::coeff::Coeff;
use ostd::{
    const_assert,
    mm::{PAGE_SIZE, UFrame, VmIo, VmIoOnce, VmReader},
    sync::{LocalIrqDisabled, SpinLock},
};
use ostd_pod::IntoBytes;
use spin::Once;

use crate::{
    syscall::ClockId,
    time::namespace::TimeNamespace,
    vm::{
        page_cache::{VmoHandle, VmoMapMode, VmoOptions},
        perms::VmPerms,
        vmar::{Vmar, VmarMapOffset},
    },
};

const VDSO_BASES: usize = ClockId::CLOCK_TAI as usize + 1;
const DEFAULT_CLOCK_MODE: VdsoClockMode = VdsoClockMode::Tsc;

static VDSO: Once<Arc<Vdso>> = Once::new();

#[derive(Clone, Copy, Debug)]
#[repr(i32)]
enum VdsoClockMode {
    None = 0,
    Tsc = 1,
    Timens = i32::MAX,
}

/// An instant used in [`VdsoData`]
///
/// This contains information that describes the current time with respect to a certain clock (see
/// [`ClockId`]).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct VdsoInstant {
    /// Seconds.
    secs: u64,
    /// Nanoseconds (for [`CLOCK_REALTIME_COARSE`] and [`CLOCK_MONOTONIC_COARSE`]) or shifted
    /// nanoseconds (for other high-resolution clocks).
    ///
    /// [`CLOCK_REALTIME_COARSE`]: ClockId::CLOCK_REALTIME_COARSE
    /// [`CLOCK_MONOTONIC_COARSE`]: ClockId::CLOCK_MONOTONIC_COARSE
    nanos_info: u64,
}

impl VdsoInstant {
    const fn zero() -> Self {
        Self {
            secs: 0,
            nanos_info: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
struct ArchVdsoData {}

/// Plain-old-data vDSO data that will be mapped to userspace.
///
/// Since we currently use the vDSO shared library directly from Linux, the layout of this
/// structure must match what is specified in the Linux library.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.2.10/source/include/vdso/datapage.h#L90>.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct VdsoData {
    seq: u32,

    clock_mode: i32,
    last_cycles: u64,
    mask: u64,
    mult: u32,
    shift: u32,
    basetime: [VdsoInstant; VDSO_BASES],

    tz_minuteswest: i32,
    tz_dsttime: i32,
    hrtimer_res: u32,
    __unused: u32,

    arch_data: ArchVdsoData,
}

const HIGH_RES_CLOCK_IDS: [ClockId; 5] = [
    ClockId::CLOCK_TAI,
    ClockId::CLOCK_REALTIME,
    ClockId::CLOCK_MONOTONIC,
    ClockId::CLOCK_MONOTONIC_RAW,
    ClockId::CLOCK_BOOTTIME,
];

const COARSE_RES_CLOCK_IDS: [ClockId; 2] = [
    ClockId::CLOCK_REALTIME_COARSE,
    ClockId::CLOCK_MONOTONIC_COARSE,
];

impl VdsoData {
    const fn empty() -> Self {
        VdsoData {
            seq: 0,
            clock_mode: VdsoClockMode::None as i32,
            last_cycles: 0,
            mask: u64::MAX,
            mult: 0,
            shift: 0,
            basetime: [VdsoInstant::zero(); VDSO_BASES],
            tz_minuteswest: 0,
            tz_dsttime: 0,
            hrtimer_res: 0,
            __unused: 0,
            arch_data: ArchVdsoData {},
        }
    }

    /// Initializes vDSO data based on the default clock source.
    fn init(&mut self) {
        let clocksource = aster_time::default_clocksource();
        let coeff = clocksource.coeff();
        self.set_clock_mode(DEFAULT_CLOCK_MODE);
        self.set_coeff(coeff);

        let (last_instant, last_cycles) = clocksource.last_record();
        self.update_high_res_instant(last_instant, last_cycles);
        self.update_coarse_res_instant(last_instant);
    }

    fn set_clock_mode(&mut self, mode: VdsoClockMode) {
        self.clock_mode = mode as i32;
    }

    fn set_coeff(&mut self, coeff: &Coeff) {
        self.mult = coeff.mult();
        self.shift = coeff.shift();
    }

    fn update_clock_instant(&mut self, clockid: usize, secs: u64, nanos_info: u64) {
        self.basetime[clockid].secs = secs;
        self.basetime[clockid].nanos_info = nanos_info;
    }

    fn update_high_res_instant(&mut self, instant: Instant, instant_cycles: u64) {
        self.last_cycles = instant_cycles;
        let realtime = Self::realtime_duration(instant);
        for clock_id in HIGH_RES_CLOCK_IDS {
            let (secs, nanos) = match clock_id {
                ClockId::CLOCK_REALTIME => (realtime.as_secs(), realtime.subsec_nanos() as u64),
                ClockId::CLOCK_TAI => (
                    realtime.as_secs() + u64::from(crate::time::clocks::tai_offset_seconds()),
                    realtime.subsec_nanos() as u64,
                ),
                _ => (instant.secs(), instant.nanos() as u64),
            };

            self.update_clock_instant(clock_id as usize, secs, nanos << (self.shift as u64));
        }
    }

    fn update_coarse_res_instant(&mut self, instant: Instant) {
        let real_time = Self::realtime_duration(instant);
        let mono_time = Duration::new(instant.secs(), instant.nanos());
        self.update_coarse_res_durations(real_time, mono_time);
    }

    fn update_coarse_res_durations(&mut self, real_time: Duration, mono_time: Duration) {
        self.update_clock_instant(
            ClockId::CLOCK_REALTIME_COARSE as usize,
            real_time.as_secs(),
            real_time.subsec_nanos() as u64,
        );
        self.update_clock_instant(
            ClockId::CLOCK_MONOTONIC_COARSE as usize,
            mono_time.as_secs(),
            mono_time.subsec_nanos() as u64,
        );
    }

    fn realtime_duration(instant: Instant) -> Duration {
        #[cfg(not(ktest))]
        let start_offset = aster_time::read_start_time().since_epoch();
        #[cfg(ktest)]
        let start_offset = test::TEST_START_OFFSET;

        crate::time::clocks::apply_wall_clock_adjust(
            start_offset + Duration::new(instant.secs(), instant.nanos()),
        )
    }
}

/// Immediately refreshes the vDSO data page after `clock_settime` or `adjtimex`.
pub(crate) fn on_wall_clock_change() {
    let Some(vdso) = VDSO.get() else {
        return;
    };
    let (instant, instant_cycles) = {
        let _irq_guard = ostd::irq::disable_local();
        (Instant::from(read_monotonic_time()), ostd::arch::read_tsc())
    };
    vdso.update_high_res_instant(instant, instant_cycles);
    vdso.update_coarse_res_durations(
        VdsoData::realtime_duration(instant),
        Duration::new(instant.secs(), instant.nanos()),
    );
}

macro_rules! vdso_data_field_offset {
    ($field:ident) => {
        VDSO_VMO_LAYOUT.data_offset + core::mem::offset_of!(VdsoData, $field)
    };
}

/// The vDSO singleton.
///
/// See [the module-level documentations](self) for more about the vDSO mechanism.
struct Vdso {
    /// A `VdsoData` instance.
    data: SpinLock<VdsoData, LocalIrqDisabled>,
    /// A VMO that contains the entire vDSO, including the library text and the vDSO data.
    vmo: VmoHandle,
    /// A frame that contains the vDSO data. This frame is contained in and will not be removed
    /// from the vDSO VMO.
    ///
    /// Note: This frame should only be updated while holding the spin lock on [`Self::data`].
    data_frame: UFrame,
}

/// The binary of a prebuilt Linux vDSO library.
///
/// These binaries can be found in [this repo](https://github.com/asterinas/linux_vdso).
/// The development environment should download these binaries before compiling the kernel.
/// and provide the path of the local copy of the repo by setting the `VDSO_LIBRARY_DIR` env var.
//
// TODO: Remove this dependency of a Linux's prebuilt vDSO library.
// Asterinas can implement vDSO library independently.
// As long as our vDSO provides the same symbols as Linux does,
// the libc will work just fine.
#[cfg(target_arch = "x86_64")]
const PREBUILT_VDSO_LIB: &[u8] =
    include_bytes!(concat!(env!("VDSO_LIBRARY_DIR"), "/vdso_x86_64.so"));
#[cfg(target_arch = "riscv64")]
const PREBUILT_VDSO_LIB: &[u8] =
    include_bytes!(concat!(env!("VDSO_LIBRARY_DIR"), "/vdso_riscv64.so"));
#[cfg(target_arch = "aarch64")]
const PREBUILT_VDSO_LIB: &[u8] =
    include_bytes!(concat!(env!("VDSO_LIBRARY_DIR"), "/vdso_aarch64.so"));

/// The offset from the vDSO base to the `__vdso_rt_sigreturn` function.
///
/// This constant is specific to the prebuilt vDSO library and can be obtained from
/// `readelf -s vdso_riscv64.so | grep '__vdso_rt_sigreturn'` for RISC-V and
/// `readelf -s vdso_aarch64.so | grep '__kernel_rt_sigreturn'` for ARM.
#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
pub(crate) const __VDSO_RT_SIGRETURN_OFFSET: usize = cfg_select! {
    target_arch = "riscv64" => 0x5b0,
    target_arch = "aarch64" => 0x538,
};

impl Vdso {
    /// Constructs a new `Vdso`, including an initialized `VdsoData` and a VMO of the vDSO.
    fn new() -> Self {
        let mut vdso_data = VdsoData::empty();
        vdso_data.init();

        let (vdso_vmo, data_frame) = {
            let vmo_options = VmoOptions::new(VDSO_VMO_LAYOUT.size);
            let vdso_vmo = vmo_options.alloc().unwrap();
            // Write vDSO data to vDSO VMO.
            let mut reader = VmReader::from(vdso_data.as_bytes()).to_fallible();
            vdso_vmo
                .write(VDSO_VMO_LAYOUT.data_offset, &mut reader)
                .unwrap();

            // Write vDSO library to vDSO VMO.
            let mut reader = VmReader::from(
                &PREBUILT_VDSO_LIB[..VDSO_VMO_LAYOUT
                    .text_segment_size
                    .min(PREBUILT_VDSO_LIB.len())],
            )
            .to_fallible();
            vdso_vmo
                .write(VDSO_VMO_LAYOUT.text_segment_offset, &mut reader)
                .unwrap();

            let (data_frame, _) = vdso_vmo
                .try_commit_page(0, VmoMapMode::SharedWrite)
                .unwrap();
            (vdso_vmo, data_frame)
        };

        Self {
            data: SpinLock::new(vdso_data),
            vmo: vdso_vmo,
            data_frame: data_frame.into(),
        }
    }

    fn update_high_res_instant(&self, instant: Instant, instant_cycles: u64) {
        let mut data = self.data.lock();

        data.update_high_res_instant(instant, instant_cycles);

        // Update begins.
        self.begin_update_data_frame(&mut data);

        self.data_frame
            .write_val(vdso_data_field_offset!(last_cycles), &instant_cycles)
            .unwrap();
        for clock_id in HIGH_RES_CLOCK_IDS {
            self.update_data_frame_instant(clock_id, &mut data);
        }

        // Update finishes.
        self.finish_update_data_frame(&mut data);
    }

    fn update_coarse_res_durations(&self, real_time: Duration, mono_time: Duration) {
        let mut data = self.data.lock();

        data.update_coarse_res_durations(real_time, mono_time);

        // Update begins.
        self.begin_update_data_frame(&mut data);

        for clock_id in COARSE_RES_CLOCK_IDS {
            self.update_data_frame_instant(clock_id, &mut data);
        }

        // Update finishes.
        self.finish_update_data_frame(&mut data);
    }

    fn begin_update_data_frame(&self, data: &mut VdsoData) {
        debug_assert!(data.seq.is_multiple_of(2));

        data.seq = data.seq.wrapping_add(1);
        self.data_frame
            .write_once(vdso_data_field_offset!(seq), &data.seq)
            .unwrap();
    }

    /// Updates the requisite fields of the vDSO data in the frame.
    fn update_data_frame_instant(&self, clockid: ClockId, data: &mut VdsoData) {
        let clock_index = clockid as usize;

        let secs_offset =
            vdso_data_field_offset!(basetime) + clock_index * size_of::<VdsoInstant>();
        let nanos_info_offset = vdso_data_field_offset!(basetime)
            + core::mem::offset_of!(VdsoInstant, nanos_info)
            + clock_index * size_of::<VdsoInstant>();
        self.data_frame
            .write_val(secs_offset, &data.basetime[clock_index].secs)
            .unwrap();
        self.data_frame
            .write_val(nanos_info_offset, &data.basetime[clock_index].nanos_info)
            .unwrap();
    }

    fn finish_update_data_frame(&self, data: &mut VdsoData) {
        debug_assert!(!data.seq.is_multiple_of(2));

        data.seq = data.seq.wrapping_add(1);
        // FIXME: To synchronize with the vDSO library, this needs to be an atomic write with the
        // Release memory order.
        self.data_frame
            .write_once(vdso_data_field_offset!(seq), &data.seq)
            .unwrap();
    }
}

/// Updates instants with respect to high-resolution clocks in vDSO data.
fn update_vdso_high_res_instant(instant: Instant, instant_cycles: u64) {
    VDSO.get()
        .unwrap()
        .update_high_res_instant(instant, instant_cycles);
}

/// Updates coarse-resolution clocks in vDSO data on each timer tick.
pub(crate) fn on_coarse_clock_tick(real_time: Duration, mono_time: Duration) {
    if let Some(vdso) = VDSO.get() {
        vdso.update_coarse_res_durations(real_time, mono_time);
    }
}

/// Reads the coarse realtime and monotonic instants stored for vDSO userspace.
///
/// Syscall coarse clocks read these same fields so mixing syscall and vDSO reads
/// never observes one copy one tick behind the other.
pub(crate) fn coarse_times() -> Option<(Duration, Duration)> {
    let vdso = VDSO.get()?;
    let data = vdso.data.lock();
    let real = data.basetime[ClockId::CLOCK_REALTIME_COARSE as usize];
    let mono = data.basetime[ClockId::CLOCK_MONOTONIC_COARSE as usize];
    Some((
        Duration::new(real.secs, real.nanos_info as u32),
        Duration::new(mono.secs, mono.nanos_info as u32),
    ))
}

/// Initializes the vDSO singleton.
/// The Linux vDSO interprets an odd sequence and VDSO_CLOCKMODE_TIMENS
/// as immutable offsets, with the live host data one page before the text.
/// The initial namespace keeps the original mapping and update path.
fn time_namespace_page(
    ns: &Arc<TimeNamespace>,
    host: &VmoHandle,
) -> crate::prelude::Result<VmoHandle> {
    if Arc::ptr_eq(ns, TimeNamespace::initial()) {
        return Ok(host.clone_handle());
    }
    if let Some(vmo) = ns.vvar.get() {
        return Ok(vmo.clone_handle());
    }
    let offsets = ns.offsets();
    let mut data = VdsoData::empty();
    data.seq = 1;
    data.clock_mode = VdsoClockMode::Timens as i32;
    for clock in [
        ClockId::CLOCK_MONOTONIC,
        ClockId::CLOCK_MONOTONIC_COARSE,
        ClockId::CLOCK_BOOTTIME,
    ] {
        let (s, n) = offsets.parts(clock);
        data.basetime[clock as usize] = VdsoInstant {
            secs: s as u64,
            nanos_info: u64::from(n),
        };
    }
    // The separate raw-clock slot remains zero, so the vDSO delegates it
    // to the system call just as it does on the host.
    let vmo = VmoOptions::new(PAGE_SIZE).alloc()?;
    vmo.write(
        VDSO_VMO_LAYOUT.data_offset,
        &mut VmReader::from(data.as_bytes()).to_fallible(),
    )?;
    Ok(ns.vvar.call_once(|| vmo).clone_handle())
}

pub(crate) fn install_time_namespace(
    vmar: &Vmar,
    old: &Arc<TimeNamespace>,
    new: &Arc<TimeNamespace>,
) -> crate::prelude::Result<()> {
    use crate::prelude::*;
    let Some(host) = vdso_vmo() else {
        return Ok(());
    };
    let text = vmar.process_vm().vdso_base();
    if text == 0 {
        return Ok(());
    }
    let base = text - VDSO_VMO_LAYOUT.text_segment_offset;
    let live = text - PAGE_SIZE;
    let previous = time_namespace_page(old, &host)?;
    let page = time_namespace_page(new, &host)?;
    let matches = |addr, vmo: &VmoHandle, offset| {
        vmar.query(addr..addr + PAGE_SIZE)
            .iter()
            .any(|m| m.maps_vmo_at(addr, vmo, offset))
    };
    if !matches(base, &previous, 0) || !matches(text, &host, VDSO_VMO_LAYOUT.text_segment_offset) {
        return Err(errno!(EINVAL, "vDSO mapping was replaced"));
    }
    let map = |addr, vmo| {
        vmar.new_map(PAGE_SIZE, VmPerms::READ)
            .may_perms(VmPerms::MAY_READ)
            .offset(VmarMapOffset::FixedReplace(addr))
            .vmo(vmo)
            .build()
    };
    if !matches(live, &host, 0) {
        if !matches(live, &host, live - base) {
            return Err(errno!(EINVAL, "time namespace data page was replaced"));
        }
        map(live, host)?;
    }
    map(base, page)?;
    Ok(())
}

fn init_vdso() {
    let vdso = Vdso::new();
    VDSO.call_once(|| Arc::new(vdso));
}

pub(super) fn init_in_first_kthread() {
    init_vdso();

    aster_time::VDSO_DATA_HIGH_RES_UPDATE_FN.call_once(|| update_vdso_high_res_instant);
}

/// Returns the vDSO VMO.
///
/// This function will return `None` if vDSO does not exist (e.g., if it has not been initialized).
pub(crate) fn vdso_vmo() -> Option<VmoHandle> {
    VDSO.get().map(|vdso| vdso.vmo.clone_handle())
}

#[cfg(target_arch = "x86_64")]
pub(crate) const VDSO_VMO_LAYOUT: VdsoVmoLayout = VdsoVmoLayout {
    // https://elixir.bootlin.com/linux/v6.2.10/source/arch/x86/entry/vdso/vdso-layout.lds.S#L20
    data_segment_offset: 0,
    data_segment_size: PAGE_SIZE,
    // https://elixir.bootlin.com/linux/v6.2.10/source/arch/x86/entry/vdso/vdso-layout.lds.S#L19
    text_segment_offset: 4 * PAGE_SIZE,
    text_segment_size: PAGE_SIZE,
    // https://elixir.bootlin.com/linux/v6.2.10/source/arch/x86/include/asm/vvar.h#L51
    data_offset: 0x80,

    size: 5 * PAGE_SIZE,
};

#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
pub(crate) const VDSO_VMO_LAYOUT: VdsoVmoLayout = VdsoVmoLayout {
    // https://elixir.bootlin.com/linux/v6.2.10/source/arch/riscv/kernel/vdso.c#L247
    // https://elixir.bootlin.com/linux/v6.2.10/source/arch/arm64/kernel/vdso.c#L211
    data_segment_offset: 0,
    data_segment_size: PAGE_SIZE,
    // https://elixir.bootlin.com/linux/v6.2.10/source/arch/riscv/kernel/vdso.c#L256
    // https://elixir.bootlin.com/linux/v6.2.10/source/arch/arm64/kernel/vdso.c#L222
    text_segment_offset: 2 * PAGE_SIZE,
    text_segment_size: PAGE_SIZE,
    // https://elixir.bootlin.com/linux/v6.2.10/source/arch/riscv/kernel/vdso.c#L47
    // https://elixir.bootlin.com/linux/v6.2.10/source/arch/arm64/kernel/vdso.c#L73
    data_offset: 0,

    size: 3 * PAGE_SIZE,
};

pub(crate) struct VdsoVmoLayout {
    pub data_segment_offset: usize,
    pub data_segment_size: usize,
    pub text_segment_offset: usize,
    pub text_segment_size: usize,
    pub data_offset: usize,
    pub size: usize,
}

const_assert!(
    VDSO_VMO_LAYOUT
        .data_segment_offset
        .is_multiple_of(PAGE_SIZE)
);
const_assert!(VDSO_VMO_LAYOUT.data_segment_size.is_multiple_of(PAGE_SIZE));
const_assert!(
    VDSO_VMO_LAYOUT
        .text_segment_offset
        .is_multiple_of(PAGE_SIZE)
);
const_assert!(VDSO_VMO_LAYOUT.text_segment_size.is_multiple_of(PAGE_SIZE));
const_assert!(VDSO_VMO_LAYOUT.size.is_multiple_of(PAGE_SIZE));

// Ensure that the vDSO data at `VDSO_VMO_LAYOUT.data_offset` is in the data segment.
//
// `VDSO_VMO_LAYOUT.data_segment_offset <= VDSO_VMO_LAYOUT.data_offset` should also hold, but we
// skipped that assertion due to the broken `clippy::absurd_extreme_comparisons` lint.
const_assert!(
    VDSO_VMO_LAYOUT.data_offset + size_of::<VdsoData>()
        <= VDSO_VMO_LAYOUT.data_segment_offset + VDSO_VMO_LAYOUT.data_segment_size
);

#[cfg(ktest)]
mod test {
    use core::time::Duration;

    use aster_time::Instant;
    use aster_util::coeff::Coeff;
    use ostd::prelude::*;

    use super::VdsoData;
    use crate::syscall::ClockId;

    pub(super) const TEST_START_OFFSET: Duration = Duration::new(1_700_000_000, 800_000_000);

    #[ktest]
    fn realtime_duration_adds_fractional_seconds() {
        let base = VdsoData::realtime_duration(Instant::new(5, 100_000_000));
        assert_eq!(base, Duration::new(1_700_000_005, 900_000_000));

        // The fractions carry into the seconds field.
        let base = VdsoData::realtime_duration(Instant::new(5, 400_000_000));
        assert_eq!(base, Duration::new(1_700_000_006, 200_000_000));
    }

    #[ktest]
    fn realtime_clocks_store_fractional_seconds() {
        let instant = Instant::new(5, 400_000_000);
        let expected = TEST_START_OFFSET + Duration::new(instant.secs(), instant.nanos());

        let coeff = Coeff::new(1_000_000_000, 1, 1_u64 << 20);
        // A zero shift would make the high-resolution assertion below vacuous.
        assert!(coeff.shift() > 0);

        let mut data = VdsoData::empty();
        data.set_coeff(&coeff);
        data.update_high_res_instant(instant, 0);
        data.update_coarse_res_instant(instant);

        let coarse = data.basetime[ClockId::CLOCK_REALTIME_COARSE as usize];
        let coarse_nanos = coarse.nanos_info;
        assert_eq!(coarse.secs, expected.as_secs());
        assert_eq!(coarse_nanos, expected.subsec_nanos() as u64);

        let realtime = data.basetime[ClockId::CLOCK_REALTIME as usize];
        let realtime_nanos = realtime.nanos_info >> coeff.shift();
        assert_eq!(realtime.secs, expected.as_secs());
        assert_eq!(realtime_nanos, expected.subsec_nanos() as u64);
    }
}

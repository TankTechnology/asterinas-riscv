// SPDX-License-Identifier: MPL-2.0

//! Timer-driven software samples for a thread or all tasks on one CPU.

use core::sync::atomic::{AtomicBool, Ordering, fence};

use ostd::{
    cpu::{CpuId, num_cpus},
    mm::{UFrame, VmIo, VmIoOnce},
    sync::LocalIrqDisabled,
    timer::{Jiffies, TIMER_FREQ},
    util::id_set::Id,
};
use spin::Once;

use crate::{
    events::IoEvents,
    prelude::*,
    process::signal::{PollHandle, Pollee},
    thread::Thread,
    vm::page_cache::{VmoHandle, VmoMapMode, VmoOptions},
};

const IP: u64 = 1 << 0;
const TID: u64 = 1 << 1;
const TIME: u64 = 1 << 2;
const ID: u64 = 1 << 6;
const CPU: u64 = 1 << 7;
const PERIOD: u64 = 1 << 8;
const STREAM_ID: u64 = 1 << 9;
const IDENTIFIER: u64 = 1 << 16;
const SAMPLE_MASK: u64 = IP | TID | TIME | ID | CPU | PERIOD | STREAM_ID | IDENTIFIER;

const HEAD: usize = 1024;
const TAIL: usize = 1032;
const DATA_OFFSET: usize = 1040;
const DATA_SIZE: usize = 1048;
const RECORD_LOST: u32 = 2;
const RECORD_SAMPLE: u32 = 9;
const MAX_SAMPLERS: usize = 128;
const MAX_DATA_PAGES: usize = 1024;

// Registration serializes in process context. Each interrupt visits only its
// CPU's registry, so simultaneous samples do not share a global spinlock.
// The global owner and descriptor keep the last reference out of interrupts.
static LIVE: SpinLock<[Option<Arc<Sampler>>; MAX_SAMPLERS], LocalIrqDisabled> =
    SpinLock::new([const { None }; MAX_SAMPLERS]);
static CPU_REGISTRIES: Once<Vec<CpuRegistry>> = Once::new();
static ANY: AtomicBool = AtomicBool::new(false);
static METADATA: AtomicBool = AtomicBool::new(false);

struct CpuRegistry {
    active: AtomicBool,
    slots: SpinLock<[Option<Arc<Sampler>>; MAX_SAMPLERS], LocalIrqDisabled>,
}

pub(crate) fn set_thread_enabled(thread: &Thread, enabled: bool) {
    let live = LIVE.lock();
    for sampler in live.iter().flatten() {
        if let Target::Thread(target) = &sampler.target
            && core::ptr::eq(target.as_ptr(), thread)
        {
            sampler.set_enabled(enabled);
        }
    }
}

enum Target {
    Thread(Weak<Thread>),
    Cpu(CpuId),
}

impl Target {
    fn includes_cpu(&self, cpu: usize) -> bool {
        match self {
            Self::Thread(_) => true,
            Self::Cpu(id) => id.as_usize() == cpu,
        }
    }

    fn matches(&self, thread: Option<&Thread>) -> bool {
        match self {
            Self::Thread(target) => {
                thread.is_some_and(|thread| core::ptr::eq(target.as_ptr(), thread))
            }
            Self::Cpu(_) => true,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Samples,
    Count,
    Metadata,
}

#[derive(Clone, Copy)]
pub(crate) struct SampleConfig {
    pub(super) mask: u64,
    interval_ns: u64,
    skip_user: bool,
    skip_kernel: bool,
    sample_id_all: bool,
    metadata_flags: u64,
    mode: Mode,
}

impl SampleConfig {
    pub(crate) fn new(
        mask: u64,
        period: u64,
        frequency: bool,
        skip_user: bool,
        skip_kernel: bool,
        sample_id_all: bool,
    ) -> Result<Self> {
        if mask == 0 || mask & !SAMPLE_MASK != 0 || period == 0 || skip_user && skip_kernel {
            return Err(errno!(EOPNOTSUPP, "unsupported software sample layout"));
        }
        let tick_ns = 1_000_000_000 / TIMER_FREQ;
        let interval_ns = if frequency {
            if period > TIMER_FREQ {
                return Err(errno!(EINVAL, "sample frequency exceeds the timer rate"));
            }
            1_000_000_000 / period
        } else {
            period
        };
        Ok(Self {
            mask,
            interval_ns: interval_ns.max(tick_ns),
            skip_user,
            skip_kernel,
            sample_id_all,
            metadata_flags: 0,
            mode: Mode::Samples,
        })
    }

    pub(crate) fn counting(skip_user: bool, skip_kernel: bool) -> Self {
        Self {
            mask: 0,
            interval_ns: 0,
            skip_user,
            skip_kernel,
            sample_id_all: false,
            metadata_flags: 0,
            mode: Mode::Count,
        }
    }

    pub(crate) fn metadata(mask: u64, flags: u64, sample_id_all: bool) -> Result<Self> {
        if mask & !SAMPLE_MASK != 0 {
            return Err(errno!(EOPNOTSUPP));
        }
        Ok(Self {
            mask,
            interval_ns: 0, // A dummy event emits metadata, never samples/counts.
            skip_user: false,
            skip_kernel: false,
            sample_id_all,
            metadata_flags: flags,
            mode: Mode::Metadata,
        })
    }
}

pub(super) struct Sampler {
    target: Target,
    id: u64,
    config: SampleConfig,
    pollee: Arc<Pollee>,
    state: SpinLock<State, LocalIrqDisabled>,
}

struct State {
    ring: Option<Arc<OutputRing>>,
    lost: u64,
    counter: super::State,
    cpu_time_ns: u64,
    tick_debt_ns: u64,
}

impl Sampler {
    pub(super) fn register(
        target: &Arc<Thread>,
        id: u64,
        config: SampleConfig,
        active: bool,
    ) -> Result<Arc<Self>> {
        Self::register_target(Target::Thread(Arc::downgrade(target)), id, config, active)
    }

    pub(super) fn register_cpu(
        cpu: CpuId,
        id: u64,
        config: SampleConfig,
        active: bool,
    ) -> Result<Arc<Self>> {
        Self::register_target(Target::Cpu(cpu), id, config, active)
    }

    fn register_target(
        target: Target,
        id: u64,
        config: SampleConfig,
        active: bool,
    ) -> Result<Arc<Self>> {
        let sampler = Arc::new(Self {
            target,
            id,
            config,
            pollee: Arc::new(Pollee::new()),
            state: SpinLock::new(State {
                ring: None,
                lost: 0,
                counter: super::State::new(!active, 0, super::wall_ns()),
                cpu_time_ns: 0,
                tick_debt_ns: 0,
            }),
        });
        let registries = CPU_REGISTRIES.call_once(|| {
            (0..num_cpus())
                .map(|_| CpuRegistry {
                    active: AtomicBool::new(false),
                    slots: SpinLock::new([const { None }; MAX_SAMPLERS]),
                })
                .collect()
        });
        let mut live = LIVE.lock();
        let Some(slot) = live.iter().position(Option::is_none) else {
            return Err(errno!(ENOSPC));
        };
        live[slot] = Some(sampler.clone());
        for (cpu, registry) in registries.iter().enumerate() {
            if sampler.config.mode != Mode::Metadata && sampler.target.includes_cpu(cpu) {
                registry.slots.lock()[slot] = Some(sampler.clone());
                registry.active.store(true, Ordering::Release);
            }
        }
        ANY.store(
            live.iter()
                .flatten()
                .any(|s| s.config.mode != Mode::Metadata),
            Ordering::Release,
        );
        METADATA.store(
            live.iter().flatten().any(|s| s.config.metadata_flags != 0),
            Ordering::Release,
        );
        Ok(sampler)
    }

    pub(super) fn unregister(&self) {
        let removed = {
            let mut live = LIVE.lock();
            let Some(slot) = live
                .iter()
                .position(|slot| slot.as_deref().is_some_and(|s| core::ptr::eq(s, self)))
            else {
                return;
            };
            for registry in CPU_REGISTRIES.get().unwrap() {
                let mut slots = registry.slots.lock();
                slots[slot] = None;
                registry
                    .active
                    .store(slots.iter().any(Option::is_some), Ordering::Release);
            }
            let removed = live[slot].take();
            ANY.store(
                live.iter()
                    .flatten()
                    .any(|s| s.config.mode != Mode::Metadata),
                Ordering::Release,
            );
            METADATA.store(
                live.iter().flatten().any(|s| s.config.metadata_flags != 0),
                Ordering::Release,
            );
            removed
        };
        drop(removed);
    }

    pub(super) fn set_enabled(&self, enabled: bool) {
        let mut state = self.state.lock();
        if state.counter.enabled != enabled {
            let raw = state.cpu_time_ns;
            if enabled {
                state.counter.enable(raw, super::wall_ns());
            } else {
                state.counter.disable(raw, super::wall_ns());
            }
            state.tick_debt_ns = 0;
        }
    }

    pub(super) fn read_counter(&self) -> (u64, u64) {
        let state = self.state.lock();
        (
            state.counter.value(state.cpu_time_ns),
            state.counter.enabled_time(super::wall_ns()),
        )
    }

    pub(super) fn reset_counter(&self) {
        let mut state = self.state.lock();
        let raw = state.cpu_time_ns;
        state.counter.reset(raw);
        state.tick_debt_ns = 0;
    }

    pub(super) fn is_enabled(&self) -> bool {
        self.state.lock().counter.enabled
    }

    pub(super) fn map(&self, length: usize) -> Result<VmoHandle> {
        if self.config.mode == Mode::Count {
            return Err(errno!(ENODEV));
        }
        {
            let state = self.state.lock();
            if let Some(ring) = &state.ring {
                return ring.inner.lock().mapping(length);
            }
        }
        let candidate = Arc::new(OutputRing {
            inner: SpinLock::new(Ring::new(length)?),
            pollee: self.pollee.clone(),
        });
        let mut state = self.state.lock();
        if let Some(ring) = &state.ring {
            return ring.inner.lock().mapping(length);
        }
        let vmo = candidate.inner.lock().vmo.clone_handle();
        state.ring = Some(candidate);
        Ok(vmo)
    }

    pub(super) fn redirect_to(&self, target: &Self) -> Result<()> {
        if core::ptr::eq(self, target) {
            return Err(errno!(EINVAL));
        }
        let output = target.state.lock().ring.clone().ok_or(Errno::EINVAL)?;
        let mut state = self.state.lock();
        if state.ring.is_some() {
            return Err(errno!(EBUSY));
        }
        state.ring = Some(output);
        Ok(())
    }

    pub(super) fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        let output = self.state.lock().ring.clone();
        let Some(output) = output else {
            return self.pollee.poll_with(mask, poller, IoEvents::empty);
        };
        output.pollee.invalidate();
        output.pollee.poll_with(mask, poller, || {
            let ring = output.inner.lock();
            if ring.head != ring.tail() {
                IoEvents::IN
            } else {
                IoEvents::empty()
            }
        })
    }

    pub(super) fn lost(&self) -> u64 {
        self.state.lock().lost
    }

    fn tick(&self, pid: u32, tid: u32, pc: usize, user: bool) {
        if self.config.mode == Mode::Metadata
            || (user && self.config.skip_user)
            || (!user && self.config.skip_kernel)
        {
            return;
        }
        let wrote = {
            let mut state = self.state.lock();
            if !state.counter.enabled {
                return;
            }
            state.cpu_time_ns = state.cpu_time_ns.saturating_add(1_000_000_000 / TIMER_FREQ);
            if self.config.mode != Mode::Samples || state.ring.is_none() {
                return;
            }
            let interval = self.config.interval_ns;
            state.tick_debt_ns += 1_000_000_000 / TIMER_FREQ;
            if state.tick_debt_ns < interval {
                return;
            }
            state.tick_debt_ns %= interval;

            // IDENTIFIER is special. The remaining fields follow the UAPI's
            // sample layout order, including when some fields are omitted.
            let task = u64::from(pid) | (u64::from(tid) << 32);
            let time = Jiffies::elapsed().as_duration().as_nanos() as u64;
            let cpu = CpuId::current_racy().as_usize() as u64;
            let identity = [
                (TID, task),
                (TIME, time),
                (ID, self.id),
                (STREAM_ID, self.id),
                (CPU, cpu),
            ];
            let mut record = [0u64; 9];
            let mut fields = 1;
            let prefix = [(IDENTIFIER, self.id), (IP, pc as u64)];
            for (bit, value) in prefix
                .into_iter()
                .chain(identity)
                .chain([(PERIOD, interval)])
            {
                if self.config.mask & bit != 0 {
                    record[fields] = value;
                    fields += 1;
                }
            }
            let misc = if user { 2 } else { 1 };
            record[0] = header(RECORD_SAMPLE, misc, fields * 8);

            let output = state.ring.as_ref().unwrap().clone();
            let mut ring = output.inner.lock();
            let mut lost_record = [0u64; 9];
            lost_record[1] = self.id;
            lost_record[2] = ring.pending_lost;
            let mut lost_fields = 3;
            if ring.pending_lost != 0 && self.config.sample_id_all {
                for (bit, value) in identity.into_iter().chain([(IDENTIFIER, self.id)]) {
                    if self.config.mask & bit != 0 {
                        lost_record[lost_fields] = value;
                        lost_fields += 1;
                    }
                }
            }
            lost_record[0] = header(RECORD_LOST, 0, lost_fields * 8);
            let wrote = ring.push_sample(&record[..fields], &lost_record[..lost_fields]);
            if !wrote {
                state.lost = state.lost.saturating_add(1);
            }
            drop(ring);
            wrote.then_some(output)
        };
        if let Some(output) = wrote {
            output.pollee.notify(IoEvents::IN);
        }
    }
}

pub(super) fn metadata_active() -> bool {
    METADATA.load(Ordering::Acquire)
}

/// Appends a process-context record to the current CPU's metadata events.
pub(super) fn metadata_record(
    kind: u32,
    misc: u16,
    flag: u64,
    pid: u32,
    tid: u32,
    body: &[u64],
    name: Option<&str>,
) {
    if !metadata_active() {
        return;
    }
    // Allocate outside all spinlocks. Paths are bounded by the VFS name limit;
    // leave room for the fixed UAPI body and the sample-id trailer.
    let name = name.map(|name| &name.as_bytes()[..name.len().min(4095)]);
    let name_words = name.map_or(0, |name| (name.len() + 1).div_ceil(8));
    let mut record = vec![0u64; 1 + body.len() + name_words + 6];
    record[1..1 + body.len()].copy_from_slice(body);
    if let Some(name) = name {
        for (index, byte) in name.iter().enumerate() {
            record[1 + body.len() + index / 8] |= u64::from(*byte) << ((index % 8) * 8);
        }
    }
    let base = 1 + body.len() + name_words;
    let time = Jiffies::elapsed().as_duration().as_nanos() as u64;
    let live = LIVE.lock();
    let cpu = CpuId::current_racy().as_usize();
    for sampler in live.iter().flatten().filter(|s| {
        s.config.metadata_flags & flag != 0
            && !(flag == super::metadata::MMAP
                && s.config.metadata_flags & super::metadata::MMAP2 != 0)
            && s.target.includes_cpu(cpu)
    }) {
        let identity = [
            (TID, u64::from(pid) | (u64::from(tid) << 32)),
            (TIME, time),
            (ID, sampler.id),
            (STREAM_ID, sampler.id),
            (CPU, cpu as u64),
            (IDENTIFIER, sampler.id),
        ];
        let mut fields = base;
        if sampler.config.sample_id_all {
            for (bit, value) in identity {
                if sampler.config.mask & bit != 0 {
                    record[fields] = value;
                    fields += 1;
                }
            }
        }
        record[0] = header(kind, misc, fields * 8);
        let mut lost = [0u64; 9];
        lost[1] = sampler.id;
        let mut lost_fields = 3;
        if sampler.config.sample_id_all {
            for (bit, value) in identity {
                if sampler.config.mask & bit != 0 {
                    lost[lost_fields] = value;
                    lost_fields += 1;
                }
            }
        }
        lost[0] = header(RECORD_LOST, 0, lost_fields * 8);
        let wrote = {
            let mut state = sampler.state.lock();
            if !state.counter.enabled {
                continue;
            }
            let Some(output) = state.ring.clone() else {
                continue;
            };
            let mut ring = output.inner.lock();
            lost[2] = ring.pending_lost;
            let wrote = ring.push_sample(&record[..fields], &lost[..lost_fields]);
            if !wrote {
                state.lost = state.lost.saturating_add(1);
            }
            drop(ring);
            wrote.then_some(output)
        };
        if let Some(output) = wrote {
            output.pollee.notify(IoEvents::IN);
        }
    }
}

pub(crate) fn is_active() -> bool {
    ANY.load(Ordering::Acquire)
}

pub(crate) fn tick(thread: Option<&Thread>, pid: u32, tid: u32, pc: usize, user: bool) {
    let Some(registry) = CPU_REGISTRIES
        .get()
        .map(|registries| &registries[CpuId::current_racy().as_usize()])
    else {
        return;
    };
    if !registry.active.load(Ordering::Acquire) {
        return;
    }
    for sampler in registry.slots.lock().iter().flatten() {
        if sampler.target.matches(thread) {
            sampler.tick(pid, tid, pc, user);
        }
    }
}

fn header(kind: u32, misc: u16, size: usize) -> u64 {
    u64::from(kind) | (u64::from(misc) << 32) | ((size as u64) << 48)
}

struct OutputRing {
    inner: SpinLock<Ring, LocalIrqDisabled>,
    pollee: Arc<Pollee>,
}

struct Ring {
    vmo: VmoHandle,
    pages: Vec<UFrame>,
    capacity: usize,
    head: u64,
    pending_lost: u64,
    total_lost: u64,
}

impl Ring {
    fn new(length: usize) -> Result<Self> {
        let capacity = length.checked_sub(PAGE_SIZE).ok_or(Errno::EINVAL)?;
        if capacity < PAGE_SIZE
            || !capacity.is_power_of_two()
            || capacity / PAGE_SIZE > MAX_DATA_PAGES
        {
            return Err(errno!(EINVAL, "invalid perf mmap ring size"));
        }
        let vmo = VmoOptions::new(length).alloc()?;
        let mut pages: Vec<UFrame> = Vec::with_capacity(length / PAGE_SIZE);
        for offset in (0..length).step_by(PAGE_SIZE) {
            pages.push(
                vmo.try_commit_page(offset, VmoMapMode::SharedWrite)
                    .map_err(|_| Error::new(Errno::ENOMEM))?
                    .0
                    .into(),
            );
        }
        pages[0].write_once(DATA_OFFSET, &(PAGE_SIZE as u64))?;
        pages[0].write_once(DATA_SIZE, &(capacity as u64))?;
        Ok(Self {
            vmo,
            pages,
            capacity,
            head: 0,
            pending_lost: 0,
            total_lost: 0,
        })
    }

    fn mapping(&self, length: usize) -> Result<VmoHandle> {
        if length != self.capacity + PAGE_SIZE {
            return Err(errno!(EINVAL));
        }
        Ok(self.vmo.clone_handle())
    }

    fn tail(&self) -> u64 {
        let raw = self.pages[0].read_once::<u64>(TAIL).unwrap();
        fence(Ordering::Acquire);
        raw.clamp(self.head.saturating_sub(self.capacity as u64), self.head)
    }

    fn push_sample(&mut self, record: &[u64], lost_record: &[u64]) -> bool {
        let free = self.capacity as u64 - (self.head - self.tail());
        if free < (record.len() * 8) as u64 {
            self.pending_lost = self.pending_lost.saturating_add(1);
            self.total_lost = self.total_lost.saturating_add(1);
            return false;
        }
        if self.pending_lost != 0 && free >= ((record.len() + lost_record.len()) * 8) as u64 {
            self.write_record(lost_record);
            self.pending_lost = 0;
        }
        self.write_record(record);
        fence(Ordering::Release);
        self.pages[0].write_once(HEAD, &self.head).unwrap();
        true
    }

    fn write_record(&mut self, words: &[u64]) {
        for word in words {
            let offset = self.head as usize & (self.capacity - 1);
            let page = 1 + offset / PAGE_SIZE;
            self.pages[page]
                .write_bytes(offset % PAGE_SIZE, &word.to_ne_bytes())
                .unwrap();
            self.head += 8;
        }
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn cpu_registries_keep_local_events_local() {
        let config =
            SampleConfig::new(IP | TID | CPU, 4_000_000, false, false, true, false).unwrap();
        let cpu = Sampler::register_cpu(CpuId::bsp(), 100, config, false).unwrap();
        let thread =
            Sampler::register_target(Target::Thread(Weak::new()), 101, config, false).unwrap();
        for (index, registry) in CPU_REGISTRIES.get().unwrap().iter().enumerate() {
            let slots = registry.slots.lock();
            assert_eq!(
                slots.iter().flatten().filter(|s| s.id == 100).count(),
                usize::from(index == 0)
            );
            assert_eq!(slots.iter().flatten().filter(|s| s.id == 101).count(), 1);
        }
        cpu.unregister();
        thread.unregister();
        assert!(!is_active());
        assert!(
            CPU_REGISTRIES
                .get()
                .unwrap()
                .iter()
                .all(|registry| !registry.active.load(Ordering::Acquire))
        );
    }

    #[ktest]
    fn full_perf_ring_recovers_with_a_lost_record() {
        let mut ring = Ring::new(PAGE_SIZE * 2).unwrap();
        let sample = [header(RECORD_SAMPLE, 2, 24), 1, 2];
        let lost = [header(RECORD_LOST, 0, 24), 7, 1];
        for _ in 0..PAGE_SIZE / 24 {
            assert!(ring.push_sample(&sample, &lost));
        }
        assert!(!ring.push_sample(&sample, &lost));
        assert_eq!(ring.total_lost, 1);
        let previous_head = ring.head;
        ring.pages[0].write_once(TAIL, &previous_head).unwrap();
        assert!(ring.push_sample(&sample, &lost));
        assert_eq!(ring.pending_lost, 0);
        assert_eq!(ring.total_lost, 1);
        assert_eq!(ring.head, previous_head + 48);
        let offset = previous_head as usize & (PAGE_SIZE - 1);
        assert_eq!(ring.pages[1].read_once::<u64>(offset).unwrap(), lost[0]);
        let next = (offset + 24) & (PAGE_SIZE - 1);
        assert_eq!(ring.pages[1].read_once::<u64>(next).unwrap(), sample[0]);
        assert_eq!(ring.pages[0].read_once::<u64>(HEAD).unwrap(), ring.head);
    }

    #[ktest]
    fn user_perf_tail_is_clamped_to_the_live_window() {
        let mut ring = Ring::new(PAGE_SIZE * 2).unwrap();
        ring.head = (PAGE_SIZE * 2) as u64;
        ring.pages[0].write_once(TAIL, &0u64).unwrap();
        assert_eq!(ring.tail(), PAGE_SIZE as u64);
        ring.pages[0].write_once(TAIL, &u64::MAX).unwrap();
        assert_eq!(ring.tail(), ring.head);
    }
}

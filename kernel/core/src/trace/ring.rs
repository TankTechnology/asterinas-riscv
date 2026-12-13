// SPDX-License-Identifier: MPL-2.0

//! The per-CPU record ring that every trace event writes into.
//!
//! A record is a fixed-size slot so that overwriting the oldest entry costs
//! nothing: the writer moves `head` forward and lets the reader work out which
//! slots are still live (`head - RING_SLOTS .. head`). Each CPU owns its ring
//! and takes it under a spinlock with local interrupts disabled, which is also
//! what makes an event emitted from an interrupt handler safe.

use core::{
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

use ostd::{
    cpu::PinCurrentCpu,
    sync::{LocalIrqDisabled, SpinLock},
    util::id_set::Id,
};

/// Payload bytes a record can carry. Longer messages are truncated; the
/// emitters format into this budget.
pub const RECORD_DATA_LEN: usize = 96;

/// Records a CPU's ring can hold at most. A caller can lower the live window
/// with `/proc/trace/buffer_slots`; the storage above the live window is kept
/// so raising it again does not allocate.
pub const RING_SLOTS: usize = 4096;

/// The live window used until `/proc/trace/buffer_slots` changes it. The old
/// 512-slot window covered about half a second on a busy four-CPU board; this
/// one covers several seconds without growing the worst case.
pub const DEFAULT_RING_SLOTS: usize = 2048;

/// The smallest live window a reader can select. Below this the ring stops
/// being useful, and a reader that empties it immediately would be confused
/// with a broken one.
pub const MIN_RING_SLOTS: usize = 16;

/// Upper bound on the CPUs this ring has storage for. A machine with more CPUs
/// drops records rather than indexing out of bounds.
pub const MAX_CPUS: usize = 8;

/// The live window (`RING_SLOTS` is the storage, this is how much of it is
/// presented as the ring).
static LIVE_SLOTS: AtomicUsize = AtomicUsize::new(DEFAULT_RING_SLOTS);

/// Bit `n` is set when CPU `n` may record. The default records every CPU.
static CPU_FILTER: AtomicU64 = AtomicU64::new(u64::MAX);

/// Returns the number of records each CPU currently keeps.
pub fn live_slots() -> usize {
    LIVE_SLOTS.load(Ordering::Relaxed)
}

/// Sets the number of records each CPU keeps and returns the value actually
/// applied (clamped to `MIN_RING_SLOTS..=RING_SLOTS`).
pub fn set_live_slots(slots: usize) -> usize {
    let slots = slots.clamp(MIN_RING_SLOTS, RING_SLOTS);
    LIVE_SLOTS.store(slots, Ordering::Relaxed);
    slots
}

/// Returns the CPU filter mask.
pub fn cpu_filter() -> u64 {
    CPU_FILTER.load(Ordering::Relaxed)
}

/// Replaces the CPU filter mask; bits above `MAX_CPUS` are ignored because no
/// ring exists for those CPUs.
pub fn set_cpu_filter(mask: u64) {
    let mask = mask & ((1u64 << MAX_CPUS) - 1);
    CPU_FILTER.store(mask, Ordering::Relaxed);
}

/// Whether records from `cpu` are allowed through the filter.
#[inline]
fn records_cpu(cpu: usize) -> bool {
    if cpu >= MAX_CPUS {
        return false;
    }
    (CPU_FILTER.load(Ordering::Relaxed) >> cpu) & 1 != 0
}

#[derive(Clone, Copy)]
struct Slot {
    timestamp: Duration,
    pid: u32,
    tid: u32,
    event: u16,
    len: u16,
    cpu: u8,
    data: [u8; RECORD_DATA_LEN],
}

impl Slot {
    const EMPTY: Self = Self {
        timestamp: Duration::ZERO,
        pid: 0,
        tid: 0,
        event: 0,
        len: 0,
        cpu: 0,
        data: [0; RECORD_DATA_LEN],
    };
}

struct CpuRing {
    slots: [Slot; RING_SLOTS],
    /// Records ever written, including records drained through trace_pipe.
    head: u64,
    consumed: u64,
}

impl CpuRing {
    const fn new() -> Self {
        Self {
            slots: [Slot::EMPTY; RING_SLOTS],
            head: 0,
            consumed: 0,
        }
    }

    /// Index of the `count`-th oldest live slot, `count < RING_SLOTS`.
    fn slot_at(&self, index: u64) -> &Slot {
        &self.slots[(index % RING_SLOTS as u64) as usize]
    }
}

static RINGS: [SpinLock<CpuRing, LocalIrqDisabled>; MAX_CPUS] =
    [const { SpinLock::new(CpuRing::new()) }; MAX_CPUS];

/// Non-zero while this CPU is inside the ring (writing or reading it).
///
/// The ring's lock disables interrupts, and the code that runs under it is
/// instrumented like everything else: with the function tracer armed, a plain
/// `memcpy` inside the locked region calls `mcount`, which would try to take
/// the very lock it is running under -- a deadlock on one CPU, with interrupts
/// off. While the flag is set, `push` drops the record instead.
static IN_RING: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

const RING_ALREADY_ACTIVE: bool = true;

/// Keep the recursion guard on the CPU that owns it. Release it before
/// formatting records or allocating memory, both of which can reschedule.
fn with_ring_guard<T>(f: impl FnOnce(usize) -> T) -> Option<T> {
    let guard = ostd::task::disable_preempt();
    let cpu = guard.current_cpu().as_usize();
    if cpu >= MAX_CPUS || IN_RING[cpu].swap(RING_ALREADY_ACTIVE, Ordering::Relaxed) {
        return None;
    }
    let result = f(cpu);
    IN_RING[cpu].store(false, Ordering::Relaxed);
    Some(result)
}

/// One record, as handed to a reader.
pub struct Record<'a> {
    pub timestamp: Duration,
    pub pid: u32,
    pub tid: u32,
    pub event: u16,
    pub cpu: u8,
    pub data: &'a [u8],
}

/// Appends a record to the current CPU's ring.
///
/// Called with preemption disabled and local interrupts off (the ring's
/// guardian) so that a record emitted from an interrupt handler cannot
/// interleave with one emitted by the task it interrupted.
pub fn push(event: u16, pid: u32, tid: u32, data: &[u8]) {
    push_at(event, pid, tid, data, aster_time::read_monotonic_time());
}

/// Like [`push`], but with the caller supplying the timestamp.
///
/// `read_monotonic_time` takes the clocksource's read lock, and an emitter
/// that can run *inside* the clocksource's update -- the function tracer runs
/// in every function, including the clock's own update path -- would then wait
/// on a lock its own CPU holds, with interrupts off. Such emitters pass a
/// lock-free timestamp instead (`Jiffies`).
pub fn push_at(event: u16, pid: u32, tid: u32, data: &[u8], timestamp: Duration) {
    with_ring_guard(|cpu| {
        if !records_cpu(cpu) {
            return;
        }
        let mut ring = RINGS[cpu].lock();
        let len = data.len().min(RECORD_DATA_LEN);
        let index = (ring.head % RING_SLOTS as u64) as usize;
        let slot = &mut ring.slots[index];
        slot.timestamp = timestamp;
        slot.pid = pid;
        slot.tid = tid;
        slot.event = event;
        slot.len = len as u16;
        slot.cpu = cpu as u8;
        slot.data[..len].copy_from_slice(&data[..len]);
        ring.head += 1;
    });
}

/// The current `head` of every CPU's ring.
///
/// A reader takes this once and then reads up to those bounds, so a workload
/// that keeps producing records cannot make the file endless.
pub fn heads() -> [u64; MAX_CPUS] {
    let mut heads = [0u64; MAX_CPUS];
    for (cpu, ring) in RINGS.iter().enumerate() {
        heads[cpu] = with_ring_guard(|_| ring.lock().head).unwrap_or(0);
    }
    heads
}

/// Visits every live record, oldest first within each CPU, until `visit`
/// returns `false` (a reader whose buffer filled up) or there are none left.
///
/// Records of different CPUs are not merged by timestamp; a reader that needs
/// that can sort what it collected.
pub fn for_each_record(visit: impl FnMut(Record<'_>) -> bool) {
    for_each_record_bounded(visit, heads())
}

/// How many records are copied out of a ring before the lock is dropped.
///
/// Readers must not call into the rest of the kernel while holding a ring
/// lock: the lock disables interrupts, and formatting a line writes to the
/// reader's buffer, which can fault and ask for a TLB flush -- a remote flush
/// on a CPU with interrupts off is a deadlock, and `ostd` turns it into a
/// panic ("Waiting for remote flush with IRQs disabled"). So the lock covers
/// only a copy of the slots; the visitor runs with it released.
const BATCH: usize = 32;

/// Like [`for_each_record`], but stops at the given per-CPU bounds.
pub fn for_each_record_bounded(mut visit: impl FnMut(Record<'_>) -> bool, bounds: [u64; MAX_CPUS]) {
    let mut batch = [Slot::EMPTY; BATCH];

    let window = live_slots() as u64;
    for (cpu, ring) in RINGS.iter().enumerate() {
        let bound = bounds[cpu];
        let mut cursor = bound.saturating_sub(window);
        while cursor < bound {
            let taken = with_ring_guard(|_| {
                let ring = ring.lock();
                // A writer may have wrapped since we copied the previous
                // batch. Never substitute a newer slot for an expired one.
                cursor = cursor
                    .max(ring.consumed)
                    .max(ring.head.saturating_sub(RING_SLOTS as u64));
                let bound = bound.min(ring.head);
                let mut taken = 0;
                while taken < BATCH && cursor < bound {
                    batch[taken] = *ring.slot_at(cursor);
                    taken += 1;
                    cursor += 1;
                }
                taken
            })
            .unwrap_or(0);
            if taken == 0 {
                break;
            }
            // The lock is released here: the visitor may fault or block.
            for slot in &batch[..taken] {
                let keep_going = visit(Record {
                    timestamp: slot.timestamp,
                    pid: slot.pid,
                    tid: slot.tid,
                    event: slot.event,
                    cpu: slot.cpu,
                    data: &slot.data[..slot.len as usize],
                });
                if !keep_going {
                    return;
                }
            }
        }
    }
}

/// Drains only the prefix seen by this reader. A delayed reader can neither
/// erase newer records nor make an already consumed prefix visible again.
pub fn consume_through(bounds: [u64; MAX_CPUS]) {
    for (ring, bound) in RINGS.iter().zip(bounds) {
        with_ring_guard(|_| {
            let mut ring = ring.lock();
            ring.consumed = ring.consumed.max(bound.min(ring.head));
        });
    }
}

#[cfg(ktest)]
fn clear() {
    consume_through(heads());
}

#[cfg(ktest)]
mod test {
    use ostd::prelude::ktest;

    use super::*;

    /// Pushes with a fixed timestamp: the ktest kernel does not initialize the
    /// monotonic clock, and these tests are about the ring, not the clock.
    fn push_for_test(event: u16, pid: u32, tid: u32, data: &[u8]) {
        push_at(event, pid, tid, data, Duration::ZERO);
    }

    /// Reads the payloads currently in the ring, in visit order.
    fn payloads() -> alloc::vec::Vec<alloc::string::String> {
        let mut out = alloc::vec::Vec::new();
        for_each_record(|record| {
            out.push(alloc::string::String::from_utf8_lossy(record.data).into_owned());
            true
        });
        out
    }

    #[ktest]
    fn records_round_trip() {
        clear();
        push_for_test(1, 10, 11, b"one");
        push_for_test(1, 20, 21, b"two");

        let mut seen = alloc::vec::Vec::new();
        for_each_record(|record| {
            seen.push((record.pid, record.tid, record.data.len()));
            true
        });
        assert_eq!(seen.len(), 2, "one record per push");
        assert_eq!(seen[0], (10, 11, 3));
        assert_eq!(seen[1], (20, 21, 3));
        assert_eq!(payloads(), ["one", "two"]);
    }

    #[ktest]
    fn overwrite_drops_the_oldest() {
        clear();
        let live = live_slots();
        let total = live + 5;
        for index in 0..total {
            let pid = index as u32;
            push_for_test(1, pid, pid, b"x");
        }

        let mut pids = alloc::vec::Vec::new();
        for_each_record(|record| {
            pids.push(record.pid);
            true
        });
        assert_eq!(pids.len(), live, "a full ring keeps the live window");
        assert_eq!(pids[0], 5, "the oldest five were overwritten");
        assert_eq!(pids[live - 1], (total - 1) as u32);
    }

    #[ktest]
    fn live_slots_clamp_and_bound_the_window() {
        clear();
        let original = live_slots();
        assert_eq!(set_live_slots(1), MIN_RING_SLOTS);
        assert_eq!(set_live_slots(usize::MAX), RING_SLOTS);

        let live = set_live_slots(32);
        assert_eq!(live, 32);
        for index in 0..40 {
            push_for_test(1, index, index, b"x");
        }
        let mut count = 0;
        for_each_record(|_| {
            count += 1;
            true
        });
        assert_eq!(count, 32, "only the live window is presented");

        set_live_slots(original);
        clear();
    }

    #[ktest]
    fn cpu_filter_selects_cpus() {
        let original = cpu_filter();
        set_cpu_filter(0b0101);
        assert_eq!(cpu_filter(), 0b0101);
        assert!(records_cpu(0));
        assert!(!records_cpu(1));
        assert!(records_cpu(2));
        for cpu in 3..MAX_CPUS {
            assert!(!records_cpu(cpu), "CPU {cpu} is filtered out");
        }

        set_cpu_filter(u64::MAX);
        assert_eq!(cpu_filter(), (1u64 << MAX_CPUS) - 1);
        for cpu in 0..MAX_CPUS {
            assert!(records_cpu(cpu));
        }
        set_cpu_filter(original);
    }

    #[ktest]
    fn stale_bounds_cannot_read_or_consume_new_records() {
        clear();
        push_for_test(1, 1, 1, b"old");
        let old = heads();
        for _ in 0..RING_SLOTS {
            push_for_test(1, 1, 1, b"new");
        }
        for_each_record_bounded(|_| panic!("returned an overwritten record"), old);
        let newer = heads();
        push_for_test(1, 1, 1, b"last");
        consume_through(newer);
        consume_through(old);
        assert_eq!(payloads(), ["last"]);
        clear();
    }

    #[ktest]
    fn bounds_stop_the_reader() {
        clear();
        let head = heads();
        push_for_test(1, 1, 1, b"after");
        // A reader that took its bounds before the push must not see it.
        let mut seen = 0;
        for_each_record_bounded(
            |_| {
                seen += 1;
                true
            },
            head,
        );
        assert_eq!(seen, 0);
    }

    #[ktest]
    fn clear_empties_the_ring() {
        push_for_test(1, 1, 1, b"gone");
        clear();
        assert_eq!(payloads().len(), 0);
    }
}

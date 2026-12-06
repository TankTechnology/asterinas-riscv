// SPDX-License-Identifier: MPL-2.0

//! Bounded per-CPU syscall events for the procfs trace interface.

use core::{
    fmt::Write,
    sync::atomic::{AtomicU8, Ordering},
    time::Duration,
};

use ostd::{
    cpu::{PinCurrentCpu, num_cpus},
    sync::LocalIrqDisabled,
    task::disable_preempt,
    util::id_set::Id,
};
use spin::Once;

use crate::{prelude::*, syscall::diagnostics::Outcome};

const RECORDS_PER_CPU: usize = 512;
const TRACING_ON: u8 = 1 << 7;

// Events start disabled. The master flag is initially on as in the donor interface.
static ENABLED: AtomicU8 = AtomicU8::new(TRACING_ON);
static RINGS: Once<Vec<SpinLock<VecDeque<Record>, LocalIrqDisabled>>> = Once::new();

#[derive(Clone, Copy, Debug)]
pub(crate) enum SyscallEvent {
    Enter,
    Exit,
}

impl SyscallEvent {
    pub(crate) const ALL: [(&'static str, Self); 2] =
        [("sys_enter", Self::Enter), ("sys_exit", Self::Exit)];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Enter => "sys_enter",
            Self::Exit => "sys_exit",
        }
    }

    pub(crate) fn id(self) -> u8 {
        match self {
            Self::Enter => 1,
            Self::Exit => 2,
        }
    }

    fn flag(self) -> u8 {
        1 << (self.id() - 1)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Switch {
    Tracing,
    Event(SyscallEvent),
}

impl Switch {
    fn bit(self) -> u8 {
        match self {
            Self::Tracing => TRACING_ON,
            Self::Event(event) => event.flag(),
        }
    }

    pub(crate) fn enabled(self) -> bool {
        ENABLED.load(Ordering::Relaxed) & self.bit() != 0
    }

    pub(crate) fn set_enabled(self, on: bool) -> Result<()> {
        if on {
            if matches!(self, Self::Event(_)) {
                init_rings()?;
            }
            ENABLED.fetch_or(self.bit(), Ordering::Release);
        } else {
            ENABLED.fetch_and(!self.bit(), Ordering::Release);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Record {
    time: Duration,
    pid: u32,
    tid: u32,
    number: u64,
    outcome: Option<Outcome>,
}

fn init_rings() -> Result<()> {
    RINGS.try_call_once(|| {
        let cpus = num_cpus();
        let mut rings = Vec::new();
        rings.try_reserve_exact(cpus).map_err(|_| Errno::ENOMEM)?;
        for _ in 0..cpus {
            let mut records = VecDeque::new();
            records
                .try_reserve_exact(RECORDS_PER_CPU)
                .map_err(|_| Errno::ENOMEM)?;
            rings.push(SpinLock::new(records));
        }
        Ok::<_, Error>(rings)
    })?;
    Ok(())
}

pub(crate) fn syscall_enter(ctx: &Context, number: u64) {
    crate::syscall::run_trace_programs(SyscallEvent::Enter, number, ctx);
    record(SyscallEvent::Enter, ctx, number, None);
}

pub(crate) fn syscall_exit(ctx: &Context, number: u64, outcome: Outcome) {
    if let Some(result) = outcome.result() {
        crate::syscall::run_trace_programs(SyscallEvent::Exit, result as u64, ctx);
    }
    record(SyscallEvent::Exit, ctx, number, Some(outcome));
}

fn record(event: SyscallEvent, ctx: &Context, number: u64, outcome: Option<Outcome>) {
    let mask = event.flag() | TRACING_ON;
    if ENABLED.load(Ordering::Acquire) & mask != mask {
        return;
    }
    let Some(rings) = RINGS.get() else {
        return;
    };
    let pinned = disable_preempt();
    let mut ring = rings[pinned.current_cpu().as_usize()].lock();
    if ring.len() == RECORDS_PER_CPU {
        ring.pop_front();
    }
    ring.push_back(Record {
        time: aster_time::read_monotonic_time(),
        pid: ctx.process.pid(),
        tid: ctx.posix_thread.tid(),
        number,
        outcome,
    });
}

/// Captures a finite view for one open file, in order within each CPU.
pub(crate) fn snapshot() -> Result<String> {
    const HEADER: &str = "# tracer: nop\n";
    let Some(rings) = RINGS.get() else {
        return Ok(HEADER.into());
    };

    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(RECORDS_PER_CPU)
        .map_err(|_| Errno::ENOMEM)?;
    let mut text = HEADER.to_string();
    for (cpu, ring) in rings.iter().enumerate() {
        buffer.clear();
        // Allocate before taking the IRQ-disabling lock. Formatting and
        // copying to a user buffer happen after dropping it.
        buffer.extend(ring.lock().iter().copied());
        text.try_reserve(buffer.len() * 144)
            .map_err(|_| Errno::ENOMEM)?;
        for record in &buffer {
            let event = if record.outcome.is_some() {
                SyscallEvent::Exit
            } else {
                SyscallEvent::Enter
            };
            write!(
                text,
                "pid={} tid={} [{:03}] {}.{:09}: {}: nr={}",
                record.pid,
                record.tid,
                cpu,
                record.time.as_secs(),
                record.time.subsec_nanos(),
                event.name(),
                record.number
            )
            .unwrap();
            if let Some(outcome) = record.outcome {
                write!(text, " ret={}", outcome.result_display()).unwrap();
            }
            text.push('\n');
        }
    }
    Ok(text)
}

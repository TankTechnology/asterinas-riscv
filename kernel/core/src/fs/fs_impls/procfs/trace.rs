// SPDX-License-Identifier: MPL-2.0

//! This module offers `/proc/trace`, the tracing interfaces.
//!
//! Linux keeps these files on tracefs, mounted at `/sys/kernel/tracing`. This
//! kernel does not have a tracefs yet, so the same file layout lives under
//! procfs: the names, the read/write semantics and the record format are the
//! ones ftrace uses, which is what matters to a reader or a script; only the
//! mount point differs.
//!
//! ```text
//! /proc/trace/trace                 the buffer, as text (a snapshot)
//! /proc/trace/trace_pipe            the same, emptied when a read finishes
//! /proc/trace/tracing_on            0 / 1, the global switch
//! /proc/trace/available_events      subsystem:event, one per line
//! /proc/trace/trace_marker          write a message into the buffer
//! /proc/trace/events/<sub>/<ev>/enable   per-event switch
//! /proc/trace/events/<sub>/<ev>/format   the event's field format
//! ```

use aster_util::printer::VmPrinter;

use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, InodeType, PerOpenFileOps, StatusFlags, mkmod},
        procfs::template::{
            ListedEntry, ProcDir, ProcDirOps, ProcFile, ProcFileOps, ProcFileOpsByHandle,
            ReaddirEntry, listed_entries_from_table, lookup_child_from_table, visit_listed_entries,
        },
        vfs::inode::{FileOps, Inode},
    },
    prelude::*,
    process::{
        credentials::capabilities::CapSet,
        posix_thread::AsPosixThread,
        signal::{PollHandle, Pollable},
    },
    security::lsm::hooks as lsm_hooks,
    trace::{
        event::{self, TRACING_ON, TraceEvent},
        events::tracing::TRACE_MARKER,
        ring::{self, Record},
    },
};

/// The inode at `/proc/trace`.
pub(super) struct TraceDirOps;

impl TraceDirOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(Self, parent, mkmod!(u+rx))
    }

    const STATIC_ENTRIES: &'static [(
        &'static str,
        InodeType,
        fn(Weak<dyn Inode>) -> Arc<dyn Inode>,
    )] = &[
        ("trace", InodeType::File, |parent| {
            ProcFile::new(TraceFileOps { pipe: false }, parent, mkmod!(u+r))
        }),
        ("trace_pipe", InodeType::File, |parent| {
            ProcFile::new(TraceFileOps { pipe: true }, parent, mkmod!(u+r))
        }),
        ("tracing_on", InodeType::File, |parent| {
            ProcFile::new(TracingOnFileOps, parent, mkmod!(u+rw))
        }),
        ("set_event_pid", InodeType::File, |parent| {
            ProcFile::new(SetEventPidFileOps, parent, mkmod!(u+rw))
        }),
        ("set_event_cpu", InodeType::File, |parent| {
            ProcFile::new(SetEventCpuFileOps, parent, mkmod!(u+rw))
        }),
        ("buffer_slots", InodeType::File, |parent| {
            ProcFile::new(BufferSlotsFileOps, parent, mkmod!(u+rw))
        }),
        ("profile_interval", InodeType::File, |parent| {
            ProcFile::new(ProfileIntervalFileOps, parent, mkmod!(u+rw))
        }),
        ("available_events", InodeType::File, |parent| {
            ProcFile::new(AvailableEventsFileOps, parent, mkmod!(u+r))
        }),
        ("trace_marker", InodeType::File, |parent| {
            ProcFile::new(TraceMarkerFileOps, parent, mkmod!(u+w))
        }),
        ("profile", InodeType::File, |parent| {
            ProcFile::new(ProfileFileOps, parent, mkmod!(u+r))
        }),
        ("bpf", InodeType::File, |parent| {
            ProcFile::new(BpfFileOps, parent, mkmod!(u+r))
        }),
        ("events", InodeType::Dir, |parent| {
            ProcDir::new(EventsDirOps, parent, mkmod!(u+rx))
        }),
    ];
}

impl ProcDirOps for TraceDirOps {
    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        if let Some(child) = lookup_child_from_table(name, Self::STATIC_ENTRIES, |f| {
            (f)(this_dir.this_weak().clone())
        }) {
            return Ok(child);
        }
        return Err(errno!(ENOENT, "the file does not exist"));
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        visit_listed_entries(
            offset,
            listed_entries_from_table(Self::STATIC_ENTRIES),
            visit_fn,
        )
    }
}

/// `/proc/trace/trace` and `trace_pipe`.
struct TraceFileOps {
    /// Empty the buffer once a read reaches its end.
    pipe: bool,
}

impl ProcFileOpsByHandle for TraceFileOps {
    fn open(&self, mode: AccessMode, _flags: StatusFlags) -> Result<Box<dyn PerOpenFileOps>> {
        if mode.is_writable() {
            return Err(errno!(EACCES, "trace snapshots are read-only"));
        }
        check_trace_access()?;
        Ok(Box::new(TraceSnapshot::capture(self.pipe)?))
    }
}

fn check_trace_access() -> Result<()> {
    lsm_hooks::check_global_capability(
        current_thread!().as_posix_thread().unwrap(),
        CapSet::SYS_ADMIN,
    )
}

/// `/proc/trace/set_event_pid`: record only one process's events.
///
/// `0` restores the default, where every process is recorded. This is what
/// makes the trace cheap on a busy system: leaving the events on with a pid
/// filter costs one relaxed load and a compare per system call for everyone
/// else.
struct SetEventPidFileOps;

impl ProcFileOps for SetEventPidFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", crate::trace::pid_filter())?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let text = read_user_text(reader, 32)?;
        let pid = text
            .trim()
            .parse::<u32>()
            .map_err(|_| errno!(EINVAL, "write a process id, or 0 for every process"))?;
        crate::trace::set_pid_filter(pid);
        Ok(text.len())
    }
}

/// `/proc/trace/set_event_cpu`: record only the listed CPUs.
///
/// The accepted spellings are `all`, a single CPU (`2`), a range (`0-3`), or a
/// comma-separated list of those (`0,2-3`). An empty CPU set is rejected: a
/// ring that can never record looks exactly like a broken one.
struct SetEventCpuFileOps;

impl ProcFileOps for SetEventCpuFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", render_cpu_filter(ring::cpu_filter()))?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let text = read_user_text(reader, 128)?;
        let mask = parse_cpu_filter(text.trim()).ok_or_else(|| {
            errno!(
                EINVAL,
                "write `all`, a CPU number, a range, or a comma-separated list",
            )
        })?;
        ring::set_cpu_filter(mask);
        Ok(text.len())
    }
}

/// `/proc/trace/buffer_slots`: how many records each CPU keeps.
///
/// The storage is allocated up to [`ring::RING_SLOTS`]; this file selects the
/// live window below that. Shrinking drops the oldest records the next time a
/// reader looks; growing exposes records that are still in the storage, which
/// is why the value is clamped instead of reallocated.
struct BufferSlotsFileOps;

impl ProcFileOps for BufferSlotsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", ring::live_slots())?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let text = read_user_text(reader, 32)?;
        let slots = text
            .trim()
            .parse::<usize>()
            .map_err(|_| errno!(EINVAL, "write the number of records per CPU"))?;
        ring::set_live_slots(slots);
        Ok(text.len())
    }
}

/// `/proc/trace/profile_interval`: timer ticks between profiler samples.
struct ProfileIntervalFileOps;

impl ProcFileOps for ProfileIntervalFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", crate::trace::profile::sample_interval())?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let text = read_user_text(reader, 32)?;
        let interval = text
            .trim()
            .parse::<u32>()
            .map_err(|_| errno!(EINVAL, "write the number of timer ticks between samples"))?;
        crate::trace::profile::set_sample_interval(interval);
        Ok(text.len())
    }
}

/// Parses `all`, `N`, `A-B`, or a comma-separated list of those into a mask.
fn parse_cpu_filter(text: &str) -> Option<u64> {
    if text.eq_ignore_ascii_case("all") {
        return Some(u64::MAX);
    }
    if text.is_empty() {
        return None;
    }

    let mut mask = 0u64;
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        let (start, end) = match part.split_once('-') {
            Some((start, end)) => (start.trim(), end.trim()),
            None => (part, part),
        };
        let start = start.parse::<usize>().ok()?;
        let end = end.parse::<usize>().ok()?;
        if start > end || end >= ring::MAX_CPUS {
            return None;
        }
        for cpu in start..=end {
            mask |= 1u64 << cpu;
        }
    }
    (mask != 0).then_some(mask)
}

/// Renders a CPU mask back into the spelling `parse_cpu_filter` accepts.
fn render_cpu_filter(mask: u64) -> String {
    let mask = mask & ((1u64 << ring::MAX_CPUS) - 1);
    if mask == 0 {
        return String::from("none");
    }
    if mask == (1u64 << ring::MAX_CPUS) - 1 {
        return String::from("all");
    }

    let mut ranges = Vec::new();
    let mut cpu = 0usize;
    while cpu < ring::MAX_CPUS {
        if mask & (1u64 << cpu) == 0 {
            cpu += 1;
            continue;
        }
        let start = cpu;
        while cpu + 1 < ring::MAX_CPUS && mask & (1u64 << (cpu + 1)) != 0 {
            cpu += 1;
        }
        if start == cpu {
            ranges.push(alloc::format!("{start}"));
        } else {
            ranges.push(alloc::format!("{start}-{cpu}"));
        }
        cpu += 1;
    }
    ranges.join(",")
}

/// `/proc/trace/tracing_on`.
struct TracingOnFileOps;

impl ProcFileOps for TracingOnFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        let on = TRACING_ON.load(core::sync::atomic::Ordering::Relaxed);
        writeln!(printer, "{}", if on { 1 } else { 0 })?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let text = read_user_text(reader, 16)?;
        match text.trim() {
            "0" => TRACING_ON.store(false, core::sync::atomic::Ordering::Relaxed),
            "1" => TRACING_ON.store(true, core::sync::atomic::Ordering::Relaxed),
            _ => return Err(errno!(EINVAL, "write 0 or 1")),
        }
        Ok(text.len())
    }
}

/// `/proc/trace/trace_marker`: write a message into the buffer.
struct TraceMarkerFileOps;

impl ProcFileOps for TraceMarkerFileOps {
    fn read_at(&self, _offset: usize, _writer: &mut VmWriter) -> Result<usize> {
        return Err(errno!(EPERM, "trace_marker is write-only"));
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let text = read_user_text(reader, 512)?;
        let message = text.trim_end_matches('\n');
        // The marker is a plain message: the process and thread ids are the
        // ones writing the file. Like every other record it obeys the global
        // switch -- `tracing_on = 0` means the buffer takes nothing -- but it
        // needs no per-event enable: that is what `trace_marker` is for.
        if TRACING_ON.load(core::sync::atomic::Ordering::Relaxed) {
            let (pid, tid) = current_ids();
            ring::push(TRACE_MARKER.id(), pid, tid, message.as_bytes());
        }
        Ok(text.len())
    }
}

/// `/proc/trace/profile`: a histogram of the samples in the ring.
struct ProfileFileOps;

impl ProcFileOps for ProfileFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        crate::trace::profile::render_histogram(offset, writer)
    }
}

/// `/proc/trace/bpf`: the programs attached to trace events.
struct BpfFileOps;

impl ProcFileOps for BpfFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        crate::bpf::attach::render(&mut printer)
            .map_err(|_| errno!(EIO, "failed to render the bpf table"))?;
        Ok(printer.bytes_written())
    }
}

/// `/proc/trace/available_events`.
struct AvailableEventsFileOps;
impl ProcFileOps for AvailableEventsFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        for event in event::all_events() {
            writeln!(printer, "{}:{}", event.subsystem(), event.name())?;
        }
        Ok(printer.bytes_written())
    }
}

/// `/proc/trace/events`.
struct EventsDirOps;

impl ProcDirOps for EventsDirOps {
    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        if event::subsystems().contains(&name) {
            // The subsystem name outlives the inode: it comes from the
            // event registry, which is static.
            let subsystem = event::subsystems()
                .iter()
                .copied()
                .find(|candidate| *candidate == name)
                .unwrap();
            return Ok(ProcDir::new(
                SubsystemDirOps { subsystem },
                this_dir.this_weak().clone(),
                mkmod!(u+rx),
            ));
        }
        return Err(errno!(ENOENT, "no such subsystem"));
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        let entries = event::subsystems()
            .iter()
            .map(|name| ListedEntry::new(*name, InodeType::Dir));
        visit_listed_entries(offset, entries, visit_fn)
    }
}

/// `/proc/trace/events/<subsystem>`.
struct SubsystemDirOps {
    subsystem: &'static str,
}

impl ProcDirOps for SubsystemDirOps {
    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        let event = event::event_named(self.subsystem, name)
            .ok_or_else(|| errno!(ENOENT, "no such event"))?;
        Ok(ProcDir::new(
            EventDirOps { event },
            this_dir.this_weak().clone(),
            mkmod!(u+rx),
        ))
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        let entries = event::events_of(self.subsystem)
            .map(|event| ListedEntry::new(event.name(), InodeType::Dir));
        visit_listed_entries(offset, entries, visit_fn)
    }
}

/// `/proc/trace/events/<subsystem>/<event>`.
struct EventDirOps {
    event: &'static TraceEvent,
}

impl ProcDirOps for EventDirOps {
    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        let parent = this_dir.this_weak().clone();
        match name {
            "enable" => Ok(ProcFile::new(
                EnableFileOps { event: self.event },
                parent,
                mkmod!(u+rw),
            )),
            "format" => Ok(ProcFile::new(
                FormatFileOps { event: self.event },
                parent,
                mkmod!(u+r),
            )),
            _ => return Err(errno!(ENOENT, "the file does not exist")),
        }
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        const ENTRIES: &[(&str, InodeType)] =
            &[("enable", InodeType::File), ("format", InodeType::File)];
        visit_listed_entries(
            offset,
            ENTRIES
                .iter()
                .map(|(name, type_)| ListedEntry::new(*name, *type_)),
            visit_fn,
        )
    }
}

/// `/proc/trace/events/<subsystem>/<event>/enable`.
struct EnableFileOps {
    event: &'static TraceEvent,
}

impl ProcFileOps for EnableFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "{}", if self.event.enabled_flag() { 1 } else { 0 })?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        let text = read_user_text(reader, 16)?;
        match text.trim() {
            "0" => self.event.set_enabled(false),
            "1" => self.event.set_enabled(true),
            _ => return Err(errno!(EINVAL, "write 0 or 1")),
        }
        Ok(text.len())
    }
}

/// `/proc/trace/events/<subsystem>/<event>/format`.
struct FormatFileOps {
    event: &'static TraceEvent,
}

impl ProcFileOps for FormatFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(printer, "name: {}", self.event.name())?;
        writeln!(printer, "ID: {}", self.event.id())?;
        writeln!(printer, "format:")?;
        writeln!(printer, "\t{}", self.event.format())?;
        Ok(printer.bytes_written())
    }
}

/// Reads up to `limit` bytes of a write into a string, tolerating garbage.
fn read_user_text(reader: &mut VmReader, limit: usize) -> Result<String> {
    let mut buffer = [0u8; 512];
    let limit = limit.min(buffer.len());
    let mut text = String::new();
    let mut consumed = 0;
    while consumed < limit {
        let read = reader
            .read_fallible(&mut VmWriter::from(&mut buffer[..]))
            .map_err(|(err, _)| err)?;
        if read == 0 {
            break;
        }
        text.push_str(core::str::from_utf8(&buffer[..read]).unwrap_or(""));
        consumed += read;
    }
    Ok(text)
}

/// The writing thread's process and thread ids, as the trace records show them.
fn current_ids() -> (u32, u32) {
    let process = current!();
    let thread = current_thread!();
    let tid = thread
        .as_posix_thread()
        .map(|posix_thread| posix_thread.tid())
        .unwrap_or(process.pid());
    (process.pid(), tid)
}

/// Each open pins its formatted bytes, even if a producer wraps the ring.
/// Use page-sized allocations so that a full ring needs no contiguous multi-MiB buffer.
struct TraceSnapshot {
    pages: Vec<Vec<u8>>,
    len: usize,
    pipe: Option<PipeCursor>,
}

struct PipeCursor {
    bounds: [u64; ring::MAX_CPUS],
    prefix: Mutex<usize>,
}

impl TraceSnapshot {
    fn capture(pipe: bool) -> Result<Self> {
        let bounds = ring::heads();
        let mut snapshot = Self {
            pages: Vec::new(),
            len: 0,
            pipe: pipe.then(|| PipeCursor {
                bounds,
                prefix: Mutex::new(0),
            }),
        };
        snapshot.append(b"# tracer: nop\n")?;
        let mut result = Ok(());
        ring::for_each_record_bounded(
            |record| {
                let mut line = LineBuf::new();
                result = format_record(&mut line, &record)
                    .map_err(|_| errno!(EIO, "cannot format trace record"))
                    .and_then(|_| snapshot.append(line.as_bytes()));
                result.is_ok()
            },
            bounds,
        );
        result?;
        Ok(snapshot)
    }

    fn append(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            if self.len % PAGE_SIZE == 0 {
                self.pages.try_reserve(1).map_err(|_| Errno::ENOMEM)?;
                let mut page = Vec::new();
                page.try_reserve_exact(PAGE_SIZE)
                    .map_err(|_| Errno::ENOMEM)?;
                self.pages.push(page);
            }
            let page = self.pages.last_mut().unwrap();
            let take = bytes.len().min(PAGE_SIZE - page.len());
            page.extend_from_slice(&bytes[..take]);
            self.len += take;
            bytes = &bytes[take..];
        }
        Ok(())
    }
}

impl Pollable for TraceSnapshot {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::RDNORM)
    }
}

impl PerOpenFileOps for TraceSnapshot {
    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }

    fn seek_end(&self) -> Result<Option<usize>> {
        Ok(Some(self.len))
    }
}

impl FileOps for TraceSnapshot {
    fn read_at(&self, offset: usize, writer: &mut VmWriter, _flags: StatusFlags) -> Result<usize> {
        // A descriptor can be inherited by a task that dropped privileges.
        check_trace_access()?;
        let mut pos = offset;
        while pos < self.len && writer.avail() > 0 {
            let page = &self.pages[pos / PAGE_SIZE];
            let mut reader = VmReader::from(&page[pos % PAGE_SIZE..]);
            match writer.write_fallible(&mut reader) {
                Ok(n) => pos += n,
                Err((err, n)) => {
                    pos += n;
                    if pos == offset {
                        return Err(err.into());
                    }
                    break;
                }
            }
        }

        // A short read, a seek to EOF or a read of just the tail cannot
        // discard data. Copies into user memory take place outside the lock.
        if let Some(pipe) = &self.pipe {
            let mut prefix = pipe.prefix.lock();
            if offset <= *prefix && pos > *prefix {
                *prefix = pos;
                if pos == self.len {
                    ring::consume_through(pipe.bounds);
                }
            }
        }
        Ok(pos - offset)
    }

    fn write_at(
        &self,
        _offset: usize,
        _reader: &mut VmReader,
        _flags: StatusFlags,
    ) -> Result<usize> {
        Err(errno!(EBADF, "trace snapshots are read-only"))
    }
}

/// A line-sized formatting buffer.
struct LineBuf {
    buf: [u8; 192],
    len: usize,
}

impl LineBuf {
    fn new() -> Self {
        Self {
            buf: [0; 192],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl core::fmt::Write for LineBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let take = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

fn format_record(line: &mut LineBuf, record: &Record<'_>) -> core::fmt::Result {
    use core::fmt::Write;

    let (subsystem, name) = event::event_by_id(record.event)
        .map(|event| (event.subsystem(), event.name()))
        .unwrap_or(("unknown", "unknown"));
    write!(
        line,
        "{:>5}.{:06} [{:>3}] {}/{} {}:{}: ",
        record.timestamp.as_secs(),
        record.timestamp.subsec_micros(),
        record.cpu,
        record.pid,
        record.tid,
        subsystem,
        name,
    )?;

    if record.event == crate::trace::events::profile::SAMPLE.id() {
        match crate::trace::profile::decode(record.data) {
            Some((pc, true)) => write!(line, "pc={:#x} user\n", pc),
            Some((pc, false)) => match crate::trace::kallsyms::lookup_with_offset(pc) {
                Some((symbol, 0)) => write!(line, "pc={}\n", symbol),
                Some((symbol, offset)) => write!(line, "pc={}+{:#x}\n", symbol, offset),
                None => write!(line, "pc={:#x}\n", pc),
            },
            None => write!(line, "<short sample>\n"),
        }
    } else {
        let payload = core::str::from_utf8(record.data).unwrap_or("<bytes>");
        write!(line, "{}\n", payload.trim_end_matches('\n'))
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn cpu_filter_accepts_linux_like_lists() {
        assert_eq!(parse_cpu_filter("all"), Some(u64::MAX));
        assert_eq!(parse_cpu_filter("0"), Some(0b1));
        assert_eq!(parse_cpu_filter("1"), Some(0b10));
        assert_eq!(parse_cpu_filter("0-2"), Some(0b111));
        assert_eq!(parse_cpu_filter("0,2-3"), Some(0b1101));
        assert_eq!(parse_cpu_filter(" 1 , 3 "), Some(0b1010));

        assert_eq!(parse_cpu_filter(""), None, "an empty set is not a filter");
        assert_eq!(parse_cpu_filter("all,0"), None);
        assert_eq!(parse_cpu_filter("3-1"), None);
        assert_eq!(
            parse_cpu_filter(&ring::MAX_CPUS.to_string()),
            None,
            "there is no ring for this CPU"
        );
        assert_eq!(parse_cpu_filter("x"), None);
    }

    #[ktest]
    fn cpu_filter_round_trips() {
        let full = (1u64 << ring::MAX_CPUS) - 1;
        assert_eq!(render_cpu_filter(full), "all");
        assert_eq!(render_cpu_filter(0), "none");
        assert_eq!(render_cpu_filter(0b0001), "0");
        assert_eq!(render_cpu_filter(0b0101), "0,2");
        assert_eq!(render_cpu_filter(0b1110), "1-3");

        for mask in [0b1, 0b11, 0b101, 0b1111, full] {
            let rendered = render_cpu_filter(mask);
            let parsed = parse_cpu_filter(&rendered).expect("the rendered form parses");
            assert_eq!(parsed & full, mask & full, "mask {mask:#x} via {rendered}");
        }
    }
}

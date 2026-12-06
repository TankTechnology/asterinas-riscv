// SPDX-License-Identifier: MPL-2.0

//! Verified scalar programs for syscall raw tracepoints and netlink filters.

use core::{
    fmt::Display,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use super::{MapCharge, allocate_zeroed, read_attr, read_user, u32_at, u64_at, write_user};
use crate::{
    events::IoEvents,
    fs::{
        file::{AccessMode, FileCommon, FileLike, StatusFlags, file_table::FdFlags},
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    trace::SyscallEvent,
};

pub(super) const PROG_LOAD: u64 = 5;
pub(super) const PROG_TEST_RUN: u64 = 10;
pub(super) const RAW_TRACEPOINT_OPEN: u64 = 17;

const SOCKET_FILTER: u32 = 1;
const RAW_TRACEPOINT: u32 = 17;
const MAX_INSNS: usize = 128;
const REGISTERS: usize = 10;
const MAX_LINKS: usize = 4;
const EMPTY_LINKS: [Option<Arc<Program>>; MAX_LINKS] = [const { None }; MAX_LINKS];
static LINKS: [SpinLock<[Option<Arc<Program>>; MAX_LINKS]>; 2] =
    [const { SpinLock::new(EMPTY_LINKS) }; 2];
static ACTIVE: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

pub(super) fn command(cmd: u64, address: u64, size: u64, ctx: &Context) -> Result<isize> {
    match cmd {
        RAW_TRACEPOINT_OPEN => return Link::open(address, size, ctx),
        PROG_TEST_RUN => return test_run(address, size, ctx),
        PROG_LOAD => (),
        _ => return_errno!(Errno::ENOSYS),
    }
    let file = Program::load(address, size, ctx)?;
    let file_table = ctx.thread_local.borrow_file_table();
    let fd = file_table.unwrap().write().insert(file, FdFlags::CLOEXEC)?;
    Ok(fd.into())
}

#[inline]
pub(crate) fn run(event: SyscallEvent, value: u64, ctx: &Context) {
    let index = usize::from(event.id()) - 1;
    if ACTIVE[index].load(Ordering::Acquire) == 0 {
        return;
    }
    let pid_tgid = (u64::from(ctx.process.pid()) << 32) | u64::from(ctx.posix_thread.tid());
    // Retain each program independently of a concurrent close of its link.
    let programs = LINKS[index].lock().clone();
    for program in programs.iter().flatten() {
        let result = program.execute(value, pid_tgid, &[]);
        program.record_run(result);
    }
}

pub(crate) struct Program {
    common: FileCommon,
    kind: u32,
    code: Vec<Instruction>,
    run_count: AtomicU64,
    last_result: AtomicU64,
    _charge: MapCharge,
}

impl Program {
    fn load(address: u64, size: u64, ctx: &Context) -> Result<Arc<Self>> {
        let attr = read_attr::<PROG_LOAD, 24>(ctx, address, size)?;
        let kind = u32_at(&attr, 0);
        if !matches!(kind, RAW_TRACEPOINT | SOCKET_FILTER) {
            return_errno!(Errno::EOPNOTSUPP);
        }
        let len = u32_at(&attr, 4) as usize;
        if len == 0 || len > MAX_INSNS {
            return_errno!(Errno::E2BIG);
        }
        // Accept a readable, NUL-terminated license string.
        let license = u64_at(&attr, 16) as Vaddr;
        ctx.user_space().read_cstring(license, 128)?;
        let charge = MapCharge::new(len * size_of::<Instruction>())?;
        let mut bytes = allocate_zeroed(len * 8)?;
        read_user(ctx, u64_at(&attr, 8), &mut bytes)?;
        Ok(Arc::new(Self {
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "anon_inode:bpf-prog".to_string()),
                StatusFlags::empty(),
            ),
            kind,
            code: verify(&bytes, kind)?,
            run_count: AtomicU64::new(0),
            last_result: AtomicU64::new(0),
            _charge: charge,
        }))
    }

    /// Executes an attached socket filter against a kernel packet buffer.
    pub(crate) fn filter_packet(&self, packet: &[u8]) -> u32 {
        let result = self.execute(packet.len() as u64, 0, packet) as u32;
        self.record_run(u64::from(result));
        result
    }

    fn record_run(&self, result: u64) {
        self.last_result.store(result, Ordering::Relaxed);
        self.run_count.fetch_add(1, Ordering::Relaxed);
    }

    fn execute(&self, event_value: u64, pid_tgid: u64, packet: &[u8]) -> u64 {
        let mut regs = [0u64; REGISTERS];
        let mut pc = 0;
        while let Some(instruction) = self.code.get(pc) {
            pc += 1;
            match *instruction {
                Instruction::MovImm(dst, imm) => regs[dst] = imm,
                Instruction::MovReg(dst, src) => regs[dst] = regs[src],
                Instruction::AddImm(dst, imm) => regs[dst] = regs[dst].wrapping_add(imm),
                Instruction::LoadContext(dst, _) => regs[dst] = event_value,
                Instruction::SaveSocketContext => (),
                Instruction::LoadPacket(offset, width) => {
                    let Some(bytes) = packet.get(offset..offset + width) else {
                        return 0;
                    };
                    regs[2..=5].fill(0);
                    regs[0] = bytes
                        .iter()
                        .fold(0, |value, &byte| (value << 8) | u64::from(byte));
                }
                Instruction::CurrentPidTgid => {
                    regs[0] = pid_tgid;
                    regs[2..=5].fill(0);
                }
                Instruction::JumpEq(dst, imm, offset) if regs[dst] == imm => pc += offset,
                Instruction::JumpNe(dst, imm, offset) if regs[dst] != imm => pc += offset,
                Instruction::JumpEq(..) | Instruction::JumpNe(..) => {}
                Instruction::Exit => return regs[0],
            }
        }
        // The verifier prevents reachable fallthrough.
        0
    }
}

#[derive(Clone, Copy)]
enum Instruction {
    MovImm(usize, u64),
    MovReg(usize, usize),
    AddImm(usize, u64),
    LoadContext(usize, usize),
    SaveSocketContext,
    LoadPacket(usize, usize),
    CurrentPidTgid,
    JumpEq(usize, u64, usize),
    JumpNe(usize, u64, usize),
    Exit,
}

fn verify(bytes: &[u8], kind: u32) -> Result<Vec<Instruction>> {
    let len = bytes.len() / 8;
    let invalid = || Error::with_message(Errno::EINVAL, "unsupported bpf instruction or encoding");
    let mut code = Vec::new();
    code.try_reserve_exact(len).map_err(|_| Errno::ENOMEM)?;
    for bytes in bytes.chunks_exact(8) {
        let (dst, src) = if cfg!(target_endian = "little") {
            (bytes[1] & 15, bytes[1] >> 4)
        } else {
            (bytes[1] >> 4, bytes[1] & 15)
        };
        let (dst, src) = (usize::from(dst), usize::from(src));
        if dst >= REGISTERS || src >= REGISTERS {
            return Err(invalid());
        }
        let off = i16::from_ne_bytes([bytes[2], bytes[3]]);
        let imm = i32::from_ne_bytes(bytes[4..8].try_into().unwrap()) as i64 as u64;
        // Context registers never participate in scalar operations. Legacy
        // packet loads require the socket context saved in R6.
        let scalar = |reg| reg != 1 && (kind != SOCKET_FILTER || reg != 6);
        let insn = match (bytes[0], dst, src, off, imm) {
            (0xb7, dst, 0, 0, imm) if scalar(dst) => Instruction::MovImm(dst, imm),
            (0xbf, 6, 1, 0, 0) if kind == SOCKET_FILTER => Instruction::SaveSocketContext,
            (0xbf, dst, src, 0, 0) if scalar(dst) && scalar(src) => Instruction::MovReg(dst, src),
            (0x07, dst, 0, 0, imm) if scalar(dst) => Instruction::AddImm(dst, imm),
            (0x79, dst, 1, 8, 0) if kind == RAW_TRACEPOINT && scalar(dst) => {
                Instruction::LoadContext(dst, 1)
            }
            (0x61, dst, src @ (1 | 6), 0, 0) if kind == SOCKET_FILTER && scalar(dst) => {
                Instruction::LoadContext(dst, src)
            }
            (op @ (0x20 | 0x28 | 0x30), 0, 0, 0, imm)
                if kind == SOCKET_FILTER && imm <= i32::MAX as u64 =>
            {
                let width = match op {
                    0x20 => 4,
                    0x28 => 2,
                    _ => 1,
                };
                Instruction::LoadPacket(imm as usize, width)
            }
            (0x85, 0, 0, 0, 14) if kind == RAW_TRACEPOINT => Instruction::CurrentPidTgid,
            (0x15, dst, 0, off, imm) if scalar(dst) && off > 0 => {
                Instruction::JumpEq(dst, imm, off as usize)
            }
            (0x55, dst, 0, off, imm) if scalar(dst) && off > 0 => {
                Instruction::JumpNe(dst, imm, off as usize)
            }
            (0x95, 0, 0, 0, 0) => Instruction::Exit,
            _ => return Err(invalid()),
        };
        code.push(insn);
    }
    verify_flow(&code)?;
    Ok(code)
}

fn verify_flow(code: &[Instruction]) -> Result<()> {
    let mut incoming = [None; MAX_INSNS];
    incoming[0] = Some(1u16 << 1);
    for (pc, insn) in code.iter().enumerate() {
        let Some(mut initialized) = incoming[pc] else {
            continue;
        };
        let required = match *insn {
            Instruction::MovReg(_, src)
            | Instruction::AddImm(src, _)
            | Instruction::JumpEq(src, ..)
            | Instruction::JumpNe(src, ..) => 1 << src,
            Instruction::Exit => 1,
            Instruction::LoadContext(_, src) => 1 << src,
            Instruction::SaveSocketContext => 1 << 1,
            Instruction::LoadPacket(..) => 1 << 6,
            _ => 0,
        };
        if initialized & required != required {
            return_errno_with_message!(Errno::EACCES, "bpf reads an uninitialized register");
        }
        match *insn {
            Instruction::Exit => continue,
            Instruction::MovReg(dst, _)
            | Instruction::MovImm(dst, _)
            | Instruction::LoadContext(dst, _) => {
                initialized |= 1 << dst;
            }
            Instruction::SaveSocketContext => initialized |= 1 << 6,
            Instruction::LoadPacket(..) => {
                initialized &= !0b0011_1110;
                initialized |= 1;
            }
            Instruction::CurrentPidTgid => {
                initialized &= !0b0011_1110;
                initialized |= 1;
            }
            Instruction::JumpEq(_, _, offset) | Instruction::JumpNe(_, _, offset) => {
                merge(&mut incoming[..code.len()], pc + 1 + offset, initialized)?;
            }
            Instruction::AddImm(..) => {}
        }
        merge(&mut incoming[..code.len()], pc + 1, initialized)?;
    }
    Ok(())
}

fn merge(states: &mut [Option<u16>], pc: usize, initialized: u16) -> Result<()> {
    let state = states.get_mut(pc).ok_or(Error::with_message(
        Errno::EINVAL,
        "bpf control flow leaves the program",
    ))?;
    *state = Some(state.map_or(initialized, |previous| previous & initialized));
    Ok(())
}

impl Debug for Program {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BpfProgram")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

fn program_from_fd(ctx: &Context, fd: super::RawFileDesc) -> Result<Arc<Program>> {
    let file = {
        let mut table = ctx.thread_local.borrow_file_table_mut();
        super::get_file_fast!(&mut table, fd.try_into()?).into_owned()
    };
    let file: Arc<dyn Any + Send + Sync> = file;
    file.downcast::<Program>().map_err(|_| Errno::EINVAL.into())
}

pub(crate) fn socket_filter_from_fd(ctx: &Context, fd: super::RawFileDesc) -> Result<Arc<Program>> {
    let program = program_from_fd(ctx, fd)?;
    if program.kind != SOCKET_FILTER {
        return_errno!(Errno::EINVAL);
    }
    Ok(program)
}

fn test_run(address: u64, size: u64, ctx: &Context) -> Result<isize> {
    let attr = read_attr::<PROG_TEST_RUN, 40>(ctx, address, size)?;
    let program = socket_filter_from_fd(ctx, u32_at(&attr, 0) as super::RawFileDesc)?;
    let len = u32_at(&attr, 8) as usize;
    if len > PAGE_SIZE || u32_at(&attr, 32) > 1 || u64_at(&attr, 24) != 0 || u32_at(&attr, 12) != 0
    {
        return_errno!(Errno::EOPNOTSUPP);
    }
    let mut packet = allocate_zeroed(len)?;
    read_user(ctx, u64_at(&attr, 16), &mut packet)?;
    let started = aster_time::read_monotonic_time();
    let result = program.execute(packet.len() as u64, 0, &packet) as u32;
    let elapsed = aster_time::read_monotonic_time().saturating_sub(started);
    let duration = elapsed.as_nanos().min(u32::MAX as u128) as u32;
    let retval = address.checked_add(4).ok_or(Errno::EFAULT)?;
    let duration_address = address.checked_add(36).ok_or(Errno::EFAULT)?;
    write_user(ctx, retval, &result.to_ne_bytes())?;
    write_user(ctx, duration_address, &duration.to_ne_bytes())?;
    Ok(0)
}

struct Link {
    common: FileCommon,
    event: usize,
    slot: AtomicUsize,
}

impl Link {
    fn open(address: u64, size: u64, ctx: &Context) -> Result<isize> {
        let attr = read_attr::<RAW_TRACEPOINT_OPEN, 16>(ctx, address, size)?;
        if u32_at(&attr, 12) != 0 {
            return_errno!(Errno::EINVAL);
        }
        let name = ctx
            .user_space()
            .read_cstring(u64_at(&attr, 0) as Vaddr, 32)?;
        let event = match name.as_bytes() {
            b"sys_enter" => 0,
            b"sys_exit" => 1,
            _ => return_errno!(Errno::ENOENT),
        };
        let program = program_from_fd(ctx, u32_at(&attr, 8) as super::RawFileDesc)?;
        if program.kind != RAW_TRACEPOINT {
            return_errno!(Errno::EINVAL);
        }
        let common = FileCommon::new(
            AnonInodeFs::new_path(|_| "anon_inode:bpf-link".to_string()),
            StatusFlags::empty(),
        );
        let link = Arc::new(Self {
            common,
            event,
            slot: AtomicUsize::new(MAX_LINKS),
        });
        let table_ref = ctx.thread_local.borrow_file_table();
        let mut table = table_ref.unwrap().write();
        let mut slots = LINKS[event].lock();
        let slot = slots
            .iter()
            .position(Option::is_none)
            .ok_or(Errno::ENOSPC)?;
        // No program can run on behalf of this link until the FD is installed.
        let fd = table.insert(link.clone(), FdFlags::CLOEXEC)?;
        link.slot.store(slot, Ordering::Relaxed);
        slots[slot] = Some(program);
        ACTIVE[event].fetch_add(1, Ordering::Release);
        Ok(fd.into())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let slot = *self.slot.get_mut();
        if slot == MAX_LINKS {
            return;
        }
        let old = {
            let mut slots = LINKS[self.event].lock();
            ACTIVE[self.event].fetch_sub(1, Ordering::Release);
            slots[slot].take()
        };
        drop(old);
    }
}

impl Pollable for Program {
    fn poll(&self, _: IoEvents, _: Option<&mut PollHandle>) -> IoEvents {
        IoEvents::ERR
    }
}

impl FileLike for Program {
    fn access_mode(&self) -> AccessMode {
        AccessMode::O_RDONLY
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _: FdFlags) -> Box<dyn Display> {
        Box::new(alloc::format!(
            "prog_type:\t{}\nrun_cnt:\t{}\nlast_result:\t{}\n",
            self.kind,
            self.run_count.load(Ordering::Relaxed),
            self.last_result.load(Ordering::Relaxed),
        ))
    }
}

impl Pollable for Link {
    fn poll(&self, _: IoEvents, _: Option<&mut PollHandle>) -> IoEvents {
        IoEvents::ERR
    }
}

impl FileLike for Link {
    fn access_mode(&self) -> AccessMode {
        AccessMode::O_RDONLY
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, _: FdFlags) -> Box<dyn Display> {
        Box::new(alloc::format!("raw_tracepoint:\t{}\n", self.event))
    }
}

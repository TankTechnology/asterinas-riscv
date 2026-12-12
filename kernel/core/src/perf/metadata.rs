// SPDX-License-Identifier: MPL-2.0

//! Process-context fork, exit, exec and executable mapping records for perf.
//!
//! Record construction may allocate or resolve paths, so it never runs in a
//! timer interrupt. An inactive recorder costs one atomic test at each hook.

use core::ops::Range;

use super::sampling;
use crate::{
    prelude::*,
    process::posix_thread::PosixThread,
    vm::{
        perms::VmPerms,
        vmar::{VMAR_CAP_ADDR, VMAR_LOWEST_ADDR},
    },
};

pub(super) const MMAP: u64 = 1 << 8;
pub(super) const COMM: u64 = 1 << 9;
pub(super) const TASK: u64 = 1 << 13;
pub(super) const MMAP2: u64 = 1 << 23;
pub(crate) const FLAGS: u64 = MMAP | COMM | TASK | MMAP2;

pub(crate) fn active() -> bool {
    sampling::metadata_active()
}

pub(crate) fn fork(parent: &PosixThread, child: &PosixThread) {
    if !active() {
        return;
    }
    let pid = child.process().pid();
    let tid = child.tid();
    let body = [
        u64::from(pid) | (u64::from(parent.process().pid()) << 32),
        u64::from(tid) | (u64::from(parent.tid()) << 32),
        super::wall_ns(),
    ];
    sampling::metadata_record(7, 0, TASK, pid, tid, &body, None);
}

pub(crate) fn exit(ctx: &Context) {
    if !active() {
        return;
    }
    let pid = ctx.process.pid();
    let tid = ctx.posix_thread.tid();
    let body = [
        u64::from(pid) | (u64::from(ctx.process.parent().pid()) << 32),
        u64::from(tid) | (u64::from(ctx.process.parent().pid()) << 32),
        super::wall_ns(),
    ];
    sampling::metadata_record(4, 0, TASK, pid, tid, &body, None);
}

pub(crate) fn exec(ctx: &Context) {
    if !active() {
        return;
    }
    let pid = ctx.process.pid();
    let tid = ctx.posix_thread.tid();
    let name = ctx
        .posix_thread
        .thread_name()
        .lock()
        .as_cstr()
        .to_string_lossy()
        .into_owned();
    sampling::metadata_record(
        3,
        1 << 13,
        COMM,
        pid,
        tid,
        &[u64::from(pid) | (u64::from(tid) << 32)],
        Some(&name),
    );
    mappings(ctx, VMAR_LOWEST_ADDR..VMAR_CAP_ADDR);
}

pub(crate) fn mappings(ctx: &Context, range: Range<usize>) {
    if !active() {
        return;
    }
    let pid = ctx.process.pid();
    let tid = ctx.posix_thread.tid();
    let mut records = Vec::new();
    {
        let fs = ctx.posix_thread.read_fs();
        let Some(fs) = fs.as_ref() else {
            return;
        };
        let resolver = fs.resolver().read();
        let space = ctx.user_space();
        let vmar = space.vmar();
        let query = vmar.query(range);
        for mapping in query.iter().filter(|m| m.perms().contains(VmPerms::EXEC)) {
            let Some((file, offset, shared)) = mapping.file_mapping_info() else {
                continue;
            };
            records.push((
                mapping.map_to_addr() as u64,
                mapping.map_size() as u64,
                offset as u64,
                file.path().inode().ino(),
                mapping.perms().bits() & 7,
                if shared { 1u32 } else { 2u32 },
                resolver.make_abs_path(file.path()).into_string(),
            ));
        }
    }
    for (addr, len, offset, inode, prot, flags, name) in records {
        // MMAP2 carries the inode and protection fields. Device/generation
        // values are zero when unavailable, rather than inventing identities.
        let task = u64::from(pid) | (u64::from(tid) << 32);
        sampling::metadata_record(
            10,
            2,
            MMAP2,
            pid,
            tid,
            &[
                task,
                addr,
                len,
                offset,
                0,
                inode,
                0,
                u64::from(prot) | (u64::from(flags) << 32),
            ],
            Some(&name),
        );
        // Old clients ask for MMAP without MMAP2. The emitter selects only
        // those clients, so a client never sees both versions of a mapping.
        sampling::metadata_record(
            1,
            2,
            MMAP,
            pid,
            tid,
            &[task, addr, len, offset],
            Some(&name),
        );
    }
}

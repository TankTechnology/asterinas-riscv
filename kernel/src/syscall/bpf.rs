// SPDX-License-Identifier: MPL-2.0

//! The userspace control plane for a bounded subset of eBPF.

mod program;
use core::{
    fmt::Display,
    sync::atomic::{AtomicUsize, Ordering},
};

use ostd::cpu::num_cpus;
pub(crate) use program::{Program, run as run_programs, socket_filter_from_fd};

use super::SyscallReturn;
use crate::{
    events::IoEvents,
    fs::{
        file::{
            AccessMode, CreationFlags, FileCommon, FileLike, StatusFlags,
            file_table::{FdFlags, RawFileDesc, get_file_fast},
        },
        pseudofs::AnonInodeFs,
    },
    prelude::*,
    process::{
        UserNamespace,
        credentials::capabilities::CapSet,
        signal::{PollHandle, Pollable},
    },
    security::lsm::hooks as lsm_hooks,
};

const MAP_CREATE: u64 = 0;
const MAP_LOOKUP_ELEM: u64 = 1;
const MAP_UPDATE_ELEM: u64 = 2;
const MAP_DELETE_ELEM: u64 = 3;
const MAP_GET_NEXT_KEY: u64 = 4;

const MAP_HASH: u32 = 1;
const MAP_ARRAY: u32 = 2;
const MAP_PERCPU_HASH: u32 = 5;
const MAP_PERCPU_ARRAY: u32 = 6;
const ANY: u64 = 0;
const NOEXIST: u64 = 1;
const EXIST: u64 = 2;
const SLOT_EMPTY: u8 = 0;
const SLOT_USED: u8 = 1;
const SLOT_REMOVED: u8 = 2;

const MAX_KEY_BYTES: usize = 64;
const MAX_VALUE_BYTES: usize = 4096;
const MAX_ENTRIES: usize = 4096;
const MAX_MAP_BYTES: usize = 16 << 20;
const MAX_TOTAL_MAP_BYTES: usize = 32 << 20;
static MAP_BYTES: AtomicUsize = AtomicUsize::new(0);

pub fn sys_bpf(cmd: u64, attr: u64, size: u64, ctx: &Context) -> Result<SyscallReturn> {
    use program::{PROG_LOAD, PROG_TEST_RUN, RAW_TRACEPOINT_OPEN};

    if !matches!(
        cmd,
        MAP_CREATE
            | MAP_LOOKUP_ELEM
            | MAP_UPDATE_ELEM
            | MAP_DELETE_ELEM
            | MAP_GET_NEXT_KEY
            | PROG_LOAD
            | RAW_TRACEPOINT_OPEN
            | PROG_TEST_RUN
    ) {
        return_errno_with_message!(Errno::ENOSYS, "unsupported bpf command");
    }
    lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
        UserNamespace::get_init_singleton(),
        ctx.posix_thread,
        CapSet::SYS_ADMIN,
    ))?;
    if matches!(cmd, PROG_LOAD | PROG_TEST_RUN | RAW_TRACEPOINT_OPEN) {
        return program::command(cmd, attr, size, ctx).map(SyscallReturn::Return);
    }
    if cmd == MAP_CREATE {
        let attr = read_attr::<MAP_CREATE, 20>(ctx, attr, size)?;
        if u32_at(&attr, 16) != 0 {
            return_errno_with_message!(Errno::EINVAL, "unsupported bpf map flags");
        }
        let map = MapFile::new(
            u32_at(&attr, 0),
            u32_at(&attr, 4) as usize,
            u32_at(&attr, 8) as usize,
            u32_at(&attr, 12) as usize,
        )?;
        let file_table = ctx.thread_local.borrow_file_table();
        let fd = file_table
            .unwrap()
            .write()
            .insert(Arc::new(map), FdFlags::CLOEXEC)?;
        return Ok(SyscallReturn::Return(fd.into()));
    }

    let attr = read_attr::<MAP_UPDATE_ELEM, 32>(ctx, attr, size)?;
    let fd = u32_at(&attr, 0) as RawFileDesc;
    let key_address = u64_at(&attr, 8);
    let value_address = u64_at(&attr, 16);
    let flags = u64_at(&attr, 24);
    if (cmd != MAP_UPDATE_ELEM && flags != 0) || (cmd == MAP_DELETE_ELEM && value_address != 0) {
        return_errno_with_message!(Errno::EINVAL, "unsupported bpf element attributes");
    }
    let file = {
        let mut file_table = ctx.thread_local.borrow_file_table_mut();
        get_file_fast!(&mut file_table, fd.try_into()?).into_owned()
    };
    let map = file
        .downcast_ref::<MapFile>()
        .ok_or_else(|| Error::with_message(Errno::EINVAL, "file is not a bpf map"))?;
    let mut key = [0; MAX_KEY_BYTES];
    let key = &mut key[..map.key_size];
    if cmd != MAP_GET_NEXT_KEY || key_address != 0 {
        read_user(ctx, key_address, key)?;
    }
    match cmd {
        MAP_LOOKUP_ELEM => {
            let mut value = allocate_zeroed(map.entry_size)?;
            map.lookup(key, &mut value)?;
            write_user(ctx, value_address, &value)?;
        }
        MAP_UPDATE_ELEM => {
            let mut value = allocate_zeroed(map.entry_size)?;
            read_user(ctx, value_address, &mut value)?;
            map.update(key, &value, flags)?;
        }
        MAP_DELETE_ELEM => map.delete(key)?,
        MAP_GET_NEXT_KEY => {
            let mut next = [0; MAX_KEY_BYTES];
            let next = &mut next[..map.key_size];
            map.next_key((key_address != 0).then_some(&*key), next)?;
            write_user(ctx, value_address, next)?;
        }
        _ => unreachable!(),
    }
    Ok(SyscallReturn::Return(0))
}

fn read_attr<const COMMAND: u64, const LEN: usize>(
    ctx: &Context,
    address: u64,
    size: u64,
) -> Result<[u8; LEN]> {
    if size > PAGE_SIZE as u64 {
        return_errno_with_message!(Errno::E2BIG, "bpf attributes exceed a page");
    }
    let mut attr = [0; LEN];
    let prefix = (size as usize).min(LEN);
    read_user(ctx, address, &mut attr[..prefix])?;
    // MAP_CREATE accepts the optional name but does not yet expose it.
    // All other extensions must be zero so nothing is silently requested.
    let mut position = prefix;
    let mut tail = [0; 64];
    while position < size as usize {
        let len = (size as usize - position).min(tail.len());
        let bytes = &mut tail[..len];
        let tail_address = address.checked_add(position as u64).ok_or(Errno::EFAULT)?;
        read_user(ctx, tail_address, bytes)?;
        if bytes.iter().enumerate().any(|(i, &byte)| {
            let offset = position + i;
            byte != 0 && !(COMMAND == MAP_CREATE && (28..44).contains(&offset))
        }) {
            return_errno_with_message!(Errno::E2BIG, "unsupported bpf attributes");
        }
        position += len;
    }
    Ok(attr)
}

fn read_user(ctx: &Context, address: u64, bytes: &mut [u8]) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let user_space = ctx.user_space();
    let mut reader = user_space.reader(address as Vaddr, bytes.len())?;
    reader.read_fallible(&mut VmWriter::from(bytes))?;
    Ok(())
}

fn write_user(ctx: &Context, address: u64, bytes: &[u8]) -> Result<()> {
    let user_space = ctx.user_space();
    let mut writer = user_space.writer(address as Vaddr, bytes.len())?;
    writer.write_fallible(&mut VmReader::from(bytes))?;
    Ok(())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn allocate_zeroed(len: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| Errno::ENOMEM)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

struct MapCharge(usize);

impl MapCharge {
    fn new(bytes: usize) -> Result<Self> {
        let charge = bytes.max(PAGE_SIZE).next_multiple_of(PAGE_SIZE);
        MAP_BYTES
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                let total = current + charge;
                (total <= MAX_TOTAL_MAP_BYTES).then_some(total)
            })
            .map_err(|_| Errno::ENOMEM)?;
        Ok(Self(charge))
    }
}

impl Drop for MapCharge {
    fn drop(&mut self) {
        MAP_BYTES.fetch_sub(self.0, Ordering::Relaxed);
    }
}

struct MapFile {
    common: FileCommon,
    kind: u32,
    key_size: usize,
    value_size: usize,
    entry_size: usize,
    max_entries: usize,
    /// A hash slot holds an occupancy byte followed by its key and value.
    storage: Mutex<Vec<u8>>,
    _charge: MapCharge,
}

impl MapFile {
    fn new(kind: u32, key_size: usize, value_size: usize, max_entries: usize) -> Result<Self> {
        match kind {
            MAP_ARRAY | MAP_PERCPU_ARRAY if key_size == size_of::<u32>() => (),
            MAP_HASH | MAP_PERCPU_HASH if (1..=MAX_KEY_BYTES).contains(&key_size) => (),
            _ => return_errno_with_message!(Errno::EINVAL, "unsupported bpf map type or key size"),
        }
        if !(1..=MAX_VALUE_BYTES).contains(&value_size) || !(1..=MAX_ENTRIES).contains(&max_entries)
        {
            return_errno_with_message!(Errno::EINVAL, "unsupported bpf map dimensions");
        }
        // Commands transfer the possible CPUs' values in ascending CPU order,
        // with each value occupying an eight-byte-aligned slot.
        let entry_size = if matches!(kind, MAP_PERCPU_ARRAY | MAP_PERCPU_HASH) {
            value_size
                .next_multiple_of(8)
                .checked_mul(num_cpus())
                .ok_or(Errno::E2BIG)?
        } else {
            value_size
        };
        let slot_size = if matches!(kind, MAP_ARRAY | MAP_PERCPU_ARRAY) {
            entry_size
        } else {
            entry_size.checked_add(1 + key_size).ok_or(Errno::E2BIG)?
        };
        let bytes = slot_size.checked_mul(max_entries).ok_or(Errno::E2BIG)?;
        if bytes > MAX_MAP_BYTES {
            return_errno_with_message!(Errno::E2BIG, "bpf map exceeds the per-map limit");
        }
        let charge = MapCharge::new(bytes)?;
        let storage = allocate_zeroed(bytes)?;
        Ok(Self {
            common: FileCommon::new(
                AnonInodeFs::new_path(|_| "anon_inode:bpf-map".to_string()),
                StatusFlags::empty(),
            ),
            kind,
            key_size,
            value_size,
            entry_size,
            max_entries,
            storage: Mutex::new(storage),
            _charge: charge,
        })
    }

    fn hash_slot_size(&self) -> usize {
        1 + self.key_size + self.entry_size
    }

    /// Finds a matching key and the first slot where a missing key can go.
    fn probe_hash(&self, storage: &[u8], key: &[u8]) -> (Option<usize>, Option<usize>) {
        let hash = key.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        let home = hash as usize % self.max_entries;
        let mut free = None;
        let slot_size = self.hash_slot_size();
        for index in (home..self.max_entries).chain(0..home) {
            let position = index * slot_size;
            let slot = &storage[position..position + slot_size];
            match slot[0] {
                SLOT_EMPTY => return (None, free.or(Some(position))),
                SLOT_REMOVED => {
                    free.get_or_insert(position);
                }
                SLOT_USED if &slot[1..1 + self.key_size] == key => return (Some(position), free),
                _ => (),
            }
        }
        (None, free)
    }

    fn lookup(&self, key: &[u8], value: &mut [u8]) -> Result<()> {
        let storage = self.storage.lock();
        let found = if matches!(self.kind, MAP_ARRAY | MAP_PERCPU_ARRAY) {
            storage
                .chunks_exact(self.entry_size)
                .nth(u32_at(key, 0) as usize)
        } else {
            self.probe_hash(&storage, key).0.map(|position| {
                &storage[position + 1 + self.key_size..position + self.hash_slot_size()]
            })
        }
        .ok_or(Errno::ENOENT)?;
        value.copy_from_slice(found);
        Ok(())
    }

    fn update(&self, key: &[u8], value: &[u8], flags: u64) -> Result<()> {
        if !matches!(flags, ANY | NOEXIST | EXIST) {
            return_errno_with_message!(Errno::EINVAL, "unsupported bpf update flags");
        }
        let mut storage = self.storage.lock();
        if matches!(self.kind, MAP_ARRAY | MAP_PERCPU_ARRAY) {
            let entry = storage
                .chunks_exact_mut(self.entry_size)
                .nth(u32_at(key, 0) as usize)
                .ok_or(Errno::E2BIG)?;
            if flags == NOEXIST {
                return Err(Errno::EEXIST.into());
            }
            entry.copy_from_slice(value);
            return Ok(());
        }

        let slot_size = self.hash_slot_size();
        let (existing, free) = self.probe_hash(&storage, key);
        if let Some(position) = existing {
            if flags == NOEXIST {
                return Err(Errno::EEXIST.into());
            }
            storage[position + 1 + self.key_size..position + slot_size].copy_from_slice(value);
            return Ok(());
        }
        if flags == EXIST {
            return Err(Errno::ENOENT.into());
        }
        let position = free.ok_or(Errno::E2BIG)?;
        let slot = &mut storage[position..position + slot_size];
        slot[0] = SLOT_USED;
        slot[1..1 + self.key_size].copy_from_slice(key);
        slot[1 + self.key_size..].copy_from_slice(value);
        Ok(())
    }

    fn delete(&self, key: &[u8]) -> Result<()> {
        if matches!(self.kind, MAP_ARRAY | MAP_PERCPU_ARRAY) {
            return Err(Errno::EINVAL.into());
        }
        let mut storage = self.storage.lock();
        let position = self.probe_hash(&storage, key).0.ok_or(Errno::ENOENT)?;
        storage[position] = SLOT_REMOVED;
        Ok(())
    }

    fn next_key(&self, key: Option<&[u8]>, next: &mut [u8]) -> Result<()> {
        if matches!(self.kind, MAP_ARRAY | MAP_PERCPU_ARRAY) {
            let index = key.map(|key| u32_at(key, 0) as usize);
            let next_index = index.filter(|&i| i < self.max_entries).map_or(0, |i| i + 1);
            if next_index == self.max_entries {
                return Err(Errno::ENOENT.into());
            }
            next.copy_from_slice(&(next_index as u32).to_ne_bytes());
            return Ok(());
        }
        let storage = self.storage.lock();
        let slot_size = self.hash_slot_size();
        let start = key
            .and_then(|key| self.probe_hash(&storage, key).0)
            .map_or(0, |position| position + slot_size);
        let slot = storage[start..]
            .chunks_exact(slot_size)
            .find(|slot| slot[0] == SLOT_USED)
            .ok_or(Errno::ENOENT)?;
        next.copy_from_slice(&slot[1..1 + self.key_size]);
        Ok(())
    }
}

impl Pollable for MapFile {
    fn poll(&self, _mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        IoEvents::ERR
    }
}

impl FileLike for MapFile {
    fn access_mode(&self) -> AccessMode {
        AccessMode::O_RDWR
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }

    fn dump_proc_fdinfo(self: Arc<Self>, fd_flags: FdFlags) -> Box<dyn Display> {
        let mut flags = self.common.status_flags().bits() | self.access_mode() as u32;
        if fd_flags.contains(FdFlags::CLOEXEC) {
            flags |= CreationFlags::O_CLOEXEC.bits();
        }
        Box::new(alloc::format!(
            "pos:\t0\nflags:\t0{:o}\nmnt_id:\t{}\nino:\t{}\nmap_type:\t{}\nkey_size:\t{}\nvalue_size:\t{}\nmax_entries:\t{}\n",
            flags,
            AnonInodeFs::mount_node().id(),
            AnonInodeFs::shared_inode().ino(),
            self.kind,
            self.key_size,
            self.value_size,
            self.max_entries,
        ))
    }

    fn is_scm_rights_proven_leaf(&self) -> bool {
        true
    }
}

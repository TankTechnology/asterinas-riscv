// SPDX-License-Identifier: MPL-2.0

//! Namespace-owned System V segments and reference-counted VMA attachments.
//!
//! Lock order: VMAR -> registry. A new attachment reserves a reference under
//! the registry mutex, then releases it before acquiring the VMAR lock.
//! No user memory access or VMAR operation runs under the registry mutex.

use crate::{
    ipc::{IPC_PRIVATE, IpcFlags, IpcKey, IpcPerm},
    prelude::*,
    process::{
        Process, ResourceType, SavedPid, UserNamespace, credentials::capabilities::CapSet,
        posix_thread::PosixThread,
    },
    security::lsm::hooks as lsm_hooks,
    time::clocks::RealTimeCoarseClock,
    vm::page_cache::{VmoHandle, VmoOptions},
};

pub(crate) const SHMMNI: usize = 4096;
pub(crate) const SHMMIN: usize = 1;
pub(crate) const SHMMAX: usize = usize::MAX - (1 << 24);
pub(crate) const SHMALL: usize = usize::MAX - (1 << 24);
const SHM_DEST: u16 = 0o1000;
const SHM_LOCKED: u16 = 0o2000;
const ID_SHIFT: u32 = 15;
const ID_MASK: u32 = (1 << ID_SHIFT) - 1;

#[padding_struct]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(crate) struct ShmidDs {
    pub(super) shm_perm: IpcPerm,
    pub(super) shm_segsz: u64,
    shm_atime: u64,
    shm_dtime: u64,
    shm_ctime: u64,
    shm_cpid: u32,
    shm_lpid: u32,
    shm_nattch: u64,
    _unused4: u64,
    _unused5: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Pod)]
pub(crate) struct ShmLimits {
    shmmax: u64,
    shmmin: u64,
    shmmni: u64,
    shmseg: u64,
    shmall: u64,
    unused: [u64; 4],
}

#[padding_struct]
#[repr(C)]
#[derive(Clone, Copy, Default, Pod)]
pub(crate) struct ShmInfo {
    used_ids: i32,
    shm_tot: u64,
    shm_rss: u64,
    shm_swp: u64,
    swap_attempts: u64,
    swap_successes: u64,
}

struct ShmSet {
    id: i32,
    map_key: IpcKey,
    size: usize,
    vmo: VmoHandle,
    permission: IpcPerm,
    cpid: SavedPid,
    lpid: SavedPid,
    atime: u64,
    dtime: u64,
    ctime: u64,
    nattch: u64,
    removed: bool,
    lock_charge: Option<ShmLockCharge>,
}

impl ShmSet {
    fn descriptor(&self) -> ShmidDs {
        let mut permission = self.permission;
        if self.lock_charge.is_some() {
            permission.mode |= SHM_LOCKED;
        }
        if self.removed {
            permission.mode |= SHM_DEST;
        }
        ShmidDs {
            shm_perm: permission,
            shm_segsz: self.size as u64,
            shm_atime: self.atime,
            shm_dtime: self.dtime,
            shm_ctime: self.ctime,
            shm_cpid: self.cpid.in_namespace(current!().pid_ns()),
            shm_lpid: self.lpid.in_namespace(current!().pid_ns()),
            shm_nattch: self.nattch,
            ..Default::default()
        }
    }
}

struct RegistryInner {
    segments: BTreeMap<usize, ShmSet>,
    keys: BTreeMap<IpcKey, i32>,
    next_slot: usize,
    requested_id: Option<i32>,
    sequence: u32,
    total_pages: usize,
    limits: [usize; 3],
}

impl RegistryInner {
    fn slot(id: i32) -> Result<usize> {
        if id < 0 {
            return Err(errno!(EINVAL, "negative shared memory ID"));
        }
        Ok((id as u32 & ID_MASK) as usize)
    }

    fn get(&self, id: i32) -> Result<&ShmSet> {
        self.segments
            .get(&Self::slot(id)?)
            .filter(|s| s.id == id)
            .ok_or_else(|| errno!(EINVAL, "shared memory ID does not exist"))
    }

    fn get_mut(&mut self, id: i32) -> Result<&mut ShmSet> {
        self.segments
            .get_mut(&Self::slot(id)?)
            .filter(|s| s.id == id)
            .ok_or_else(|| errno!(EINVAL, "shared memory ID does not exist"))
    }

    fn remove(&mut self, id: i32) {
        let segment = self
            .segments
            .remove(&((id as u32 & ID_MASK) as usize))
            .unwrap();
        debug_assert_eq!(segment.nattch, 0);
        if segment.permission.key != IPC_PRIVATE as u32 {
            self.keys.remove(&(segment.permission.key as i32));
        }
        self.total_pages -= segment.vmo.size() / PAGE_SIZE;
    }

    fn allocate_id(&mut self) -> Result<(usize, i32)> {
        if let Some(requested) = self.requested_id.take() {
            // Restore the generation and use the first free slot at or above
            // the requested index. The ordinary allocation cursor is independent.
            let requested = requested.cast_unsigned();
            let mut slot = (requested & ID_MASK) as usize;
            for (&occupied, _) in self.segments.range(slot..) {
                if occupied != slot {
                    break;
                }
                slot += 1;
            }
            if slot > ID_MASK as usize {
                return Err(errno!(
                    ENOSPC,
                    "no free shared memory slot at requested index or above"
                ));
            }
            return Ok((slot, ((requested & !ID_MASK) | slot as u32) as i32));
        }
        for _ in 0..SHMMNI {
            if self.sequence > u16::MAX as u32 {
                return Err(errno!(ENOSPC, "shared memory ID generation exhausted"));
            }
            let slot = self.next_slot;
            let id = ((self.sequence << ID_SHIFT) | slot as u32) as i32;
            self.next_slot += 1;
            if self.next_slot == SHMMNI {
                self.next_slot = 0;
                self.sequence += 1;
            }
            if !self.segments.contains_key(&slot) {
                return Ok((slot, id));
            }
        }
        return Err(errno!(ENOSPC, "all shared memory slots are occupied"));
    }

    fn max_slot(&self) -> i32 {
        self.segments
            .last_key_value()
            .map_or(0, |(slot, _)| *slot as i32)
    }
}

pub(crate) struct ShmRegistry {
    inner: Mutex<RegistryInner>,
    owner: Arc<UserNamespace>,
}

fn now() -> u64 {
    RealTimeCoarseClock::get().read_time().as_secs()
}

impl ShmRegistry {
    pub(in crate::ipc) fn new(owner: Arc<UserNamespace>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(RegistryInner {
                segments: BTreeMap::new(),
                keys: BTreeMap::new(),
                next_slot: 0,
                requested_id: None,
                sequence: 0,
                total_pages: 0,
                limits: [SHMMAX, SHMALL, SHMMNI],
            }),
            owner,
        })
    }

    fn capable(&self, thread: &PosixThread, cap: CapSet) -> bool {
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            self.owner.as_ref(),
            thread,
            cap,
        ))
        .is_ok()
    }

    fn check_access(&self, segment: &ShmSet, requested: u16, thread: &PosixThread) -> Result<()> {
        if requested == 0 {
            return Ok(());
        }
        let credentials = thread.credentials();
        let uid: u32 = credentials.euid().into();
        let gid: u32 = credentials.egid().into();
        let p = &segment.permission;
        let mode = if uid == p.uid || uid == p.cuid {
            p.mode >> 6
        } else if gid == p.gid || gid == p.cgid || {
            let groups = credentials.groups();
            groups.contains(&p.gid.into()) || groups.contains(&p.cgid.into())
        } {
            p.mode >> 3
        } else {
            p.mode
        };
        if mode & requested == requested || self.capable(thread, CapSet::IPC_OWNER) {
            return Ok(());
        }
        return Err(errno!(EACCES, "shared memory access denied"));
    }

    fn check_owner(&self, segment: &ShmSet, thread: &PosixThread) -> Result<()> {
        let uid: u32 = thread.credentials().euid().into();
        if uid == segment.permission.uid
            || uid == segment.permission.cuid
            || self.capable(thread, CapSet::SYS_ADMIN)
        {
            return Ok(());
        }
        return Err(errno!(EPERM, "shared memory owner permission required"));
    }

    pub(crate) fn get_or_create(
        &self,
        key: IpcKey,
        size: usize,
        raw_flags: u32,
        pid: SavedPid,
        thread: &PosixThread,
    ) -> Result<i32> {
        let flags = IpcFlags::from_bits_truncate(raw_flags);
        let mode = (raw_flags & 0o777) as u16;
        let mut inner = self.inner.lock();
        if key != IPC_PRIVATE
            && let Some(&id) = inner.keys.get(&key)
        {
            let segment = inner.get(id)?;
            if flags.contains(IpcFlags::IPC_CREAT | IpcFlags::IPC_EXCL) {
                return Err(errno!(EEXIST, "shared memory key already exists"));
            }
            let requested = (mode | mode >> 3 | mode >> 6) & 0o7;
            self.check_access(segment, requested, thread)?;
            if size > segment.size {
                return Err(errno!(EINVAL, "requested size exceeds existing segment"));
            }
            return Ok(id);
        }
        if key != IPC_PRIVATE && !flags.contains(IpcFlags::IPC_CREAT) {
            return Err(errno!(ENOENT, "shared memory key does not exist"));
        }
        if !(SHMMIN..=inner.limits[ShmLimit::Max as usize]).contains(&size) {
            return Err(errno!(EINVAL, "shared memory size is out of bounds"));
        }
        // Allocation flags do not affect a lookup of an existing segment.
        if raw_flags & 0o4000 != 0 {
            return Err(errno!(EINVAL, "HugeTLB shared memory is not supported"));
        }
        let rounded = size
            .checked_add(PAGE_SIZE - 1)
            .map(|v| v & !(PAGE_SIZE - 1))
            .ok_or_else(|| errno!(EINVAL, "shared memory size overflows"))?;
        let total_pages = inner
            .total_pages
            .checked_add(rounded / PAGE_SIZE)
            .filter(|total| *total <= inner.limits[ShmLimit::All as usize])
            .ok_or_else(|| errno!(ENOSPC, "shared memory page limit reached"))?;
        if inner.segments.len() >= inner.limits[ShmLimit::Mni as usize] {
            return Err(errno!(ENOSPC, "shared memory segment limit reached"));
        }
        let vmo = VmoOptions::new(rounded).alloc()?;
        let (slot, id) = inner.allocate_id()?;
        let credentials = thread.credentials();
        let uid: u32 = credentials.euid().into();
        let gid: u32 = credentials.egid().into();
        let permission = IpcPerm {
            key: key as u32,
            uid,
            gid,
            cuid: uid,
            cgid: gid,
            mode: mode & 0o777,
            seq: (id as u32 >> ID_SHIFT) as u16,
            ..Default::default()
        };
        inner.segments.insert(
            slot,
            ShmSet {
                id,
                map_key: key,
                size,
                vmo,
                permission,
                cpid: pid,
                lpid: SavedPid::default(),
                atime: 0,
                dtime: 0,
                ctime: now(),
                nattch: 0,
                removed: false,
                lock_charge: None,
            },
        );
        inner.total_pages = total_pages;
        if key != IPC_PRIVATE {
            inner.keys.insert(key, id);
        }
        Ok(id)
    }

    pub(crate) fn stat(&self, id: i32, thread: &PosixThread) -> Result<ShmidDs> {
        let inner = self.inner.lock();
        let segment = inner.get(id)?;
        self.check_access(segment, 0o4, thread)?;
        Ok(segment.descriptor())
    }

    pub(crate) fn stat_index(
        &self,
        index: i32,
        access: ShmStatAccess,
        thread: &PosixThread,
    ) -> Result<(i32, ShmidDs)> {
        let inner = self.inner.lock();
        let segment = inner
            .segments
            .get(&RegistryInner::slot(index)?)
            .ok_or_else(|| errno!(EINVAL, "shared memory index does not exist"))?;
        if access == ShmStatAccess::RequireRead {
            self.check_access(segment, 0o4, thread)?;
        }
        Ok((segment.id, segment.descriptor()))
    }

    /// SHM_LOCK is separate from per-VMA mlock accounting. Anonymous VMOs
    /// already retain committed pages (there is no swap or anonymous reclaim).
    /// Keep a per-kernel-UID reservation until unlock or segment destruction.
    pub(crate) fn change_lock(&self, id: i32, operation: ShmLockOp, ctx: &Context) -> Result<()> {
        let thread = ctx.posix_thread;
        let credentials = thread.credentials();
        let uid: u32 = credentials.euid().into();
        let charge_uid: u32 = credentials.ruid().into();
        drop(credentials);
        let limit = ctx
            .process
            .resource_limits()
            .get_rlimit(ResourceType::RLIMIT_MEMLOCK)
            .get_cur();
        let ns_capable = self.capable(thread, CapSet::IPC_LOCK);
        let quota_privileged = lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            thread,
            CapSet::IPC_LOCK,
        ))
        .is_ok();
        let mut inner = self.inner.lock();
        let segment = inner.get_mut(id)?;
        if !ns_capable
            && (uid != segment.permission.uid && uid != segment.permission.cuid
                || (operation == ShmLockOp::Lock && limit == 0))
        {
            return Err(errno!(EPERM, "shared memory lock permission denied"));
        }
        match operation {
            ShmLockOp::Lock if segment.lock_charge.is_none() => {
                segment.lock_charge = Some(ShmLockCharge::reserve(
                    charge_uid,
                    segment.vmo.size() / PAGE_SIZE,
                    if quota_privileged {
                        None
                    } else {
                        Some(limit / PAGE_SIZE as u64)
                    },
                )?);
            }
            ShmLockOp::Unlock => {
                segment.lock_charge = None;
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn set(&self, id: i32, input: ShmidDs, thread: &PosixThread) -> Result<()> {
        let mut inner = self.inner.lock();
        let segment = inner.get_mut(id)?;
        self.check_owner(segment, thread)?;
        // Match ipc_update_perm: creator IDs and key are immutable.
        let task = ostd::task::Task::current().unwrap();
        let local = task.as_thread_local().unwrap();
        let user_ns = local.borrow_user_ns();
        let uid: u32 = user_ns.make_kuid(input.shm_perm.uid)?.into();
        let gid: u32 = user_ns.make_kgid(input.shm_perm.gid)?.into();
        segment.permission.uid = uid;
        segment.permission.gid = gid;
        segment.permission.mode = input.shm_perm.mode & 0o777;
        segment.ctime = now();
        Ok(())
    }

    pub(crate) fn remove(&self, id: i32, thread: &PosixThread) -> Result<()> {
        let mut inner = self.inner.lock();
        let segment = inner.get_mut(id)?;
        self.check_owner(segment, thread)?;
        let key = segment.permission.key as i32;
        segment.permission.key = IPC_PRIVATE as u32;
        segment.removed = true;
        let destroy = segment.nattch == 0;
        if key != IPC_PRIVATE {
            inner.keys.remove(&key);
        }
        if destroy {
            inner.remove(id);
        }
        Ok(())
    }

    /// Reserves a reference before releasing the registry for VMAR operations.
    pub(crate) fn reserve_attach(
        self: &Arc<Self>,
        id: i32,
        requested: u16,
        pid: SavedPid,
        thread: &PosixThread,
    ) -> Result<(VmoHandle, ShmAttachment)> {
        let mut inner = self.inner.lock();
        let segment = inner.get_mut(id)?;
        self.check_access(segment, requested, thread)?;
        segment.nattch = segment
            .nattch
            .checked_add(1)
            .ok_or_else(|| errno!(ENOSPC, "attachment count overflow"))?;
        // Linux permits attachment by ID after RMID while an attach remains.
        segment.atime = now();
        segment.lpid = pid.clone();
        Ok((
            segment.vmo.clone_handle(),
            ShmAttachment {
                registry: self.clone(),
                id,
                owner_pid: pid,
                map_key: segment.map_key,
            },
        ))
    }

    pub(crate) fn limits(&self) -> (i32, ShmLimits) {
        let inner = self.inner.lock();
        (
            inner.max_slot(),
            ShmLimits {
                shmmax: inner.limits[ShmLimit::Max as usize] as u64,
                shmmin: SHMMIN as u64,
                shmmni: inner.limits[ShmLimit::Mni as usize] as u64,
                shmseg: inner.limits[ShmLimit::Mni as usize] as u64,
                shmall: inner.limits[ShmLimit::All as usize] as u64,
                unused: [0; 4],
            },
        )
    }

    pub(crate) fn next_id(&self) -> i32 {
        self.inner.lock().requested_id.unwrap_or(-1)
    }

    pub(crate) fn can_restore(&self, thread: &PosixThread) -> bool {
        self.capable(thread, CapSet::CHECKPOINT_RESTORE) || self.capable(thread, CapSet::SYS_ADMIN)
    }

    pub(crate) fn set_next_id(&self, id: i32) -> Result<()> {
        if id < 0 {
            return Err(errno!(EINVAL, "shared memory ID must be nonnegative"));
        }
        self.inner.lock().requested_id = Some(id);
        Ok(())
    }

    pub(crate) fn read_limit(&self, limit: ShmLimit) -> usize {
        self.inner.lock().limits[limit as usize]
    }

    pub(crate) fn write_limit(
        &self,
        limit: ShmLimit,
        value: usize,
        thread: &PosixThread,
    ) -> Result<()> {
        if !self.capable(thread, CapSet::SYS_ADMIN) {
            return Err(errno!(
                EPERM,
                "changing IPC limits requires namespace administration"
            ));
        }
        if limit == ShmLimit::Mni && value > SHMMNI {
            return Err(errno!(
                EINVAL,
                "segment limit exceeds the ID table capacity"
            ));
        }
        self.inner.lock().limits[limit as usize] = value;
        Ok(())
    }

    pub(crate) fn info(&self) -> (i32, ShmInfo) {
        let (max_slot, mut info, vmos) = {
            let inner = self.inner.lock();
            (
                inner.max_slot(),
                ShmInfo {
                    used_ids: inner.segments.len() as i32,
                    shm_tot: inner.total_pages as u64,
                    ..Default::default()
                },
                inner
                    .segments
                    .values()
                    .map(|s| s.vmo.clone_handle())
                    .collect::<Vec<_>>(),
            )
        };
        // Snapshot cache residency without holding the registry lock or
        // faulting pages in. There is no swap subsystem in this kernel.
        info.shm_rss = vmos.iter().map(|vmo| vmo.resident_pages() as u64).sum();
        (max_slot, info)
    }

    pub(crate) fn proc_snapshot(&self) -> String {
        use core::fmt::Write;

        let segments: Vec<_> = self
            .inner
            .lock()
            .segments
            .values()
            .map(|s| (s.id, s.descriptor(), s.vmo.clone_handle()))
            .collect();
        let mut output = String::from(
            "       key      shmid perms                  size  cpid  lpid nattch   uid   gid  cuid  cgid      atime      dtime      ctime                   rss                  swap\n",
        );
        let task = ostd::task::Task::current().unwrap();
        let local = task.as_thread_local().unwrap();
        let user_ns = local.borrow_user_ns();
        for (id, ds, vmo) in segments {
            let ds = ds.for_user_namespace(&user_ns);
            let p = ds.shm_perm;
            // The bounded namespace snapshot is rendered into kernel memory,
            // before any user copy can fault or reenter procfs.
            let _ = writeln!(
                output,
                "{:10} {:10} {:5o} {:21} {:5} {:5} {:6} {:5} {:5} {:5} {:5} {:10} {:10} {:10} {:21} {:21}",
                p.key as i32,
                id,
                p.mode,
                ds.shm_segsz,
                ds.shm_cpid,
                ds.shm_lpid,
                ds.shm_nattch,
                p.uid,
                p.gid,
                p.cuid,
                p.cgid,
                ds.shm_atime,
                ds.shm_dtime,
                ds.shm_ctime,
                vmo.resident_pages() * PAGE_SIZE,
                0
            );
        }
        output
    }
}

/// One VMA reference. Splits and fork acquire a new reference; move transfers
/// it, and Drop accounts detach on munmap, replacement, exec and process exit.
pub(crate) struct ShmAttachment {
    registry: Arc<ShmRegistry>,
    id: i32,
    owner_pid: SavedPid,
    map_key: IpcKey,
}

impl ShmAttachment {
    pub(crate) fn set_owner(&mut self, pid: SavedPid) {
        self.owner_pid = pid;
    }
    pub(crate) fn key(&self) -> IpcKey {
        self.map_key
    }
    fn actor(&self) -> SavedPid {
        Process::current().map_or_else(|| self.owner_pid.clone(), |process| process.saved_pid())
    }
}

impl Clone for ShmAttachment {
    fn clone(&self) -> Self {
        let mut inner = self.registry.inner.lock();
        let segment = inner
            .get_mut(self.id)
            .expect("an attachment keeps its ID alive");
        segment.nattch = segment
            .nattch
            .checked_add(1)
            .expect("VMA references fit in u64");
        segment.atime = now();
        segment.lpid = self.actor();
        Self {
            registry: self.registry.clone(),
            id: self.id,
            owner_pid: self.owner_pid.clone(),
            map_key: self.map_key,
        }
    }
}

impl Drop for ShmAttachment {
    fn drop(&mut self) {
        let mut inner = self.registry.inner.lock();
        let segment = inner
            .get_mut(self.id)
            .expect("an attachment keeps its ID alive");
        debug_assert_ne!(segment.nattch, 0);
        segment.nattch -= 1;
        segment.dtime = now();
        segment.lpid = self.actor();
        if segment.nattch == 0 && segment.removed {
            inner.remove(self.id);
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ShmLockOp {
    Lock,
    Unlock,
}

// Registry -> quota mutex. Quota operations never acquire a registry/VMAR lock.
// This uses kernel UIDs so entering another IPC/user namespace cannot reset the
// same user's accumulated reservation. The charge is distinct from mlock().
struct ShmLockCharge {
    uid: u32,
    pages: usize,
}

fn lock_usage() -> &'static Mutex<BTreeMap<u32, usize>> {
    static USAGE: spin::Once<Mutex<BTreeMap<u32, usize>>> = spin::Once::new();
    USAGE.call_once(|| Mutex::new(BTreeMap::new()))
}

impl ShmLockCharge {
    fn reserve(uid: u32, pages: usize, limit: Option<u64>) -> Result<Self> {
        let mut usage = lock_usage().lock();
        let total = usage
            .get(&uid)
            .copied()
            .unwrap_or(0)
            .checked_add(pages)
            .filter(|total| limit.is_none_or(|limit| *total as u64 <= limit))
            .ok_or_else(|| errno!(ENOMEM, "shared memory locked-page limit reached"))?;
        usage.insert(uid, total);
        Ok(Self { uid, pages })
    }
}

impl Drop for ShmLockCharge {
    fn drop(&mut self) {
        let mut usage = lock_usage().lock();
        let total = usage
            .get_mut(&self.uid)
            .expect("a charge has a quota entry");
        *total -= self.pages;
        if *total == 0 {
            usage.remove(&self.uid);
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ShmLimit {
    Max,
    All,
    Mni,
}

impl ShmidDs {
    pub(crate) fn for_user_namespace(mut self, namespace: &UserNamespace) -> Self {
        self.shm_perm.uid = namespace.map_kuid(self.shm_perm.uid.into()).into();
        self.shm_perm.cuid = namespace.map_kuid(self.shm_perm.cuid.into()).into();
        self.shm_perm.gid = namespace.map_kgid(self.shm_perm.gid.into()).into();
        self.shm_perm.cgid = namespace.map_kgid(self.shm_perm.cgid.into()).into();
        self
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ShmStatAccess {
    RequireRead,
    Inventory,
}

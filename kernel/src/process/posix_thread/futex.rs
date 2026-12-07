// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use int_to_c_enum::TryFromInt;
use ostd::{
    cpu::num_cpus,
    sync::{PreemptDisabled, Waiter, Waker},
    timer::Jiffies,
};
use spin::Once;

use crate::{
    context::current_userspace,
    prelude::*,
    process::VmarSnapshot,
    time::wait::ManagedTimeout,
    vm::{page_cache::Vmo, perms::VmPerms, vmar::PageFaultInfo},
};

type FutexBitSet = u32;

const WOKEN: usize = usize::MAX;

const FUTEX_BITSET_MATCH_ANY: FutexBitSet = 0xFFFF_FFFF;

static FUTEX_PROFILE: AtomicBool = AtomicBool::new(false);
static FUTEX_WAIT_COUNT: AtomicU64 = AtomicU64::new(0);
static FUTEX_WAIT_JIFFIES: AtomicU64 = AtomicU64::new(0);
static FUTEX_WAKE_COUNT: AtomicU64 = AtomicU64::new(0);
static FUTEX_WAIT_DETAIL_EVENTS: AtomicU64 = AtomicU64::new(0);

const FUTEX_WAIT_DETAIL_THRESHOLD_JIFFIES: u64 = 64;
const FUTEX_WAIT_DETAIL_LOG_LIMIT: u64 = 128;

aster_cmdline::define_flag_param!("asterinas.futex_profile", FUTEX_PROFILE);

/// Specifies whether a futex is scoped to the current process or shared through
/// its backing mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FutexVisibility {
    /// Uses the calling process's private futex namespace.
    Private,
    /// Derives the futex identity from the backing mapping when possible, and
    /// otherwise falls back to a process-local shared identity.
    Shared,
}

impl From<FutexFlags> for FutexVisibility {
    fn from(flags: FutexFlags) -> Self {
        if flags.contains(FutexFlags::FUTEX_PRIVATE) {
            Self::Private
        } else {
            Self::Shared
        }
    }
}

pub fn futex_wait_bitset(
    futex_addr: Vaddr,
    futex_val: i32,
    timeout: Option<ManagedTimeout>,
    bitset: FutexBitSet,
    ctx: &Context,
    visibility: FutexVisibility,
) -> Result<()> {
    debug!(
        "futex_wait_bitset: addr = {:#x}, val = {}, bitset = {:#x}",
        futex_addr, futex_val, bitset
    );

    if bitset == 0 {
        return_errno_with_message!(Errno::EINVAL, "at least one bit should be set");
    }

    let user_space = ctx.user_space();
    let futex_key = FutexKey::new(futex_addr, bitset, &user_space, visibility)?;
    let (bucket_index, futex_bucket_ref) = get_futex_bucket(&futex_key);
    let location = ctx
        .thread_local
        .futex_bucket
        .get_or_init(|| Arc::new(AtomicUsize::new(WOKEN)));
    let (futex_item, waiter) = FutexItem::create(futex_key, location.clone());

    let (mut futex_bucket, val) = loop {
        // Lock the futex bucket first to avoid race conditions.
        let futex_bucket = futex_bucket_ref.lock();

        let pf_result = ctx
            .thread_local
            .with_page_fault_disabled(|| user_space.atomic_load::<u32>(futex_addr));
        if let Some(result) = pf_result {
            break (futex_bucket, result?);
        }

        drop(futex_bucket);

        // The futex word is aligned on a 4-byte boundary, so it cannot cross the page boundary.
        user_space
            .vmar()
            .handle_page_fault(&PageFaultInfo::new(futex_addr, VmPerms::READ))
            .map_err(|_| {
                Error::with_message(
                    Errno::EFAULT,
                    "the page fault of the futex word cannot be resolved",
                )
            })?;
    };

    if val != futex_val.cast_unsigned() {
        return_errno_with_message!(
            Errno::EAGAIN,
            "the futex word does not contain the expected value"
        );
    }

    location.store(bucket_index, Ordering::Relaxed);
    futex_bucket.add_item(futex_item);

    // Release the lock.
    drop(futex_bucket);

    let has_timeout = timeout.is_some();
    let wait_start = FUTEX_PROFILE
        .load(Ordering::Relaxed)
        .then(|| Jiffies::elapsed().as_u64());
    let result = waiter.pause_timeout(&timeout.into());
    let elapsed = wait_start.map(|start| Jiffies::elapsed().as_u64().saturating_sub(start));

    // A large aggregate futex time can be either legitimate synchronization or
    // repeated timeout/spurious-wakeup behavior.  Record the wait identity and
    // outcome so the next bounded diagnostic run can distinguish those cases
    // without tracing every syscall or perturbing normal boots.
    let was_woken = FUTEX_BUCKETS.get().unwrap().finish_wait(location);
    if let (Some(elapsed), true) = (elapsed, FUTEX_PROFILE.load(Ordering::Relaxed)) {
        if elapsed >= FUTEX_WAIT_DETAIL_THRESHOLD_JIFFIES {
            let event = FUTEX_WAIT_DETAIL_EVENTS.fetch_add(1, Ordering::Relaxed) + 1;
            if event <= FUTEX_WAIT_DETAIL_LOG_LIMIT {
                let outcome = if was_woken {
                    "woken"
                } else if result.is_err() {
                    "timeout_or_error"
                } else {
                    "spurious"
                };
                ostd::early_println!(
                    "ASTERINAS_FUTEX_WAIT_DETAIL event={} pid={} tid={} addr=0x{:x} val={} bitset=0x{:x} timed={} elapsed_jiffies={} outcome={}",
                    event,
                    ctx.process.pid(),
                    ctx.posix_thread.tid(),
                    futex_addr,
                    futex_val,
                    bitset,
                    has_timeout,
                    elapsed,
                    outcome,
                );
            }
        }
    }
    if let Some(wait_start) = wait_start {
        let count = FUTEX_WAIT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        let elapsed =
            elapsed.unwrap_or_else(|| Jiffies::elapsed().as_u64().saturating_sub(wait_start));
        let total = FUTEX_WAIT_JIFFIES.fetch_add(elapsed, Ordering::Relaxed) + elapsed;
        if count == 1 || count.is_multiple_of(64) {
            ostd::info!(
                "ASTERINAS_FUTEX_PROFILE waits={} wait_jiffies={} wakes={}",
                count,
                total,
                FUTEX_WAKE_COUNT.load(Ordering::Relaxed)
            );
        }
    }

    // If the futex wait operation was interrupted by a signal or timed out, the
    // `FutexItem` must be dequeued and dropped. Otherwise, malicious user programs
    // could repeatedly issue futex wait operations to exhaust kernel memory.
    if was_woken {
        // The futex item will be removed asynchronously if and only if it has been woken up. In
        // that case, we should report success to the user.
        // FIXME: `pause_timeout` should return `Ok(())` in this case, but it currently may return
        // errors due to race conditions.
        Ok(())
    } else if let Err(err) = result {
        Err(err)
    } else {
        // Spurious wakeups. Return `EINTR` anyway.
        return_errno_with_message!(
            Errno::EINTR,
            "the current thread is interrupted by a signal"
        );
    }
}

pub fn futex_wake(
    futex_addr: Vaddr,
    max_count: usize,
    visibility: FutexVisibility,
) -> Result<usize> {
    futex_wake_bitset(futex_addr, max_count, FUTEX_BITSET_MATCH_ANY, visibility)
}

pub fn futex_wake_bitset(
    futex_addr: Vaddr,
    max_count: usize,
    bitset: FutexBitSet,
    visibility: FutexVisibility,
) -> Result<usize> {
    debug!(
        "futex_wake_bitset: addr = {:#x}, max_count = {}, bitset = {:#x}",
        futex_addr, max_count, bitset
    );

    if bitset == 0 {
        return_errno_with_message!(Errno::EINVAL, "at least one bit should be set");
    }

    let futex_key = FutexKey::new(futex_addr, bitset, &current_userspace!(), visibility)?;
    let (_, futex_bucket_ref) = get_futex_bucket(&futex_key);
    let mut futex_bucket = futex_bucket_ref.lock();
    let res = futex_bucket.remove_and_wake_items(&futex_key, max_count);
    if FUTEX_PROFILE.load(Ordering::Relaxed) {
        FUTEX_WAKE_COUNT.fetch_add(res as u64, Ordering::Relaxed);
    }

    Ok(res)
}

/// One validated futex target for `futex_waitv(2)`.
#[derive(Clone, Copy, Debug)]
pub struct FutexWaitvTarget {
    pub addr: Vaddr,
    pub val: u32,
    pub visibility: FutexVisibility,
}

/// Waits on multiple 32-bit futexes simultaneously, returning the index of the
/// futex that woke the caller.
pub fn futex_wait_multiple(
    targets: &[FutexWaitvTarget],
    timeout: Option<ManagedTimeout>,
    ctx: &Context,
) -> Result<usize> {
    let user_space = ctx.user_space();
    let mut keys = Vec::with_capacity(targets.len());
    for target in targets {
        keys.push(FutexKey::new(
            target.addr,
            FUTEX_BITSET_MATCH_ANY,
            &user_space,
            target.visibility,
        )?);
    }

    let buckets = FUTEX_BUCKETS.get().unwrap();
    loop {
        let (waiter, waker) = Waiter::new_pair();
        let mut locations: Vec<Arc<AtomicUsize>> = Vec::with_capacity(targets.len());
        let mut fault_addr: Option<Vaddr> = None;
        let mut mismatch = false;

        for (idx, (target, key)) in targets.iter().zip(keys.iter()).enumerate() {
            let (bucket_index, futex_bucket_ref) = get_futex_bucket(key);
            let futex_bucket = futex_bucket_ref.lock();
            let pf_result = ctx
                .thread_local
                .with_page_fault_disabled(|| user_space.atomic_load::<u32>(target.addr));
            let Some(load_res) = pf_result else {
                drop(futex_bucket);
                fault_addr = Some(target.addr);
                break;
            };
            let val = match load_res {
                Ok(val) => val,
                Err(err) => {
                    drop(futex_bucket);
                    let mut woken_idx = None;
                    for (j, loc) in locations.iter().enumerate() {
                        if buckets.finish_wait(loc) && woken_idx.is_none() {
                            woken_idx = Some(j);
                        }
                    }
                    if let Some(j) = woken_idx {
                        return Ok(j);
                    }
                    return Err(err);
                }
            };
            if val != target.val {
                drop(futex_bucket);
                mismatch = true;
                break;
            }

            let loc = Arc::new(AtomicUsize::new(bucket_index));
            let item = FutexItem {
                location: loc.clone(),
                key: key.clone(),
                waker: waker.clone(),
            };
            let mut futex_bucket = futex_bucket;
            futex_bucket.add_item(item);
            drop(futex_bucket);
            locations.push(loc);
            let _ = idx;
        }

        if let Some(addr) = fault_addr {
            let mut woken_idx = None;
            for (j, loc) in locations.iter().enumerate() {
                if buckets.finish_wait(loc) && woken_idx.is_none() {
                    woken_idx = Some(j);
                }
            }
            if let Some(j) = woken_idx {
                return Ok(j);
            }
            user_space
                .vmar()
                .handle_page_fault(&PageFaultInfo::new(addr, VmPerms::READ))
                .map_err(|_| {
                    Error::with_message(
                        Errno::EFAULT,
                        "the page fault of the futex word cannot be resolved",
                    )
                })?;
            continue;
        }

        if mismatch {
            let mut woken_idx = None;
            for (j, loc) in locations.iter().enumerate() {
                if buckets.finish_wait(loc) && woken_idx.is_none() {
                    woken_idx = Some(j);
                }
            }
            if let Some(j) = woken_idx {
                return Ok(j);
            }
            return_errno_with_message!(
                Errno::EAGAIN,
                "a futex word does not contain the expected value"
            );
        }

        let result = waiter.pause_timeout(&timeout.into());
        let mut woken_idx = None;
        for (idx, loc) in locations.iter().enumerate() {
            if buckets.finish_wait(loc) && woken_idx.is_none() {
                woken_idx = Some(idx);
            }
        }
        if let Some(idx) = woken_idx {
            return Ok(idx);
        }
        if let Err(err) = result {
            return Err(err);
        }
        return_errno_with_message!(
            Errno::EINTR,
            "the current thread is interrupted by a signal"
        );
    }
}

/// This struct encodes the operation and comparison that are to be performed during
/// the futex operation with `FUTEX_WAKE_OP`.
///
/// The encoding is as follows:
///
/// +---+---+-----------+-----------+
/// |op |cmp|   oparg   |  cmparg   |
/// +---+---+-----------+-----------+
///   4   4       12          12    <== # of bits
///
/// Reference: <https://man7.org/linux/man-pages/man2/futex.2.html>.
struct FutexWakeOpEncode {
    op: FutexWakeOp,
    /// A flag indicating that the operation will use `1 << oparg`
    /// as the operand instead of `oparg` when it is set `true`.
    ///
    /// e.g. With this flag, [`FutexWakeOp::FUTEX_OP_ADD`] will be interpreted
    /// as `res = (1 << oparg) + oldval`.
    is_oparg_shift: bool,
    cmp: FutexWakeCmp,
    oparg: u32,
    cmparg: u32,
}

#[expect(non_camel_case_types)]
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, TryFromInt)]
enum FutexWakeOp {
    /// Calculate `res = oparg`.
    FUTEX_OP_SET = 0,
    /// Calculate `res = oparg + oldval`.
    FUTEX_OP_ADD = 1,
    /// Calculate `res = oparg | oldval`.
    FUTEX_OP_OR = 2,
    /// Calculate `res = oparg & !oldval`.
    FUTEX_OP_ANDN = 3,
    /// Calculate `res = oparg ^ oldval`.
    FUTEX_OP_XOR = 4,
}

#[expect(non_camel_case_types)]
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, TryFromInt)]
enum FutexWakeCmp {
    /// If (oldval == cmparg) do wake.
    FUTEX_OP_CMP_EQ = 0,
    /// If (oldval != cmparg) do wake.
    FUTEX_OP_CMP_NE = 1,
    /// If (oldval < cmparg) do wake.
    FUTEX_OP_CMP_LT = 2,
    /// If (oldval <= cmparg) do wake.
    FUTEX_OP_CMP_LE = 3,
    /// If (oldval > cmparg) do wake.
    FUTEX_OP_CMP_GT = 4,
    /// If (oldval >= cmparg) do wake.
    FUTEX_OP_CMP_GE = 5,
}

impl FutexWakeOpEncode {
    fn from_u32(bits: u32) -> Result<Self> {
        let is_oparg_shift = (bits >> 31) & 1 == 1;
        let op = FutexWakeOp::try_from((bits >> 28) & 0x7)?;
        let cmp = FutexWakeCmp::try_from((bits >> 24) & 0xf)?;
        let oparg = (bits >> 12) & 0xfff;
        let cmparg = bits & 0xfff;

        Ok(FutexWakeOpEncode {
            op,
            is_oparg_shift,
            cmp,
            oparg,
            cmparg,
        })
    }

    fn calculate_new_val(&self, old_val: u32) -> u32 {
        let oparg = if self.is_oparg_shift {
            if self.oparg > 31 {
                // Linux might return EINVAL in the future
                // Reference: https://elixir.bootlin.com/linux/v6.15.2/source/kernel/futex/waitwake.c#L211-L222
                warn!("futex_wake_op: program tries to shift op by {}", self.oparg);
            }

            1 << (self.oparg & 31)
        } else {
            self.oparg
        };

        match self.op {
            FutexWakeOp::FUTEX_OP_SET => oparg,
            FutexWakeOp::FUTEX_OP_ADD => oparg.wrapping_add(old_val),
            FutexWakeOp::FUTEX_OP_OR => oparg | old_val,
            FutexWakeOp::FUTEX_OP_ANDN => !oparg & old_val,
            FutexWakeOp::FUTEX_OP_XOR => oparg ^ old_val,
        }
    }

    fn should_wake(&self, old_val: u32) -> bool {
        match self.cmp {
            FutexWakeCmp::FUTEX_OP_CMP_EQ => old_val == self.cmparg,
            FutexWakeCmp::FUTEX_OP_CMP_NE => old_val != self.cmparg,
            FutexWakeCmp::FUTEX_OP_CMP_LT => old_val < self.cmparg,
            FutexWakeCmp::FUTEX_OP_CMP_LE => old_val <= self.cmparg,
            FutexWakeCmp::FUTEX_OP_CMP_GT => old_val > self.cmparg,
            FutexWakeCmp::FUTEX_OP_CMP_GE => old_val >= self.cmparg,
        }
    }
}

pub fn futex_wake_op(
    futex_addr_1: Vaddr,
    futex_addr_2: Vaddr,
    max_count_1: usize,
    max_count_2: usize,
    wake_op_bits: u32,
    ctx: &Context,
    visibility: FutexVisibility,
) -> Result<usize> {
    let wake_op = FutexWakeOpEncode::from_u32(wake_op_bits)?;

    let user_space = ctx.user_space();
    let futex_key_1 = FutexKey::new(
        futex_addr_1,
        FUTEX_BITSET_MATCH_ANY,
        &user_space,
        visibility,
    )?;
    let futex_key_2 = FutexKey::new(
        futex_addr_2,
        FUTEX_BITSET_MATCH_ANY,
        &user_space,
        visibility,
    )?;

    let (mut futex_bucket_1, mut futex_bucket_2, old_val) = loop {
        let (futex_bucket_1, futex_bucket_2) = lock_bucket_pairs(&futex_key_1, &futex_key_2);

        let pf_result = ctx.thread_local.with_page_fault_disabled(|| {
            user_space
                .atomic_fetch_update::<u32>(futex_addr_2, |val| wake_op.calculate_new_val(val))
        });
        if let Some(result) = pf_result {
            break (futex_bucket_1, futex_bucket_2, result?);
        }

        drop(futex_bucket_1);
        drop(futex_bucket_2);

        // The futex word is aligned on a 4-byte boundary, so it cannot cross the page boundary.
        user_space
            .vmar()
            .handle_page_fault(&PageFaultInfo::new(
                futex_addr_2,
                VmPerms::READ | VmPerms::WRITE,
            ))
            .map_err(|_| {
                Error::with_message(
                    Errno::EFAULT,
                    "the page fault of the futex word cannot be resolved",
                )
            })?;
    };

    let mut res = futex_bucket_1.remove_and_wake_items(&futex_key_1, max_count_1);
    if wake_op.should_wake(old_val) {
        let bucket = futex_bucket_2.as_mut().unwrap_or(&mut futex_bucket_1);
        res += bucket.remove_and_wake_items(&futex_key_2, max_count_2);
    }

    Ok(res)
}

/// Wakes and transfers waiters as one operation, optionally comparing the source word first.
pub(crate) fn futex_requeue(
    futex_addr: Vaddr,
    max_nwakes: usize,
    max_nrequeues: usize,
    futex_new_addr: Vaddr,
    expected: Option<u32>,
    ctx: &Context,
    visibility: FutexVisibility,
) -> Result<usize> {
    let user_space = ctx.user_space();
    loop {
        let key = FutexKey::new(futex_addr, FUTEX_BITSET_MATCH_ANY, &user_space, visibility)?;
        let new_key = FutexKey::new(
            futex_new_addr,
            FUTEX_BITSET_MATCH_ANY,
            &user_space,
            visibility,
        )?;
        let (mut source, target) = lock_bucket_pairs(&key, &new_key);
        if let Some(expected) = expected {
            let Some(word) = ctx
                .thread_local
                .with_page_fault_disabled(|| user_space.atomic_load::<u32>(futex_addr))
            else {
                drop(target);
                drop(source);
                user_space
                    .vmar()
                    .handle_page_fault(&PageFaultInfo::new(futex_addr, VmPerms::READ))
                    .map_err(|_| {
                        Error::with_message(Errno::EFAULT, "cannot read the source futex word")
                    })?;
                // The backing of a shared address may have changed while handling the fault.
                continue;
            };
            if word? != expected {
                return_errno_with_message!(Errno::EAGAIN, "the futex word changed");
            }
        }

        let woken = source.remove_and_wake_items(&key, max_nwakes);
        let moved = if let Some(mut target) = target {
            source.requeue_items_to_another_bucket(&key, &mut target, &new_key, max_nrequeues)
        } else {
            source.update_item_keys(&key, &new_key, max_nrequeues)
        };
        return Ok(woken + moved);
    }
}

static FUTEX_BUCKETS: Once<FutexBucketVec> = Once::new();

/// Gets the futex hash bucket count.
///
/// This number is calculated the same way as Linux's:
/// <https://elixir.bootlin.com/linux/v6.17/source/kernel/futex/core.c#L1981>.
fn get_bucket_count() -> usize {
    ((1 << 8) * num_cpus()).next_power_of_two()
}

fn get_futex_bucket(key: &FutexKey) -> (usize, &'static SpinLock<FutexBucket>) {
    FUTEX_BUCKETS.get().unwrap().get_bucket(key)
}

/// Locks the futex buckets associated with a given pair of keys in a consistent
/// order to avoid deadlock.
///
/// The order is defined by comparing the respective bucket indices and then locking
/// the one with the lowest index first. If both keys belong to the same bucket,
/// lock it and return the second lock guard as `None`.
fn lock_bucket_pairs(
    futex_key_1: &FutexKey,
    futex_key_2: &FutexKey,
) -> (
    SpinLockGuard<'static, FutexBucket, PreemptDisabled>,
    Option<SpinLockGuard<'static, FutexBucket, PreemptDisabled>>,
) {
    let (index_1, futex_bucket_ref_1) = get_futex_bucket(futex_key_1);
    let (index_2, futex_bucket_ref_2) = get_futex_bucket(futex_key_2);

    match index_1.cmp(&index_2) {
        core::cmp::Ordering::Equal => (futex_bucket_ref_1.lock(), None),
        core::cmp::Ordering::Less => {
            let bucket_1 = futex_bucket_ref_1.lock();
            let bucket_2 = futex_bucket_ref_2.lock();
            (bucket_1, Some(bucket_2))
        }
        core::cmp::Ordering::Greater => {
            let bucket_2 = futex_bucket_ref_2.lock();
            let bucket_1 = futex_bucket_ref_1.lock();
            (bucket_1, Some(bucket_2))
        }
    }
}

/// Initializes the futex system.
pub fn init() {
    FUTEX_BUCKETS.call_once(|| FutexBucketVec::new(get_bucket_count()));
}

struct FutexBucketVec {
    vec: Vec<SpinLock<FutexBucket>>,
}

impl FutexBucketVec {
    pub(self) fn new(size: usize) -> FutexBucketVec {
        let mut buckets = FutexBucketVec {
            vec: Vec::with_capacity(size),
        };
        for _ in 0..size {
            let bucket = SpinLock::new(FutexBucket::new());
            buckets.vec.push(bucket);
        }
        buckets
    }

    pub(self) fn get_bucket(&self, key: &FutexKey) -> (usize, &SpinLock<FutexBucket>) {
        // Since `self.size()` is known to be a power of 2, the following is
        // equivalent to `key.hash % self.size()`, buf faster.
        let index = key.hash & (self.size() - 1);
        (index, &self.vec[index])
    }

    /// A requeue can move a sleeping thread while it is entering timeout or signal cleanup.
    /// Recheck under the indicated bucket's lock, which serializes both moves and wakes.
    fn finish_wait(&self, location: &Arc<AtomicUsize>) -> bool {
        loop {
            let index = location.load(Ordering::Acquire);
            if index == WOKEN {
                return true;
            }
            let mut bucket = self.vec[index].lock();
            if location.load(Ordering::Relaxed) == index {
                let item = bucket.remove_by_location(location);
                debug_assert!(item.is_some());
                return false;
            }
        }
    }

    pub(self) fn size(&self) -> usize {
        self.vec.len()
    }
}

struct FutexBucket {
    items: Vec<FutexItem>,
}

impl FutexBucket {
    pub(self) fn new() -> FutexBucket {
        FutexBucket {
            items: Vec::with_capacity(1),
        }
    }

    pub(self) fn add_item(&mut self, item: FutexItem) {
        self.items.push(item);
    }

    pub(self) fn remove_by_location(&mut self, location: &Arc<AtomicUsize>) -> Option<FutexItem> {
        let idx = self
            .items
            .iter()
            .position(|item| Arc::ptr_eq(&item.location, location))?;
        Some(self.items.swap_remove(idx))
    }

    pub(self) fn remove_and_wake_items(&mut self, key: &FutexKey, max_count: usize) -> usize {
        let mut count = 0;

        self.items.retain(|item| {
            if item.key.match_up(key) && count < max_count && item.wake() {
                count += 1;
                false
            } else {
                true
            }
        });

        count
    }

    pub(self) fn update_item_keys(
        &mut self,
        key: &FutexKey,
        new_key: &FutexKey,
        max_count: usize,
    ) -> usize {
        let mut count = 0;
        for item in self
            .items
            .iter_mut()
            .filter(|item| item.key.match_up(key))
            .take(max_count)
        {
            item.set_key(new_key);
            count += 1;
        }
        count
    }

    pub(self) fn requeue_items_to_another_bucket(
        &mut self,
        key: &FutexKey,
        another: &mut Self,
        new_key: &FutexKey,
        max_nrequeues: usize,
    ) -> usize {
        let mut count = 0;
        let (index, _) = get_futex_bucket(new_key);
        self.items
            .extract_if(.., |item| {
                if item.key.match_up(key) && count < max_nrequeues {
                    count += 1;
                    true
                } else {
                    false
                }
            })
            .for_each(|mut extracted| {
                extracted.set_key(new_key);
                extracted.location.store(index, Ordering::Release);
                another.add_item(extracted);
            });
        count
    }
}

struct FutexItem {
    location: Arc<AtomicUsize>,
    key: FutexKey,
    waker: Arc<Waker>,
}

impl FutexItem {
    pub(self) fn create(key: FutexKey, location: Arc<AtomicUsize>) -> (Self, Waiter) {
        let (waiter, waker) = Waiter::new_pair();
        let futex_item = FutexItem {
            key,
            waker,
            location,
        };

        (futex_item, waiter)
    }

    fn set_key(&mut self, new_key: &FutexKey) {
        self.key = FutexKey {
            bitset: self.key.bitset,
            ..new_key.clone()
        };
    }

    #[must_use]
    pub(self) fn wake(&self) -> bool {
        let woken = self.waker.wake_up();
        if woken {
            self.location.store(WOKEN, Ordering::Release);
        }
        woken
    }
}

/// The identity used for futex namespace and backing selection.
#[derive(Clone, Debug)]
enum FutexIdentity {
    Private { vmar: VmarSnapshot, addr: Vaddr },
    SharedLocal { vmar: VmarSnapshot, addr: Vaddr },
    Shared { vmo: Weak<Vmo>, offset: usize },
}

/// The lookup key used for futex bucket selection and matching.
#[derive(Clone, Debug)]
struct FutexKey {
    /// A hash value deterministically computed from the futex identity.
    hash: usize,
    identity: FutexIdentity,
    bitset: FutexBitSet,
}

impl FutexKey {
    pub(self) fn new(
        addr: Vaddr,
        bitset: FutexBitSet,
        user_space: &CurrentUserSpace<'_>,
        visibility: FutexVisibility,
    ) -> Result<Self> {
        // "On all platforms, futexes are four-byte integers that must be aligned on a four-byte
        // boundary."
        // Reference: <https://man7.org/linux/man-pages/man2/futex.2.html>.
        if !addr.is_multiple_of(align_of::<u32>()) {
            return_errno_with_message!(
                Errno::EINVAL,
                "the futex word is not aligned on a four-byte boundary"
            );
        }

        let identity = match visibility {
            FutexVisibility::Private => FutexIdentity::Private {
                vmar: user_space.vmar_snapshot(),
                addr,
            },
            FutexVisibility::Shared => {
                let backing = user_space
                    .vmar()
                    .query(addr..addr + 1)
                    .iter()
                    .next()
                    .map(|mapping| mapping.futex_backing(addr))
                    .transpose()?
                    .flatten();

                backing.map_or(
                    FutexIdentity::SharedLocal {
                        vmar: user_space.vmar_snapshot(),
                        addr,
                    },
                    |(vmo, offset)| FutexIdentity::Shared { vmo, offset },
                )
            }
        };

        let hash = identity.hash();

        Ok(Self {
            hash,
            identity,
            bitset,
        })
    }

    pub(self) fn match_up(&self, another: &Self) -> bool {
        self.identity.match_up(&another.identity) && (self.bitset & another.bitset) != 0
    }
}

impl FutexIdentity {
    fn hash(&self) -> usize {
        // Use a distinct `initval` salt for each futex namespace so that
        // `Private`, `SharedLocal`, and `Shared` keys do not collapse into the
        // same buckets when their folded key material happens to match.
        match self {
            FutexIdentity::Private { vmar, addr } => {
                let vmar_id = vmar.as_ptr() as u64;
                let vmar_mix = (vmar_id as u32) ^ ((vmar_id >> 32) as u32).rotate_left(16);
                jhash::jhash_3vals(*addr as u32, (*addr >> 32) as u32, vmar_mix, 0) as usize
            }
            FutexIdentity::SharedLocal { vmar, addr } => {
                let vmar_id = vmar.as_ptr() as u64;
                let vmar_mix = (vmar_id as u32) ^ ((vmar_id >> 32) as u32).rotate_left(16);
                jhash::jhash_3vals(*addr as u32, (*addr >> 32) as u32, vmar_mix, 1) as usize
            }
            FutexIdentity::Shared { vmo, offset } => {
                let vmo_id = Weak::as_ptr(vmo) as u64;
                let vmo_mix = (vmo_id as u32) ^ ((vmo_id >> 32) as u32).rotate_left(16);
                jhash::jhash_3vals(*offset as u32, (*offset >> 32) as u32, vmo_mix, 2) as usize
            }
        }
    }

    fn match_up(&self, another: &Self) -> bool {
        match (self, another) {
            (
                FutexIdentity::Private {
                    vmar: left_vmar,
                    addr: left_addr,
                },
                FutexIdentity::Private {
                    vmar: right_vmar,
                    addr: right_addr,
                },
            )
            | (
                FutexIdentity::SharedLocal {
                    vmar: left_vmar,
                    addr: left_addr,
                },
                FutexIdentity::SharedLocal {
                    vmar: right_vmar,
                    addr: right_addr,
                },
            ) => left_addr == right_addr && left_vmar.ptr_eq(right_vmar),
            (
                FutexIdentity::Shared {
                    vmo: left_vmo,
                    offset: left_offset,
                },
                FutexIdentity::Shared {
                    vmo: right_vmo,
                    offset: right_offset,
                },
            ) => left_offset == right_offset && Weak::ptr_eq(left_vmo, right_vmo),
            _ => false,
        }
    }
}

// Reference: <https://elixir.bootlin.com/linux/v6.18.2/source/include/uapi/linux/futex.h#L11>
#[expect(non_camel_case_types)]
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, TryFromInt)]
pub enum FutexOp {
    FUTEX_WAIT = 0,
    FUTEX_WAKE = 1,
    FUTEX_FD = 2,
    FUTEX_REQUEUE = 3,
    FUTEX_CMP_REQUEUE = 4,
    FUTEX_WAKE_OP = 5,
    FUTEX_LOCK_PI = 6,
    FUTEX_UNLOCK_PI = 7,
    FUTEX_TRYLOCK_PI = 8,
    FUTEX_WAIT_BITSET = 9,
    FUTEX_WAKE_BITSET = 10,
}

bitflags! {
    // Reference: <https://elixir.bootlin.com/linux/v6.18.2/source/include/uapi/linux/futex.h#L26>
    pub struct FutexFlags : u32 {
        const FUTEX_PRIVATE         = 128;
        const FUTEX_CLOCK_REALTIME  = 256;
    }
}

pub fn futex_op_and_flags_from_u32(bits: u32) -> Result<(FutexOp, FutexFlags)> {
    const FUTEX_OP_MASK: u32 = 0x0000_000F;
    const FUTEX_FLAGS_MASK: u32 = 0xFFFF_FFF0;

    let op = {
        let op_bits = bits & FUTEX_OP_MASK;
        FutexOp::try_from(op_bits)?
    };

    let flags = {
        let flags_bits = bits & FUTEX_FLAGS_MASK;
        FutexFlags::from_bits(flags_bits)
            .ok_or_else(|| Error::with_message(Errno::EINVAL, "invalid futex flags"))?
    };

    Ok((op, flags))
}

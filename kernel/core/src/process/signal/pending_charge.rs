// SPDX-License-Identifier: MPL-2.0

//! Per-real-user accounting shared by process and thread pending queues.

use crate::{
    prelude::*,
    process::{Uid, UserNamespace},
};

// A charge may be destroyed during atomic last-reference cleanup. Registry
// operations must not sleep; disabling IRQs also prevents local reentry.
// Acquisition releases this lock before any queue is locked. Empty accounts
// are removed when their final charge is released.
static COUNTS: SpinLock<BTreeMap<(usize, u32), usize>, ostd::sync::LocalIrqDisabled> =
    SpinLock::new(BTreeMap::new());

pub(super) struct PendingCharge {
    namespace: Arc<UserNamespace>,
    uid: u32,
}

impl PendingCharge {
    pub(super) fn acquire(namespace: Arc<UserNamespace>, uid: Uid, limit: u64) -> Result<Self> {
        let uid = u32::from(uid);
        let key = (Arc::as_ptr(&namespace) as usize, uid);
        let mut counts = COUNTS.lock();
        let count = counts.get(&key).copied().unwrap_or(0);
        if count as u64 >= limit || count == usize::MAX {
            return Err(errno!(EAGAIN, "the pending signal limit is reached"));
        }
        counts.insert(key, count + 1);
        Ok(Self { namespace, uid })
    }
}

impl Drop for PendingCharge {
    fn drop(&mut self) {
        let key = (Arc::as_ptr(&self.namespace) as usize, self.uid);
        let mut counts = COUNTS.lock();
        let count = counts.get_mut(&key).unwrap();
        *count -= 1;
        if *count == 0 {
            counts.remove(&key);
        }
    }
}

#[cfg(ktest)]
mod tests {
    use core::sync::atomic::{AtomicBool, Ordering};

    use ostd::{
        cpu::{CpuId, all_cpus},
        prelude::ktest,
        task::{Task, TaskOptions},
    };

    use super::*;

    static READY: AtomicBool = AtomicBool::new(false);
    static STARTED: AtomicBool = AtomicBool::new(false);

    // A bounded remote critical section establishes contention without
    // depending on the kernel-test runner's single-CPU FIFO task placement.
    fn hold_account_for_cleanup() {
        let _account_guard = COUNTS.lock();
        READY.store(true, Ordering::Release);
        let mut observed = false;
        for _ in 0..20_000_000 {
            if STARTED.load(Ordering::Acquire) {
                observed = true;
                break;
            }
            core::hint::spin_loop();
        }
        assert!(observed, "the second CPU did not begin charge cleanup");
        for _ in 0..1_000_000 {
            core::hint::spin_loop();
        }
    }

    /// Last-reference cleanup must release a charge without sleeping when
    /// another CPU is updating the same UID's pending-signal account.
    #[ktest]
    fn release_charge_in_atomic_context_under_contention() {
        if ostd::cpu::num_cpus() < 2 {
            return;
        }
        let namespace = UserNamespace::initial_for_ktest().clone();
        let uid = Uid::new(60001);
        let charge = PendingCharge::acquire(namespace.clone(), uid, 1).unwrap();
        READY.store(false, Ordering::Relaxed);
        STARTED.store(false, Ordering::Relaxed);
        // A runnable peer makes a sleeping lock take the actual context-switch
        // path, rather than busy-polling in an otherwise empty test runqueue.
        let peer_done = Arc::new(AtomicBool::new(false));
        let mark_done = peer_done.clone();
        let peer = Arc::new(
            TaskOptions::new(move || mark_done.store(true, Ordering::Release))
                .build()
                .unwrap(),
        );
        let preempt_guard = ostd::task::disable_preempt();
        peer.start();
        let current_cpu = CpuId::current_racy();
        let remote_cpu = all_cpus().find(|cpu| *cpu != current_cpu).unwrap();
        let pending = ostd::smp::inter_processor_call(&remote_cpu.into(), hold_account_for_cleanup);
        let mut ready = false;
        for _ in 0..20_000_000 {
            if READY.load(Ordering::Acquire) {
                ready = true;
                break;
            }
            core::hint::spin_loop();
        }
        assert!(ready, "the remote critical section did not start");
        {
            let _irq_guard = ostd::irq::disable_local();
            STARTED.store(true, Ordering::Release);
            drop(charge);
        }
        drop(preempt_guard);
        pending.wait();
        while !peer_done.load(Ordering::Acquire) {
            Task::yield_now();
        }
        drop(PendingCharge::acquire(namespace, uid, 1).unwrap());
    }
}

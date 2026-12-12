// SPDX-License-Identifier: MPL-2.0

//! The implementation of robust list is from occlum.

use ostd::{mm::VmIo, task::Task};

use crate::{
    prelude::*,
    process::posix_thread::futex::{FutexVisibility, futex_wake},
    thread::Tid,
};

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
struct RobustList {
    next: Vaddr, // *const Robust list
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod)]
pub(crate) struct RobustListHead {
    /// Linked list of lock entries
    ///
    /// If it points to the head of the list, then it is the end of the list.
    /// If it is an invalid user space pointer or a null pointer, stop iterating
    /// the list.
    list: RobustList,
    /// Specifies the offset from the address of the lock entry to the address
    /// of the futex.
    futex_offset: isize,
    /// Contains transient copy of the address of the lock entry, during list
    /// insertion and removal.
    list_op_pending: Vaddr, // *const RobustList
}

/// Walks a live userspace list, bounded even if userspace supplies a cycle.
///
/// PI-tagged entries are skipped: PI locking itself is not supported. A fault
/// terminates the walk, just as it does on Linux. No user memory is accessed
/// while holding a PID-table or scheduler lock.
pub(super) fn wake_robust_list(head_address: Vaddr, tid: Tid) {
    let task = Task::current().unwrap();
    let user_space = CurrentUserSpace::new(task.as_thread_local().unwrap());
    let Ok(head) = user_space.read_val::<RobustListHead>(head_address) else {
        return;
    };
    // The low bit tags a PI futex, not part of the entry address.
    let pending = head.list_op_pending & !1;
    let mut entry = head.list.next;
    for _ in 0..2048 {
        let address = entry & !1;
        if address == head_address {
            break;
        }
        let next = user_space.read_val::<RobustList>(address);
        if address != pending && entry & 1 == 0 {
            let Some(futex) = address.checked_add_signed(head.futex_offset) else {
                return;
            };
            if wake_robust_futex(futex, tid, false).is_err() {
                return;
            }
        }
        let Ok(next) = next else {
            return;
        };
        entry = next.next;
    }
    if pending != 0 && head.list_op_pending & 1 == 0 {
        if let Some(futex) = pending.checked_add_signed(head.futex_offset) {
            let _ = wake_robust_futex(futex, tid, true);
        }
    }
}

const FUTEX_WAITERS: u32 = 0x8000_0000;
const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
const FUTEX_TID_MASK: u32 = 0x3FFF_FFFF;

/// Attempts to wake a robust futex owned by the given thread.
///
/// If the futex at `futex_addr` is still owned by `tid`, it is marked with
/// `FUTEX_OWNER_DIED` and one waiter (if any) is woken.
/// If the futex is owned by another thread, the operation is canceled.
fn wake_robust_futex(futex_addr: Vaddr, tid: Tid, pending: bool) -> Result<()> {
    if !futex_addr.is_multiple_of(align_of::<u32>()) {
        return Err(errno!(
            EINVAL,
            "the futex word is not aligned on a four-byte boundary"
        ));
    }

    let task = Task::current().unwrap();
    let user_space = CurrentUserSpace::new(task.as_thread_local().unwrap());

    // Instantiate a reader and a writer pointing at the same `futex_addr`, set up
    // for the same length: the length of an `u32`.
    let (reader, writer) = user_space.reader_writer(futex_addr, size_of::<u32>())?;

    let mut old_val: u32 = reader.atomic_load()?;
    loop {
        // Death during unlock can leave waiters asleep after the owner cleared
        // the word. Wake one without falsely marking the unlocked mutex dead.
        if pending && old_val & FUTEX_TID_MASK == 0 {
            futex_wake(futex_addr, 1, FutexVisibility::Shared)?;
            break;
        }
        // This futex may be held by another thread. If so, do nothing.
        if old_val & FUTEX_TID_MASK != tid {
            break;
        }

        let new_val = (old_val & FUTEX_WAITERS) | FUTEX_OWNER_DIED;
        match writer.atomic_compare_exchange(&reader, old_val, new_val)? {
            (cur_val, false) => old_val = cur_val, // Try again with `cur_val`.
            (_, true) => {
                // Wake up one waiter and break out from the loop.
                if new_val & FUTEX_WAITERS != 0 {
                    debug!("wake the robust futex at {:#x}", futex_addr);
                    futex_wake(futex_addr, 1, FutexVisibility::Shared)?;
                }
                break;
            }
        }
    }

    Ok(())
}

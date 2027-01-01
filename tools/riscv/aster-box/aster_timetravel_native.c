// SPDX-License-Identifier: MPL-2.0
// libaster_timetravel.so: Tiny C bridge for Asterinas M4 Kernel COW VM Time-Travel
// (PR_ASTER_VM_CHECKPOINT / PR_ASTER_VM_RESTORE / PR_ASTER_VM_DROP).
//
// Provides a clean C-ABI interface usable from Python ctypes without signal/stack pitfalls,
// plus a MAP_SHARED mailbox page that survives MAP_PRIVATE COW page-table rewinds.

#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <time.h>

#define PR_ASTER_VM_CHECKPOINT 0x53540001
#define PR_ASTER_VM_RESTORE    0x53540002
#define PR_ASTER_VM_DROP       0x53540003

long aster_vm_checkpoint(void) {
    return prctl(PR_ASTER_VM_CHECKPOINT, 0, 0, 0, 0);
}

int aster_vm_restore(uint64_t snap_id) {
    return (int)prctl(PR_ASTER_VM_RESTORE, (unsigned long)snap_id, 0, 0, 0);
}

int aster_vm_drop(uint64_t snap_id) {
    return (int)prctl(PR_ASTER_VM_DROP, (unsigned long)snap_id, 0, 0, 0);
}

void *aster_shared_mailbox_alloc(size_t size) {
    void *p = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    return (p == MAP_FAILED) ? NULL : p;
}

int aster_shared_mailbox_free(void *ptr, size_t size) {
    return munmap(ptr, size);
}

uint64_t aster_monotonic_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

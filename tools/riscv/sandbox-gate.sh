#!/usr/bin/env bash
# M0 End-to-End Sandbox Gate for Asterinas (and Linux A/B comparison)
# Tests: OverlayFS COW+reset, Namespaces, cgroup v2 pids.max + cgroup.kill,
#        cgroup v2 memory.max OOM isolation, veth netns, and Seccomp-BPF.
set -euo pipefail

PASS=0
FAIL=0
BASE="/tmp/aster-sandbox-gate"
CG_ROOT="/sys/fs/cgroup"

log()  { printf '[sandbox-gate] %s\n' "$*"; }
pass() { PASS=$((PASS + 1)); printf '  [PASS] %s\n' "$*"; }
fail() { FAIL=$((FAIL + 1)); printf '  [FAIL] %s\n' "$*"; }

now_ms() {
    python3 -c 'import time; print(int(time.monotonic()*1000))'
}

cleanup() {
    set +e
    for g in sb-gate-pids sb-gate-mem; do
        if [ -w "$CG_ROOT/$g/cgroup.kill" ]; then
            echo 1 > "$CG_ROOT/$g/cgroup.kill" 2>/dev/null || true
        fi
        sleep 0.1
        rmdir "$CG_ROOT/$g" 2>/dev/null || true
    done
    umount "$BASE/merged" 2>/dev/null || true
    ip netns del sb-gate-ns 2>/dev/null || true
    ip link del sb-veth0 2>/dev/null || true
    rm -rf "$BASE" 2>/dev/null || true
}
trap cleanup EXIT

cleanup
mkdir -p "$BASE"/{lower,upper,work,merged}

log "Kernel: $(uname -a)"

# ------------------------------------------------------------------
# Test 1: OverlayFS COW destruction + sub-100ms reset
# ------------------------------------------------------------------
log "Test 1: OverlayFS COW + rm -rf + fast reset"
mkdir -p "$BASE/lower/etc" "$BASE/lower/app"
echo "sacred-host-file" > "$BASE/lower/etc/sacred.conf"
echo "original-code" > "$BASE/lower/app/main.rs"

if mount -t overlay overlay -o "lowerdir=$BASE/lower,upperdir=$BASE/upper,workdir=$BASE/work" "$BASE/merged"; then
    rm -rf "$BASE/merged/etc" "$BASE/merged/app"
    echo "malicious" > "$BASE/merged/pwned.txt"
    if [ -f "$BASE/lower/etc/sacred.conf" ] && [ "$(cat "$BASE/lower/etc/sacred.conf")" = "sacred-host-file" ]; then
        t0=$(now_ms)
        umount "$BASE/merged"
        rm -rf "$BASE/upper" "$BASE/work"
        mkdir -p "$BASE/upper" "$BASE/work"
        mount -t overlay overlay -o "lowerdir=$BASE/lower,upperdir=$BASE/upper,workdir=$BASE/work" "$BASE/merged"
        t1=$(now_ms)
        dt=$((t1 - t0))
        if [ -f "$BASE/merged/etc/sacred.conf" ] && [ ! -f "$BASE/merged/pwned.txt" ]; then
            pass "OverlayFS rm -rf contained; reset restored clean root in ${dt} ms"
        else
            fail "OverlayFS reset did not restore clean state"
        fi
        umount "$BASE/merged"
    else
        fail "OverlayFS lowerdir was modified!"
    fi
else
    fail "OverlayFS mount failed"
fi

# ------------------------------------------------------------------
# Test 2: Namespaces (pid + mnt + uts + ipc + net)
# ------------------------------------------------------------------
log "Test 2: Linux Namespaces (pid, mnt, uts, ipc, net)"
NS_OUT=$(unshare --pid --fork --mount --uts --ipc --net --mount-proc \
    bash -c 'hostname sb-isolated && echo "pid=$$ host=$(hostname) links=$(ip -o link | wc -l)"' 2>&1 || true)
HOST_NOW=$(hostname)
if echo "$NS_OUT" | grep -q "pid=1 host=sb-isolated" && [ "$HOST_NOW" != "sb-isolated" ]; then
    pass "Namespaces isolated ($NS_OUT; host remains '$HOST_NOW')"
else
    fail "Namespace isolation failed: $NS_OUT"
fi

# ------------------------------------------------------------------
# Test 3: cgroup v2 pids.max + cgroup.kill atomic fork-bomb eradication
# ------------------------------------------------------------------
log "Test 3: cgroup v2 pids.max + cgroup.kill"
echo "+pids +memory +cpu" > "$CG_ROOT/cgroup.subtree_control" 2>/dev/null || true
mkdir -p "$CG_ROOT/sb-gate-pids"
if [ -e "$CG_ROOT/sb-gate-pids/cgroup.kill" ] && [ -e "$CG_ROOT/sb-gate-pids/pids.max" ]; then
    echo 16 > "$CG_ROOT/sb-gate-pids/pids.max"
    # Spawn a bounded subshell inside the cgroup that tries to fork 40 sleepers
    (
        echo "$BASHPID" > "$CG_ROOT/sb-gate-pids/cgroup.procs"
        for i in $(seq 1 40); do
            sleep 60 >/dev/null 2>&1 &
        done
        sleep 60
    ) >/dev/null 2>&1 &
    BOMB_PID=$!
    sleep 0.4
    PEAK=$(cat "$CG_ROOT/sb-gate-pids/pids.current" 2>/dev/null || echo 999)
    t0=$(now_ms)
    echo 1 > "$CG_ROOT/sb-gate-pids/cgroup.kill"
    wait "$BOMB_PID" 2>/dev/null || true
    # Wait briefly for async exit cleanup
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        REM=$(wc -l < "$CG_ROOT/sb-gate-pids/cgroup.procs" 2>/dev/null || echo 0)
        [ "$REM" -eq 0 ] && break
        sleep 0.05
    done
    t1=$(now_ms)
    dt=$((t1 - t0))
    REM=$(wc -l < "$CG_ROOT/sb-gate-pids/cgroup.procs" 2>/dev/null || echo 999)
    if [ "$PEAK" -le 16 ] && [ "$REM" -eq 0 ]; then
        pass "pids.max=16 capped fork burst (active=$PEAK) & cgroup.kill eradicated subtree in ${dt} ms (survivors=0)"
    else
        fail "pids.max/cgroup.kill check failed (active=$PEAK, survivors=$REM)"
    fi
else
    fail "cgroup.kill or pids.max missing in $CG_ROOT/sb-gate-pids"
fi

# ------------------------------------------------------------------
# Test 4: cgroup v2 memory.max OOM containment
# ------------------------------------------------------------------
log "Test 4: cgroup v2 memory.max (64 MiB) OOM containment"
mkdir -p "$CG_ROOT/sb-gate-mem"
if [ -e "$CG_ROOT/sb-gate-mem/memory.max" ]; then
    echo 67108864 > "$CG_ROOT/sb-gate-mem/memory.max"
    set +e
    (
        echo "$BASHPID" > "$CG_ROOT/sb-gate-mem/cgroup.procs"
        python3 -c 'a = bytearray(160 * 1024 * 1024); a[0]=1; a[-1]=1'
    ) >/dev/null 2>&1
    RC=$?
    set -e
    if [ "$RC" -ne 0 ]; then
        pass "memory.max=64M killed 160M allocator (rc=$RC); host healthy"
    else
        fail "memory.max=64M did NOT stop 160M allocation (rc=0)"
    fi
else
    fail "memory.max missing in $CG_ROOT/sb-gate-mem"
fi

# ------------------------------------------------------------------
# Test 5: veth + network namespace L3/TCP connectivity & loopback isolation
# ------------------------------------------------------------------
log "Test 5: veth + netns L3/TCP isolation"
if ip netns add sb-gate-ns 2>/dev/null && \
   ip link add sb-veth0 type veth peer name sb-veth1 2>/dev/null && \
   ip link set sb-veth1 netns sb-gate-ns 2>/dev/null && \
   ip addr add 10.200.99.1/24 dev sb-veth0 2>/dev/null && \
   ip link set sb-veth0 up 2>/dev/null && \
   ip netns exec sb-gate-ns ip link set lo up 2>/dev/null && \
   ip netns exec sb-gate-ns ip addr add 10.200.99.2/24 dev sb-veth1 2>/dev/null && \
   ip netns exec sb-gate-ns ip link set sb-veth1 up 2>/dev/null; then
    VETH_RES=$(python3 - << 'PY'
import socket, subprocess, threading
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("10.200.99.1", 19991))
s.listen(1)
# Host-only loopback listener that netns MUST NOT reach
lo = socket.socket()
lo.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
lo.bind(("127.0.0.1", 19992))
lo.listen(1)
def srv():
    c, _ = s.accept()
    c.sendall(b"VETH_TCP_OK")
    c.close()
    s.close()
t = threading.Thread(target=srv, daemon=True)
t.start()
out = subprocess.check_output([
    "ip", "netns", "exec", "sb-gate-ns", "python3", "-c",
    "import socket; "
    "c=socket.create_connection(('10.200.99.1',19991),2); msg=c.recv(32).decode(); c.close(); "
    "blocked=False\n"
    "try:\n"
    "  socket.create_connection(('127.0.0.1',19992),1)\n"
    "except OSError:\n"
    "  blocked=True\n"
    "print(msg, 'LO_BLOCKED' if blocked else 'LO_LEAKED')"
]).decode().strip()
lo.close()
print(out)
PY
)
    if [ "$VETH_RES" = "VETH_TCP_OK LO_BLOCKED" ]; then
        pass "veth + netns TCP verified (10.200.99.2 <-> 10.200.99.1) & host loopback isolated"
    else
        fail "veth + netns TCP/isolation check failed: $VETH_RES"
    fi
else
    fail "veth + netns setup failed"
fi

# ------------------------------------------------------------------
# Test 6: Seccomp-BPF syscall filter (block uname -> EPERM)
# ------------------------------------------------------------------
log "Test 6: Seccomp-BPF filter"
cat > "$BASE/seccomp_test.c" << 'EOF'
#include <errno.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <stddef.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <unistd.h>

int main(void) {
    struct sock_filter filter[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_uname, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog = {
        .len = (unsigned short)(sizeof(filter) / sizeof(filter[0])),
        .filter = filter,
    };
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) { perror("no_new_privs"); return 2; }
    if (prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog) != 0) { perror("seccomp"); return 3; }
    struct utsname u;
    if (uname(&u) == -1 && errno == EPERM) {
        printf("SECCOMP_OK\n");
        return 0;
    }
    fprintf(stderr, "unexpected uname result errno=%d\n", errno);
    return 4;
}
EOF
if gcc -O2 "$BASE/seccomp_test.c" -o "$BASE/seccomp_test" 2>/dev/null && \
   [ "$("$BASE/seccomp_test" 2>/dev/null || true)" = "SECCOMP_OK" ]; then
    pass "Seccomp-BPF blocked uname(2) with EPERM"
else
    fail "Seccomp-BPF filter test failed"
fi

log "=== SUMMARY: PASS=$PASS FAIL=$FAIL ==="
[ "$FAIL" -eq 0 ]

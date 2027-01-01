#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Run a real open-source Coding Agent (dsh / pi) inside an isolated Asterinas aster-box sandbox
# against any real Git repository, with host-side API key injection (0 real keys in sandbox)
# and instant OverlayFS COW snapshot/rollback.
#
# Usage:
#   DEEPSEEK_API_KEY=sk-... ./run-agent-on-repo.sh dsh /path/to/repo "Fix the failing test"
#   DEEPSEEK_API_KEY=sk-... ./run-agent-on-repo.sh pi  /path/to/repo "Fix the failing test"
set -euo pipefail

AGENT="${1:?Usage: $0 <dsh|pi> <repo_dir> <prompt>}"
REPO_DIR="${2:?Usage: $0 <dsh|pi> <repo_dir> <prompt>}"
PROMPT="${3:?Usage: $0 <dsh|pi> <repo_dir> <prompt>}"

export ASTER_BOX_STATE="${ASTER_BOX_STATE:-/tmp/aster-box-agent}"
BOX_NAME="agent-${AGENT}-$$"
SNAP_NAME="${BOX_NAME}-pre"
PROXY_PORT="${ASTER_BOX_PROXY_PORT:-18185}"

cleanup() {
    set +e
    [ -n "${PRX_PID:-}" ] && kill "$PRX_PID" 2>/dev/null || true
    aster-box rm "$BOX_NAME" >/dev/null 2>&1 || true
    rm -rf "$ASTER_BOX_STATE/snapshots/$SNAP_NAME" 2>/dev/null || true
}
trap cleanup EXIT

if [ -z "${DEEPSEEK_API_KEY:-}" ]; then
    echo "ERROR: Please export DEEPSEEK_API_KEY on the host (it stays on host and is never exposed inside the sandbox)." >&2
    exit 2
fi

UPSTREAM="${ASTER_BOX_UPSTREAM:-https://api.deepseek.com/anthropic}"
if [ "$AGENT" = "pi" ]; then
    UPSTREAM="${ASTER_BOX_UPSTREAM:-https://api.deepseek.com}"
fi

# 1. Start host-side key-injection proxy (sandbox only sees placeholder token)
ASTER_BOX_UPSTREAM="$UPSTREAM" aster-box proxy --host 127.0.0.1 --port "$PROXY_PORT" </dev/null >/tmp/${BOX_NAME}-proxy.log 2>&1 &
PRX_PID=$!
sleep 0.4

# 2. Create isolated Safe-Rust sandbox + copy repo + snapshot before agent runs
aster-box init >/dev/null
aster-box new "$BOX_NAME" --mem 1536 --pids 128 --proxy "http://127.0.0.1:${PROXY_PORT}"
MERGED="$ASTER_BOX_STATE/boxes/$BOX_NAME/merged"
cp -a "$REPO_DIR" "$MERGED/work/repo"
[ -d /var/lib/asterinas-dsh/home/.dsh ] && cp -a /var/lib/asterinas-dsh/home/.dsh "$MERGED/root/.dsh"
aster-box snapshot "$BOX_NAME" "$SNAP_NAME" >/dev/null

# 3. Launch real open-source Agent inside the sandbox
case "$AGENT" in
    dsh)
        if [ ! -x /tmp/asterinas-dsh-runtime/bin/node ]; then
            mkdir -p /tmp/asterinas-dsh-runtime
            tar --no-same-owner -xzf /opt/asterinas-dsh/runtime.tar.gz -C /tmp/asterinas-dsh-runtime
        fi
        aster-box exec --bind-dsh "$BOX_NAME" -- bash -c "
            cd /work/repo
            export HOME=/root DSH_HOME=/root/.dsh PATH=/app/bin:/app/node_modules/.bin:/usr/bin:/bin
            /app/bin/node --expose-internals /app/node_modules/.bin/dsh headless --permission-mode danger-full-access --approval-policy never $(printf '%q' "$PROMPT")
        "
        ;;
    pi)
        aster-box exec --bind-dsh "$BOX_NAME" -- bash -c "
            cd /work/repo
            export HOME=/root PATH=/app/bin:/app/node_modules/.bin:/usr/local/bin:/usr/bin:/bin
            pi -p $(printf '%q' "$PROMPT")
        "
        ;;
    *)
        echo "Unsupported agent: $AGENT (expected dsh or pi)" >&2
        exit 2
        ;;
esac

echo "=== GIT DIFF PRODUCED INSIDE ISOLATED SANDBOX ==="
aster-box exec "$BOX_NAME" -- bash -c "cd /work/repo && git diff" || true

#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Cross-build the static riscv64-musl fio used by ram_bench.sh.
set -euo pipefail
REPO_ROOT="$(cd "${BASH_SOURCE[0]%/*}/../../.." && pwd)"
SRC="${REPO_ROOT}/target/perf/fio-src"
OUT="${REPO_ROOT}/target/perf/fio-bin"
REV=52315cbbe713ec2895e0d9228b3052fb534871bd
if [ ! -d "${SRC}" ]; then
    git clone --no-checkout https://github.com/axboe/fio.git "${SRC}"
    git -C "${SRC}" checkout --detach "$REV"
fi
cd "${SRC}"
test "$(git rev-parse HEAD)" = "$REV" || { echo "expected fio revision $REV" >&2; exit 1; }
export LDFLAGS="-L/usr/riscv64-linux-gnu/lib"
./configure --cc=riscv64-linux-musl-gcc --build-static --cpu=riscv64 --disable-native \
    --disable-shm --disable-numa --disable-rdma --disable-rados --disable-rbd \
    --disable-http --disable-gfapi --disable-libnfs --disable-pmem --disable-libzbc \
    --disable-isal --disable-libblkio --disable-tcmalloc --disable-dfs \
    --extra-cflags="-L/usr/riscv64-linux-gnu/lib -idirafter /usr/riscv64-linux-gnu/include"
make -j"${JOBS:-4}"
mkdir -p "${OUT}"
cp fio "${OUT}/fio"
riscv64-linux-gnu-strip "${OUT}/fio" 2>/dev/null || true
echo "built ${OUT}/fio"

#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Populate an unpacked, disposable RV64 RAM root in the build container.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
bin="$here/../../../target/perf"
root=${1:?pass a disposable initramfs root}
[[ -d "$root" && "$(realpath "$root")" != / && -f "$root/init" ]]
[[ ! -L "$root/samples" && ! -e "$root/samples/ram_bench" ]]
mkdir "$root/bench"
mkdir -p "$root/samples"
install -m 755 "$bin/lmbench-subset"/{lat_syscall,lat_pipe,lat_ctx,lat_proc} "$root/bench/"
install -m 755 "$bin/fio-bin/fio" "$root/bench/fio"
riscv64-linux-gnu-strip "$root/bench/fio"
riscv64-linux-gnu-gcc -O2 -Wall -Werror -s "$here/watch.c" -o "$root/bench/watch"
# lat_proc exec requires a working executable at /tmp/hello.
echo 'int main(void){return 0;}' | riscv64-linux-gnu-gcc -x c -static -s -o "$root/bench/hello" -
install -m 755 "$here/ram_bench.sh" "$root/samples/ram_bench"
sha256sum "$root"/bench/* "$root/samples/ram_bench"

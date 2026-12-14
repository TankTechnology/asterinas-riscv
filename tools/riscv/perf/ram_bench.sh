#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
# Run only as a disposable RAM guest, never on a live user's /tmp.
set -eu
grep -q 'megrez.ram_closeout=' /proc/cmdline
grep -q ' /tmp tmpfs ' /proc/mounts
test ! -e /tmp/hello
test ! -e /tmp/hello-s
test ! -e /tmp/scene
mkdir -m 700 /tmp/scene
cp /bench/hello /tmp/hello
cp /bench/hello /tmp/hello-s
cd /tmp/scene
export ENOUGH=10000
timeout -k 1 15 /bench/fio --name=setup --filename=sample --rw=write --size=8M --bs=128k --ioengine=psync --direct=0 --eta=never --minimal --thread=1 > /tmp/scene/setup.log
measure() {
    key=$1
    shift
    echo "SAMPLE_BEGIN $key $round $mode"
    case "$key" in
        read|randread|write)
            # The UART may drop long lines before the write fields.
            timeout -k 1 15 "$@" >fio.out
            awk -F';' -v name="$key" '
                $1 == 3 && $3 == name && $5 == 0 && NF >= 50 {
                    base = name == "write" ? 47 : 6
                    if ($base > 0 && $(base+1) > 0 && $(base+3) > 0) {
                        print "FIO_KIB_S", name, $(base+1)
                        rows++
                    }
                }
                END { if (rows != 1) exit 1 }
            ' fio.out
            ;;
        *) timeout -k 1 15 "$@" 2>&1 ;;
    esac
    echo "SAMPLE_END $key $round $mode"
}
for round in 1 2 3; do
    order="off on"
    if test "$round" = 2; then order="on off"; fi
    for mode in $order; do
        if test "$mode" = on; then
            /bench/watch &
            monitor=$!
        fi
        for rw in read randread write; do
            measure "$rw" /bench/fio --name="$rw" --filename=sample --rw="$rw" \
                --size=8M --bs=4k --ioengine=psync --iodepth=1 --direct=0 \
                --runtime=1 --time_based --group_reporting --eta=never --minimal --thread=1
        done
        measure syscall /bench/lat_syscall -N 3 null
        measure pipe /bench/lat_pipe -N 3
        measure switch /bench/lat_ctx -N 3 -s 64 4
        measure exec /bench/lat_proc -N 3 exec
        if test "$mode" = on; then
            kill "$monitor"
            wait "$monitor"
        fi
    done
done
echo RAM_BENCH_PASS

#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Exercise the Debian tools and Megrez launchers independently, offline.
set -euo pipefail
test "$(id -u)" -ne 0
umask 077
work=$(mktemp -d /tmp/megrez-rust.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
cd "$work"
mkdir src
cat > Cargo.toml <<'TOML'
[package]
name = "megrez_check"
version = "0.1.0"
edition = "2021"
TOML

for bin in /usr/bin /usr/local/bin; do
    echo "Testing $bin"
    mkdir "$work/home"
    printf '#[test]\nfn addition(){assert_eq!(2+2,4);}\n' > src/lib.rs
    env -i HOME="$work/home" PATH="$bin:/usr/bin:/bin" LC_ALL=C \
        CARGO_NET_OFFLINE=true /bin/bash -eu -o pipefail -c '
        for tool in rustc cargo rustfmt rust-analyzer cargo-fmt cargo-clippy clippy-driver; do
            test "$(command -v "$tool")" = "$1/$tool"
        done
        for tool in rustc cargo rustfmt rust-analyzer; do
            "$tool" --version
        done
        cargo fmt
        grep -Fxq "    assert_eq!(2 + 2, 4);" src/lib.rs
        cargo fmt --check
        cargo clippy --offline --tests -j1 -- -D warnings
        cargo test --offline --lib -j1 | tee result
        grep -Fq "test result: ok. 1 passed; 0 failed;" result
    ' check "$bin"
    rm -rf -- target home
done

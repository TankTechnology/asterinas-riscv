# Reproducing the Megrez LTP gate

The frozen syscall selection lives in [syscalls-m27.txt](manifests/syscalls-m27.txt).
Changes to the upstream conformance list do not change this selection.
Record the kernel digest, suite, manifest digest, CPU count and binary availability
alongside each run. Keep missing binaries separate from guest failures.

Use the [operator guide](README.md) for the full build commands.
The toolchain pins from the August 2026 gate are as follows.

- LTP tag `20260529`.
- The Arch package `musl-riscv64-1.2.6-1-x86_64.pkg.tar.zst` must have
  SHA-256 `0797f54b48c415739bb5360739bc8f9dc8b2019e01de86d89c2859810200b589`.
  Verify it before extracting into the local toolchain directory.
- The RISC-V cross image needs `autoconf automake linux-libc-dev-riscv64-cross`
  and the pinned musl wrapper and sysroot. Use the image's VDSO directory.
  The GNU UAPI headers are a fallback after musl headers.

Run `make test_riscv_ltp_unit` before building a package.
Supply the kernel image via `ASTERINAS_RISCV_BOOTI` to `make test_riscv_ltp`.
The gate defaults to four CPUs, independent of the kernel Makefile's SMP default.

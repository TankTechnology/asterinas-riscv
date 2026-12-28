# SPDX-License-Identifier: MPL-2.0

# =========================== Makefile options. ===============================

# Global build options.
TARGET_ARCH ?= x86_64
BENCHMARK ?= none
BOOT_METHOD ?= grub-rescue-iso
BOOT_PROTOCOL ?= multiboot2
ENABLE_KVM ?= 1
INTEL_TDX ?= 0
ACCEPT_MEMORY_MODE ?= lazy
MEM ?= 8G
OVMF ?= on
RELEASE ?= 0
RELEASE_LTO ?= 0
LOG_LEVEL ?= error
SCHEME ?= ""
SMP ?= 1
OSTD_TASK_STACK_SIZE_IN_PAGES ?= 64
FEATURES ?=
NO_DEFAULT_FEATURES ?= 0
COVERAGE ?= 0
INITRAMFS ?= on
CMDLINE ?=

# Specify the primary system console (supported: tty0, ttyS0, hvc0).
# - tty0: The active virtual terminal (VT).
# - ttyS0: The serial (UART) terminal.
# - hvc0: The virtio-console terminal.
# Asterinas will automatically fall back to tty0 if hvc0 is not available.
# Note that currently the virtual terminal (tty0) can only work with
# linux-efi-handover64 and linux-efi-pe64 boot protocol.
ifeq ($(SCHEME), sifive_u)
CONSOLE ?= ttyS0
else
CONSOLE ?= hvc0
endif
# End of global build options.

# GDB debugging and profiling options.
GDB_TCP_PORT ?= 1234
GDB_PROFILE_FORMAT ?= flame-graph
GDB_PROFILE_COUNT ?= 200
GDB_PROFILE_INTERVAL ?= 0.1
# End of GDB options.

# The Makefile provides a way to run arbitrary tests in the kernel
# mode using the kernel command line.
# Here are the options for the auto test feature.
AUTO_TEST ?= none
# Specify whether to build conformance tests under `test/initramfs/src/conformance`.
ENABLE_CONFORMANCE_TEST ?= false
CONFORMANCE_TEST_SUITE ?= ltp
CONFORMANCE_TEST_WORKDIR ?= /tmp
# Comma-separated extra blocklists for conformance runners.
# - `gvisor` treats each entry as a directory relative to its runner directory,
#   and loads a per-test blocklist file from that directory.
# - `kselftest` treats each entry as a blocklist file relative to its runner
#   directory, and appends that file directly.
CONFORMANCE_TEST_EXTRA_BLOCKLISTS ?= ""
# Comma-separated tests to run within the selected conformance suite.
#
# This variable allows one to select one or multiple tests to run.
# When this environment variable is present,
# the blocklist of a conformance test will be ignored.
#
# - gvisor:    a test *binary* name, e.g. `epoll_test` (narrow the cases inside
#              it with `CONFORMANCE_TEST_GVISOR_FILTER`).
# - kselftest: a `<collection>:<case>` entry, e.g. `timers:posix_timers`.
# - ltp:       a syscall testcase id, e.g. `rename01`.
# - pjdfstest: a test case path, e.g. `rename/24.t`.
# - xfstests:  a test id, e.g. `generic/001`.
CONFORMANCE_TEST_SELECTOR ?= ""
# gVisor-only positive gtest filter, applied inside one selected gVisor test
# binary, e.g. `EpollTest.CloseFile:EpollTest.Oneshot`.
CONFORMANCE_TEST_GVISOR_FILTER ?= ""
# Parameters for xfstests.
XFSTESTS_FS_TYPE ?= ext2
XFSTESTS_RUNLIST ?= short.list
XFSTESTS_DISK_SIZE ?= 12G

# Parameters for pjdfstest. Supported value: 'ext2', 'ramfs'.
PJDFSTEST_FS_TYPE ?= ext2

# Specify whether to build regression tests under `test/initramfs/src/regression`.
ENABLE_REGRESSION_TEST ?= false
# End of auto test features.

# Network settings
# NETDEV possible values are user, tap, and none. SCHEME=microvm does not support none.
NETDEV ?= user
VHOST ?= off
# The name server listed by /etc/resolv.conf inside the Asterinas VM
DNS_SERVER ?= none
# End of network settings

# Virtio-fs settings. Set VIRTIOFS=on to attach a virtio-fs device. Set
# VIRTIOFS_SCRATCH=on to attach a second device (requires VIRTIOFS=on).
# VIRTIOFS_CACHE accepts auto, always, never, or metadata.
VIRTIOFS ?= off
VIRTIOFS_SCRATCH ?= off
VIRTIOFS_CACHE ?= auto
# End of Virtio-fs settings.

# NixOS settings
NIXOS_DISK_SIZE_IN_MB ?= 16384
NIXOS_DISABLE_SYSTEMD ?= false
# The following option is only effective when NIXOS_DISABLE_SYSTEMD is set to 'true'.
# Use a login shell to ensure that environment variables are initialized correctly.
NIXOS_STAGE_2_INIT ?= /bin/sh -l
# End of NixOS settings

# ISO installer settings
AUTO_INSTALL ?= true
# End of ISO installer settings

# Cachix binary cache settings
CACHIX_AUTH_TOKEN ?=
RELEASE_CACHIX_NAME ?= "aster-nixos-release"
RELEASE_SUBSTITUTER ?= https://aster-nixos-release.cachix.org
RELEASE_TRUSTED_PUBLIC_KEY ?= aster-nixos-release.cachix.org-1:xB6U/f5ck5vGDJZ04kPp3zGpZ4Nro9X4+TSSMAETVFE=
DEV_CACHIX_NAME ?= "aster-nixos-dev"
DEV_SUBSTITUTER ?= https://aster-nixos-dev.cachix.org
DEV_TRUSTED_PUBLIC_KEY ?= aster-nixos-dev.cachix.org-1:xrCbE2flfliFTQCY/2HeJoT2tCO+5kMTZeLIUH9lnIA=
# End of Cachix binary cache settings

# ========================= End of Makefile options. ==========================

export OSDK_TARGET_ARCH=$(TARGET_ARCH)

SHELL := /bin/bash

CARGO_OSDK := ~/.cargo/bin/cargo-osdk

# Common arguments for `cargo osdk` `build`, `run` and `test` commands.
CARGO_OSDK_COMMON_ARGS :=
# The build arguments also apply to the `cargo osdk run` command.
CARGO_OSDK_BUILD_ARGS := --kcmd-args="loglevel=$(LOG_LEVEL)"
CARGO_OSDK_BUILD_ARGS += --kcmd-args="earlycon"
CARGO_OSDK_BUILD_ARGS += --kcmd-args="console=$(CONSOLE)"
ifneq ($(strip $(CMDLINE)),)
CARGO_OSDK_BUILD_ARGS += $(foreach arg,$(CMDLINE),--kcmd-args="$(arg)")
endif
CARGO_OSDK_TEST_ARGS :=

ifeq ($(AUTO_TEST), conformance)
ENABLE_CONFORMANCE_TEST := true
CARGO_OSDK_BUILD_ARGS += --kcmd-args="CONFORMANCE_TEST_SUITE=$(CONFORMANCE_TEST_SUITE)"
CARGO_OSDK_BUILD_ARGS += --kcmd-args="CONFORMANCE_TEST_WORKDIR=$(CONFORMANCE_TEST_WORKDIR)"
CARGO_OSDK_BUILD_ARGS += --kcmd-args="CONFORMANCE_TEST_EXTRA_BLOCKLISTS=$(CONFORMANCE_TEST_EXTRA_BLOCKLISTS)"
CARGO_OSDK_BUILD_ARGS += --kcmd-args="CONFORMANCE_TEST_SELECTOR=$(CONFORMANCE_TEST_SELECTOR)"
CARGO_OSDK_BUILD_ARGS += --kcmd-args="CONFORMANCE_TEST_GVISOR_FILTER=$(CONFORMANCE_TEST_GVISOR_FILTER)"
ifeq ($(CONFORMANCE_TEST_SUITE), xfstests)
include test/initramfs/src/conformance/xfstests/build_config.mk
CARGO_OSDK_BUILD_ARGS += --kcmd-args="XFSTESTS_FS_TYPE=$(XFSTESTS_FS_TYPE)"
CARGO_OSDK_BUILD_ARGS += --kcmd-args="XFSTESTS_RUNLIST=$(XFSTESTS_RUNLIST)"
CARGO_OSDK_BUILD_ARGS += --kcmd-args="XFSTESTS_TEST_DEV=$(XFSTESTS_TEST_DEV)"
CARGO_OSDK_BUILD_ARGS += --kcmd-args="XFSTESTS_SCRATCH_DEV=$(XFSTESTS_SCRATCH_DEV)"
endif
ifeq ($(CONFORMANCE_TEST_SUITE), pjdfstest)
CARGO_OSDK_BUILD_ARGS += --kcmd-args="PJDFSTEST_FS_TYPE=$(PJDFSTEST_FS_TYPE)"
endif
CARGO_OSDK_BUILD_ARGS += --init-args="/opt/run_conformance_test.sh"
else ifeq ($(AUTO_TEST), regression)
ENABLE_REGRESSION_TEST := true
CARGO_OSDK_BUILD_ARGS += --kcmd-args="INTEL_TDX=$(INTEL_TDX)"
CARGO_OSDK_BUILD_ARGS += --init-args="/test/run_regression_test.sh"
else ifeq ($(AUTO_TEST), boot)
CARGO_OSDK_BUILD_ARGS += --init-args="/test/boot_hello.sh"
else ifeq ($(AUTO_TEST), vsock)
ENABLE_REGRESSION_TEST := true
export VSOCK=on
CARGO_OSDK_BUILD_ARGS += --init-args="/test/run_vsock_test.sh"
endif

ifeq ($(RELEASE_LTO), 1)
CARGO_OSDK_COMMON_ARGS += --profile release-lto
OSTD_TASK_STACK_SIZE_IN_PAGES = 8
else ifeq ($(RELEASE), 1)
CARGO_OSDK_COMMON_ARGS += --release
	ifeq ($(TARGET_ARCH), riscv64)
	# FIXME: Unwinding in RISC-V seems to cost more stack space, so we increase
	# the stack size for it. This may need further investigation.
	# See https://github.com/asterinas/asterinas/pull/2383#discussion_r2307673156
	OSTD_TASK_STACK_SIZE_IN_PAGES = 16
	else
	OSTD_TASK_STACK_SIZE_IN_PAGES = 8
	endif
endif

# If the BENCHMARK is set, we will run the benchmark in the kernel mode.
ifneq ($(BENCHMARK), none)
CARGO_OSDK_BUILD_ARGS += --init-args="/benchmark/common/bench_runner.sh $(BENCHMARK) asterinas"
endif

ifeq ($(INTEL_TDX), 1)
	ifeq ($(filter $(ACCEPT_MEMORY_MODE),lazy eager),)
	$(error ACCEPT_MEMORY_MODE must be one of: lazy, eager)
	endif
BOOT_PROTOCOL = linux-efi-handover64
CARGO_OSDK_COMMON_ARGS += --scheme tdx
CARGO_OSDK_BUILD_ARGS += --kcmd-args="accept_memory=$(ACCEPT_MEMORY_MODE)"
CARGO_OSDK_TEST_ARGS += --kcmd-args="accept_memory=$(ACCEPT_MEMORY_MODE)"
endif

ifneq (,$(filter multiboot pvh,$(BOOT_PROTOCOL)))
BOOT_METHOD = vmm-direct
endif

ifeq ($(BOOT_PROTOCOL), pvh)
override FEATURES += pvh_boot
endif

ifeq ($(SCHEME), microvm)
BOOT_METHOD = vmm-direct
endif

ifeq ($(SCHEME), "")
	ifeq ($(TARGET_ARCH), riscv64)
	SCHEME = riscv
	else ifeq ($(TARGET_ARCH), loongarch64)
	SCHEME = loongarch
	else ifeq ($(TARGET_ARCH), aarch64)
	SCHEME = aarch64
	endif
endif

ifneq ($(SCHEME), "")
CARGO_OSDK_COMMON_ARGS += --scheme $(SCHEME)
else
CARGO_OSDK_COMMON_ARGS += --boot-method="$(BOOT_METHOD)"
endif

ifeq ($(COVERAGE), 1)
CARGO_OSDK_COMMON_ARGS += --coverage
endif

ifdef FEATURES
CARGO_OSDK_COMMON_ARGS += --features="$(FEATURES)"
endif
ifeq ($(NO_DEFAULT_FEATURES), 1)
CARGO_OSDK_COMMON_ARGS += --no-default-features
endif

# To test the linux-efi-handover64 boot protocol, we need to use Debian's
# GRUB release, which is installed in /usr/bin in our Docker image.
GRUB_MKRESCUE ?= /usr/bin/grub-mkrescue
ifeq ($(BOOT_PROTOCOL), linux-efi-handover64)
CARGO_OSDK_COMMON_ARGS += --grub-mkrescue="$(GRUB_MKRESCUE)" --grub-boot-protocol="linux"
else ifeq ($(BOOT_PROTOCOL), linux-efi-pe64)
CARGO_OSDK_COMMON_ARGS += --grub-boot-protocol="linux"
else ifeq ($(BOOT_PROTOCOL), linux-legacy32)
CARGO_OSDK_COMMON_ARGS += --linux-x86-legacy-boot --grub-boot-protocol="linux" --strip-elf
else ifeq ($(BOOT_PROTOCOL), pvh)
# PVH uses the vmm-direct boot method, so there is no GRUB boot protocol to pass.
else
CARGO_OSDK_COMMON_ARGS += --grub-boot-protocol=$(BOOT_PROTOCOL)
endif

ifeq ($(ENABLE_KVM), 1)
	ifeq ($(shell [ -e /dev/kvm ] && [ "$$(uname -m)" = "$(TARGET_ARCH)" ] && echo yes),yes)
	CARGO_OSDK_COMMON_ARGS += --qemu-args="-accel kvm"
	endif
endif

# Skip GZIP to make encoding and decoding of initramfs faster
ifeq ($(INITRAMFS_SKIP_GZIP),1)
CARGO_OSDK_INITRAMFS_OPTION := --initramfs=$(abspath test/initramfs/build/initramfs.cpio)
else
CARGO_OSDK_INITRAMFS_OPTION := --initramfs=$(abspath test/initramfs/build/initramfs.cpio.gz)
endif

ifeq ($(INITRAMFS),on)
CARGO_OSDK_COMMON_ARGS += $(CARGO_OSDK_INITRAMFS_OPTION)
endif
CARGO_OSDK_VIRTIOFSD := ./tools/run_virtiofsd.sh --cache-mode $(VIRTIOFS_CACHE) --work-dir
ifeq ($(VIRTIOFS),on)
# Each Make invocation gets an isolated virtio-fs work directory under /tmp.
VIRTIOFS_WORK_DIR := $(shell mktemp -d -p /tmp asterinas-virtiofs-XXXXXX)
CARGO_OSDK_COMMON_ARGS += --qemu-with-daemon="$(CARGO_OSDK_VIRTIOFSD) $(VIRTIOFS_WORK_DIR)"
endif
ifeq ($(VIRTIOFS_SCRATCH),on)
CARGO_OSDK_COMMON_ARGS += --qemu-with-daemon="$(CARGO_OSDK_VIRTIOFSD) $(VIRTIOFS_WORK_DIR)/scratch"
endif

CARGO_OSDK_BUILD_ARGS += $(CARGO_OSDK_COMMON_ARGS)
CARGO_OSDK_TEST_ARGS += $(CARGO_OSDK_COMMON_ARGS)

# Pass make variables to all subdirectory makes
export

# OSDK dependencies
OSDK_SRC_FILES := \
	$(shell find osdk/Cargo.toml osdk/Cargo.lock osdk/src -type f)

.PHONY: all
all: kernel

# Install or update OSDK from source
# To uninstall, do `cargo uninstall cargo-osdk`
.PHONY: install_osdk
install_osdk:
	@# The `OSDK_LOCAL_DEV` environment variable is used for local development
	@# without the need to publish the changes of OSDK's self-hosted
	@# dependencies to `crates.io`.
	@OSDK_LOCAL_DEV=1 cargo install cargo-osdk --path osdk

# This will install and update OSDK automatically
$(CARGO_OSDK): $(OSDK_SRC_FILES)
	@$(MAKE) --no-print-directory install_osdk

.PHONY: check_osdk
check_osdk:
	@./tools/clippy_check.sh osdk

.PHONY: test_osdk
test_osdk:
	@cd osdk && \
		OSDK_LOCAL_DEV=1 cargo build && \
		OSDK_LOCAL_DEV=1 cargo test

.PHONY: check_vdso
check_vdso:
	@# Checking `VDSO_LIBRARY_DIR` environment variable
	@if [ -z "$(VDSO_LIBRARY_DIR)" ]; then \
		echo "Error: the VDSO_LIBRARY_DIR environment variable must be given."; \
		echo "    This variable points to a directory that provides Linux's vDSO files,"; \
		echo "    which is required to build Asterinas. Search for VDSO_LIBRARY_DIR"; \
		echo "    in Asterinas's Dockerfile for more information."; \
		exit 1; \
	fi

.PHONY: initramfs
initramfs: check_vdso
	@$(MAKE) --no-print-directory -C test/initramfs initramfs-boot-images

.PHONY: rootfs
rootfs: check_vdso
	@$(MAKE) --no-print-directory -C test/initramfs rootfs-boot-images

# Build the kernel with an initramfs
.PHONY: kernel
kernel: $(CARGO_OSDK)
ifeq ($(INITRAMFS),on)
kernel: initramfs
else
kernel: rootfs
endif
kernel:
	@cd kernel && cargo osdk build $(CARGO_OSDK_BUILD_ARGS)

# Build the kernel with an initramfs and then run it
.PHONY: run_kernel
run_kernel: $(CARGO_OSDK)
ifeq ($(INITRAMFS),on)
run_kernel: initramfs
else
run_kernel: rootfs
endif
run_kernel:
	@cd kernel && cargo osdk run $(CARGO_OSDK_BUILD_ARGS)
# Check the running status of auto tests from the QEMU log
ifeq ($(AUTO_TEST), conformance)
	@tail --lines 100 qemu.log | grep -q "^All conformance tests passed." \
		|| (echo "Conformance test failed" && exit 1)
else ifeq ($(AUTO_TEST), regression)
	@tail --lines 100 qemu.log | grep -q "^All regression tests passed." \
		|| (echo "Regression test failed" && exit 1)
else ifeq ($(AUTO_TEST), boot)
	@tail --lines 100 qemu.log | grep -q "^Successfully booted." \
		|| (echo "Boot test failed" && exit 1)
else ifeq ($(AUTO_TEST), vsock)
	@tail --lines 100 qemu.log | grep -q "^Vsock test passed." \
		|| (echo "Vsock test failed" && exit 1)
endif

# Build the Asterinas NixOS ISO installer image
.PHONY: iso
iso: BOOT_PROTOCOL = linux-efi-handover64
iso:
	@make kernel
	@if [ -n "$(NIXOS_TEST_SUITE)" ]; then \
		$(MAKE) --no-print-directory -C test/nixos iso; \
	else \
		./tools/nixos/build_iso.sh; \
	fi

# Build the Asterinas NixOS ISO installer image and then do installation
.PHONY: run_iso
run_iso: OVMF = off
run_iso:
	@./tools/nixos/run.sh iso

# Create an Asterinas NixOS installation on host
.PHONY: nixos
nixos: BOOT_PROTOCOL = linux-efi-handover64
nixos:
	@make kernel
	@if [ -n "$(NIXOS_TEST_SUITE)" ]; then \
		$(MAKE) --no-print-directory -C test/nixos nixos; \
	else \
		./tools/nixos/build_nixos.sh; \
	fi

# After creating a Asterinas NixOS installation (via either the `run_iso` or `nixos` target),
# run the NixOS
.PHONY: run_nixos
run_nixos: OVMF = off
run_nixos:
	@if [ -n "$(NIXOS_TEST_SUITE)" ]; then \
		$(MAKE) --no-print-directory -C test/nixos run_nixos; \
	else \
		./tools/nixos/run.sh nixos; \
	fi

# Build the Asterinas NixOS patched packages
.PHONY: cachix
cachix:
	@nix-build distro/cachix \
		--option extra-substituters "${RELEASE_SUBSTITUTER} ${DEV_SUBSTITUTER}" \
		--option extra-trusted-public-keys "${RELEASE_TRUSTED_PUBLIC_KEY} ${DEV_TRUSTED_PUBLIC_KEY}" \
		--out-link cachix.list

# Push the Asterinas NixOS patched packages to Cachix
.PHONY: push_cachix
push_cachix: USE_RELEASE_CACHE ?= 0
push_cachix: cachix
ifeq ($(USE_RELEASE_CACHE), 1)
	@cachix push $(RELEASE_CACHIX_NAME) < cachix.list
else
	@cachix push $(DEV_CACHIX_NAME) < cachix.list
endif

.PHONY: gdb_server
gdb_server: initramfs $(CARGO_OSDK)
	@cd kernel && cargo osdk run $(CARGO_OSDK_BUILD_ARGS) --gdb-server wait-client,vscode,addr=:$(GDB_TCP_PORT)

.PHONY: gdb_client
gdb_client: initramfs $(CARGO_OSDK)
	@cd kernel && cargo osdk debug $(CARGO_OSDK_BUILD_ARGS) --remote :$(GDB_TCP_PORT)

.PHONY: profile_server
profile_server: initramfs $(CARGO_OSDK)
	@cd kernel && cargo osdk run $(CARGO_OSDK_BUILD_ARGS) --gdb-server addr=:$(GDB_TCP_PORT)

.PHONY: profile_client
profile_client: initramfs $(CARGO_OSDK)
	@cd kernel && cargo osdk profile $(CARGO_OSDK_BUILD_ARGS) --remote :$(GDB_TCP_PORT) \
		--samples $(GDB_PROFILE_COUNT) --interval $(GDB_PROFILE_INTERVAL) --format $(GDB_PROFILE_FORMAT)

.PHONY: test
test: NON_DEFAULT_PACKAGE_NAMES = \
	$(shell ./tools/print_workspace_members.sh --non-default-ones --package-names)
test: TEST_PACKAGE_NAMES = \
	$(filter-out linux-bzimage-setup,$(NON_DEFAULT_PACKAGE_NAMES))
test:
	@if [ -n "$(TEST_PACKAGE_NAMES)" ]; then \
		cargo test $(addprefix -p ,$(TEST_PACKAGE_NAMES)); \
	fi

.PHONY: ktest
ktest: CONSOLE = ttyS0
ktest: initramfs $(CARGO_OSDK)
	@# cargo-osdk tests default workspace members.
	@# `linux-bzimage-setup` is left out of `default-members`
	@# because it is hard to unit test.
	@cargo osdk test $(CARGO_OSDK_TEST_ARGS)

.PHONY: docs
docs: private DEFAULT_PACKAGE_NAMES = \
	$(shell ./tools/print_workspace_members.sh --default-ones --package-names)
docs: private DEFAULT_NON_CORE_PACKAGE_NAMES = \
	$(filter-out aster-core,$(DEFAULT_PACKAGE_NAMES))
docs: private NON_DEFAULT_PACKAGE_NAMES = \
	$(shell ./tools/print_workspace_members.sh --non-default-ones --package-names)
docs: private DOC_NON_DEFAULT_PACKAGE_NAMES = \
	$(filter-out linux-bzimage-setup,$(NON_DEFAULT_PACKAGE_NAMES))
docs: $(CARGO_OSDK)
	@if [ -n "$(DEFAULT_NON_CORE_PACKAGE_NAMES)" ]; then \
		RUSTDOCFLAGS="-Dwarnings" cargo osdk doc $(addprefix -p ,$(DEFAULT_NON_CORE_PACKAGE_NAMES)) --no-deps; \
	fi
	@if [ -n "$(DOC_NON_DEFAULT_PACKAGE_NAMES)" ]; then \
		RUSTDOCFLAGS="-Dwarnings" cargo doc $(addprefix -p ,$(DOC_NON_DEFAULT_PACKAGE_NAMES)) --no-deps; \
	fi
	@# The aster-core crate is primarily composed of private items.
	@# Include --document-private-items to fully check internal documentation.
	@RUSTDOCFLAGS="-Dwarnings --document-private-items -Arustdoc::private_intra_doc_links" \
		cargo osdk doc -p aster-core --no-deps
	@if [ "$(TARGET_ARCH)" = "x86_64" ]; then \
		cd ostd/libs/linux-bzimage/setup && RUSTDOCFLAGS="-Dwarnings" cargo osdk doc --no-deps; \
	fi

.PHONY: format
format:
	@# Trim trailing whitespace from all git-tracked, non-patch files
	@# NOTE: `--git-dir` will suppress "detected dubious ownership in repository" errors
	@git --git-dir=$$PWD/.git ls-files --no-directory | \
		grep -v '[.]patch$$' | \
		grep -v '^.claude/skills/aster-code-review$$' `# This is a symbolic link` | \
		xargs sed -i 's/ *$$//'
	@
	@# Format the code using various tools
	@./tools/format_all.sh
	@./tools/nixfmt.sh flake.nix distro tools/dev_env/nix
	@$(MAKE) --no-print-directory -C test/initramfs format
	@$(MAKE) --no-print-directory -C test/nixos format

.PHONY: check
check: private WORKSPACE_MEMBER_DIRS = \
	$(shell ./tools/print_workspace_members.sh)
check: $(CARGO_OSDK)
	@# Check if any git-tracked, non-patch files contain trailing whitespace
	@# NOTE: `--git-dir` will suppress "detected dubious ownership in repository" errors
	@if git --git-dir=$$PWD/.git grep -n ' $$' -- ':!*.patch' ; then \
		echo "Error: Files (as listed above) contain trailing whitespaces"; \
		exit 1; \
	fi
	@
	@# Check if all workspace members enable workspace lints
	@for dir in $(WORKSPACE_MEMBER_DIRS); do \
		if [[ "$$(tail -2 $$dir/Cargo.toml)" != "[lints]"$$'\n'"workspace = true" ]]; then \
			echo "Error: Workspace lints in $$dir are not enabled"; \
			exit 1; \
		fi; \
	done
	@
	@# Check formatting issues of the Rust code
	@./tools/format_all.sh --check
	@
	@# Check compilation of the Rust code
	@./tools/clippy_check.sh workspace
	@
	@# Check Nix formatting
	@./tools/nixfmt.sh --check flake.nix distro tools/dev_env/nix
	@
	@# Check formatting issues of the C code and Nix files (regression tests)
	@$(MAKE) --no-print-directory -C test/initramfs check
	@
	@# Check formatting issues of the Rust code in NixOS tests
	@$(MAKE) --no-print-directory -C test/nixos check
	@
	@# Check typos
	@typos

.PHONY: clean
clean:
	@echo "Cleaning up Asterinas workspace target files"
	@cargo clean
	@echo "Cleaning up OSDK workspace target files"
	@cd osdk && cargo clean
	@echo "Cleaning up mdBook output files"
	@cd book && mdbook clean
	@echo "Cleaning up test target files"
	@$(MAKE) --no-print-directory -C test/initramfs clean
	@echo "Uninstalling OSDK"
	@rm -f $(CARGO_OSDK)

# RISC-V host checks and explicitly requested board workflows.
HOST_TEST_JOBS ?= 4
RISCV_LTP_SMP ?= 4
RISCV_LTP_SUITE ?= syscalls

DEBIAN_DESKTOP_BOOT_TIMEOUT ?= 420
DEBIAN_DESKTOP_M5_QEMU_GATE_TARGET ?= browser
DEBIAN_WEB_NETWORK_MODE ?=
DEBIAN_WEB_NETWORK_EXPECT_FAILURE ?= none
MEGREZ_FIREFOX_DAILY_USE_PLAN ?=
MEGREZ_FIREFOX_DAILY_USE_DEVICE ?=
MEGREZ_FIREFOX_DAILY_USE_OUTPUT ?= $(CURDIR)/target/firefox-daily-use-physical/run-a1
MEGREZ_FIREFOX_DAILY_USE_FIXTURE_BIND ?= 10.100.19.216
MEGREZ_FIREFOX_DAILY_USE_FIXTURE_PORT ?= 17894
MEGREZ_FIREFOX_DAILY_USE_BOARD_PEER ?= 10.100.19.200
MEGREZ_FIREFOX_DAILY_USE_MMC_KERNEL ?=
MEGREZ_FIREFOX_DAILY_USE_MMC_INITRAMFS ?=
MEGREZ_FIREFOX_DAILY_USE_MMC_DTB ?=
MEGREZ_DESKTOP_BOOT_PLAN ?= $(CURDIR)/target/megrez-desktop-boot/build/plan.json
MEGREZ_DESKTOP_BOOT_DEVICE ?= /dev/serial/by-id/usb-FTDI_FT232R_USB_UART_AL02XYO2-if00-port0
MEGREZ_DESKTOP_BOOT_DEVICE_PROFILE ?= full
MEGREZ_DESKTOP_BOOT_HOST_ADDRESS ?= 10.100.19.216
MEGREZ_DESKTOP_BOOT_PORT ?= 18080
MEGREZ_DESKTOP_BOOT_OUTPUT_ROOT ?= $(CURDIR)/target/megrez-desktop-boot
MEGREZ_DESKTOP_BOOT_RUN_ID ?= $(shell date -u +%Y%m%dT%H%M%SZ)
MEGREZ_DESKTOP_BOOT_PREPARE_OUTPUT ?= $(MEGREZ_DESKTOP_BOOT_OUTPUT_ROOT)/prepare-$(MEGREZ_DESKTOP_BOOT_RUN_ID)
MEGREZ_DESKTOP_BOOT_START_OUTPUT ?= $(MEGREZ_DESKTOP_BOOT_OUTPUT_ROOT)/start-$(MEGREZ_DESKTOP_BOOT_RUN_ID)

.PHONY: test_riscv_host test_riscv_host_list test_riscv_host_integration test_riscv_host_all
test_riscv_host:
	@tools/riscv/rt test \
		--jobs "$(HOST_TEST_JOBS)"

test_riscv_host_integration:
	@tools/riscv/rt test --tier integration \
		--jobs "$(HOST_TEST_JOBS)"

test_riscv_host_all:
	@tools/riscv/rt test --tier all \
		--jobs "$(HOST_TEST_JOBS)"

test_riscv_host_list:
	@tools/riscv/rt test \
		--list --json --tier all --jobs "$(HOST_TEST_JOBS)"

.PHONY: test_riscv_ltp_unit
test_riscv_ltp_unit:
	@PYTHONPATH="$(CURDIR):$(CURDIR)/tools/riscv:$(CURDIR)/tools/riscv/qemu" python3 -m unittest \
		tools.riscv.tests.test_ltp_result \
		tools.riscv.tests.test_ltp_manifest \
		tools.riscv.tests.test_ltp_suite \
		tools.riscv.tests.test_ltp_package \
		tools.riscv.tests.test_ltp_gate \
		tools.riscv.tests.test_ltp_guest_runner -v

.PHONY: test_riscv_debian_rootfs_unit
test_riscv_debian_rootfs_unit:
	@python3 -W error::ResourceWarning -m unittest \
		tools.riscv.tests.test_debian_dev_overlay \
		tools.riscv.tests.test_megrez_board_services \
		tools.riscv.tests.test_megrez_clock_bootstrap \
		tools.riscv.tests.test_megrez_clock_http \
		tools.riscv.tests.test_megrez_safe_reboot \
		tools.riscv.tests.test_megrez_workbench \
		tools.riscv.tests.test_debian_rootfs \
		tools.riscv.tests.test_debian_m5_network \
		tools.riscv.tests.test_debian_m6_browser \
		tools.riscv.tests.test_debian_m7_baidu -v

DEBIAN_BROWSER_WEB_NETWORK_MODE ?= direct
DEBIAN_BROWSER_WEB_BASE_ROOTFS ?= $(CURDIR)/target/debian-riscv/browser-web/rootfs
DEBIAN_BROWSER_WEB_DEV_ROOTFS ?= $(CURDIR)/target/dev-overlays/browser-web/rootfs
DEBIAN_BROWSER_WEB_DEV_OVERLAY_SPEC ?= $(CURDIR)/tools/riscv/debian/rootfs/browser_web_dev_overlay.json

.PHONY: build_riscv_debian_browser_web_dev_overlay
build_riscv_debian_browser_web_dev_overlay:
	@tools/riscv/rt image-dev-overlay materialize \
		--base-dir "$(DEBIAN_BROWSER_WEB_BASE_ROOTFS)" \
		--spec "$(DEBIAN_BROWSER_WEB_DEV_OVERLAY_SPEC)" \
		--output-dir "$(DEBIAN_BROWSER_WEB_DEV_ROOTFS)"

.PHONY: check_riscv_debian_artifacts
check_riscv_debian_artifacts:
	@test -n "$(DEBIAN_KERNEL)" || \
		{ echo "DEBIAN_KERNEL is required" >&2; exit 2; }
	@test -n "$(DEBIAN_UBOOT)" || \
		{ echo "DEBIAN_UBOOT is required" >&2; exit 2; }
	@test -n "$(DEBIAN_DTB)" || \
		{ echo "DEBIAN_DTB is required" >&2; exit 2; }
	@test -n "$(DEBIAN_STAGE1_INITRAMFS)" || \
		{ echo "DEBIAN_STAGE1_INITRAMFS is required" >&2; exit 2; }
	@test -n "$(DEBIAN_ROOT_IMAGE)" || \
		{ echo "DEBIAN_ROOT_IMAGE is required" >&2; exit 2; }
	@test -n "$(DEBIAN_ROOT_MANIFEST)" || \
		{ echo "DEBIAN_ROOT_MANIFEST is required" >&2; exit 2; }
	@test -n "$(DEBIAN_PACKAGES_LOCK)" || \
		{ echo "DEBIAN_PACKAGES_LOCK is required" >&2; exit 2; }
	@test -n "$(DEBIAN_PACKAGE_CHECKSUMS)" || \
		{ echo "DEBIAN_PACKAGE_CHECKSUMS is required" >&2; exit 2; }

.PHONY: test_riscv_debian_rootfs_gate
test_riscv_debian_rootfs_gate: check_riscv_debian_artifacts
	@test -n "$(DEBIAN_GATE_OUTPUT)" || \
		{ echo "DEBIAN_GATE_OUTPUT is required" >&2; exit 2; }
	@tools/riscv/rt gate rootfs \
		--kernel "$(DEBIAN_KERNEL)" \
		--uboot "$(DEBIAN_UBOOT)" \
		--dtb "$(DEBIAN_DTB)" \
		--stage1-initramfs "$(DEBIAN_STAGE1_INITRAMFS)" \
		--root-image "$(DEBIAN_ROOT_IMAGE)" \
		--root-manifest "$(DEBIAN_ROOT_MANIFEST)" \
		--packages-lock "$(DEBIAN_PACKAGES_LOCK)" \
		--package-checksums "$(DEBIAN_PACKAGE_CHECKSUMS)" \
		--output-directory "$(DEBIAN_GATE_OUTPUT)" --smp 4

.PHONY: test_riscv_debian_browser_web_qemu_gate
test_riscv_debian_browser_web_qemu_gate: check_riscv_debian_artifacts
	@test -n "$(DEBIAN_BROWSER_WEB_QEMU_GATE_OUTPUT)" || { echo "DEBIAN_BROWSER_WEB_QEMU_GATE_OUTPUT is required" >&2; exit 2; }
	@tools/riscv/rt gate browser-web \
		--network-mode "$(DEBIAN_BROWSER_WEB_NETWORK_MODE)" \
		--kernel "$(DEBIAN_KERNEL)" --uboot "$(DEBIAN_UBOOT)" --dtb "$(DEBIAN_DTB)" \
		--stage1-initramfs "$(DEBIAN_STAGE1_INITRAMFS)" \
		--root-image "$(DEBIAN_ROOT_IMAGE)" --root-manifest "$(DEBIAN_ROOT_MANIFEST)" \
		--packages-lock "$(DEBIAN_PACKAGES_LOCK)" --package-checksums "$(DEBIAN_PACKAGE_CHECKSUMS)" \
		--output-directory "$(DEBIAN_BROWSER_WEB_QEMU_GATE_OUTPUT)" --smp 4 --boot-timeout 900

.PHONY: test_riscv_debian_desktop_m5_qemu_gate
test_riscv_debian_desktop_m5_qemu_gate: check_riscv_debian_artifacts
	@test -n "$(DEBIAN_DESKTOP_M5_QEMU_GATE_OUTPUT)" || \
		{ echo "DEBIAN_DESKTOP_M5_QEMU_GATE_OUTPUT is required" >&2; exit 2; }
	@tools/riscv/rt gate desktop \
		--target "$(DEBIAN_DESKTOP_M5_QEMU_GATE_TARGET)" \
		$(if $(filter network,$(DEBIAN_DESKTOP_M5_QEMU_GATE_TARGET)),--network-mode "$(DEBIAN_WEB_NETWORK_MODE)" --expect-failure "$(DEBIAN_WEB_NETWORK_EXPECT_FAILURE)") \
		--kernel "$(DEBIAN_KERNEL)" \
		--uboot "$(DEBIAN_UBOOT)" \
		--dtb "$(DEBIAN_DTB)" \
		--stage1-initramfs "$(DEBIAN_STAGE1_INITRAMFS)" \
		--root-image "$(DEBIAN_ROOT_IMAGE)" \
		--root-manifest "$(DEBIAN_ROOT_MANIFEST)" \
		--packages-lock "$(DEBIAN_PACKAGES_LOCK)" \
		--package-checksums "$(DEBIAN_PACKAGE_CHECKSUMS)" \
		--output-directory "$(DEBIAN_DESKTOP_M5_QEMU_GATE_OUTPUT)" --smp 4 \
		--boot-timeout "$(DEBIAN_DESKTOP_BOOT_TIMEOUT)"

.PHONY: test_riscv_debian_web_network_proxy_qemu
test_riscv_debian_web_network_proxy_qemu:
	@$(MAKE) --no-print-directory test_riscv_debian_desktop_m5_qemu_gate \
		DEBIAN_DESKTOP_M5_QEMU_GATE_TARGET=network \
		DEBIAN_WEB_NETWORK_MODE=proxy

.PHONY: test_riscv_debian_web_network_direct_qemu
test_riscv_debian_web_network_direct_qemu:
	@$(MAKE) --no-print-directory test_riscv_debian_desktop_m5_qemu_gate \
		DEBIAN_DESKTOP_M5_QEMU_GATE_TARGET=network \
		DEBIAN_WEB_NETWORK_MODE=direct

.PHONY: test_riscv_megrez_gmac_unit
test_riscv_megrez_gmac_unit:
	@python3 -W error::ResourceWarning -m unittest \
		tools.riscv.tests.test_megrez_gmac_contract \
		tools.riscv.tests.test_megrez_gmac_gate \
		tools.riscv.tests.test_megrez_network_fixture \
		tools.riscv.tests.test_megrez_proxy_bridge \
		tools.riscv.tests.test_megrez_xmodem -v

.PHONY: test_riscv_dwmac_rx_model
test_riscv_dwmac_rx_model:
	@python3 -W error::ResourceWarning -m unittest \
		tools.riscv.tests.test_dwmac_rx_liveness_model -v

.PHONY: test_riscv_megrez_debug_unit
test_riscv_megrez_debug_unit:
	@python3 -W error::ResourceWarning -m unittest \
		tools.riscv.tests.test_first_process_diag_source \
		tools.riscv.tests.test_megrez_debug \
		tools.riscv.tests.test_megrez_debug_desktop \
		tools.riscv.tests.test_megrez_install_workflow \
		tools.riscv.tests.test_megrez_preboard -v

.PHONY: test_riscv_physical_graphics_unit
test_riscv_physical_graphics_unit:
	@PYTHONPATH="$(CURDIR)/tools/riscv:$(CURDIR)/tools/riscv/qemu:$(CURDIR)" \
		python3 -W error::ResourceWarning -m unittest \
		tools.riscv.tests.test_physical_graphics_gate \
		tools.riscv.tests.test_hdmi_pixel_oracle \
		tools.riscv.tests.test_megrez_physical_graphics \
		tools.riscv.tests.test_physical_graphics_qemu_gate -v

.PHONY: test_riscv_firefox_daily_use_physical_unit
test_riscv_firefox_daily_use_physical_unit:
	@PYTHONPATH="$(CURDIR)" python3 -W error::ResourceWarning -m unittest \
		tools.riscv.tests.test_browser_daily_use_contract \
		tools.riscv.tests.test_browser_daily_use_gate \
		tools.riscv.tests.test_browser_daily_use_upload \
		tools.riscv.tests.test_megrez_network_fixture \
		tools.riscv.tests.test_debian_rootfs \
		tools.riscv.tests.test_megrez_physical_graphics \
		tools.riscv.tests.test_megrez_firefox_daily_use \
		tools.riscv.tests.test_megrez_firefox_daily_use_report -v

.PHONY: test_riscv_megrez_boot_stability_unit
test_riscv_megrez_boot_stability_unit:
	@python3 -W error::ResourceWarning -m unittest \
		tools.riscv.tests.test_megrez_boot_stability \
		tools.riscv.tests.test_megrez_rockos_attestation \
		tools.riscv.tests.test_megrez_physical_graphics \
		tools.riscv.tests.test_debian_rootfs.DebianRootfsGateRuntimeTests -v

.PHONY: test_riscv_megrez_desktop_unit
test_riscv_megrez_desktop_unit:
	@python3 -W error::ResourceWarning -m unittest \
		tools.riscv.tests.test_megrez_desktop \
		tools.riscv.tests.test_megrez_desktop_boot \
		tools.riscv.tests.test_megrez_firefox_browse \

.PHONY: test_riscv_megrez_dtb_check_unit
test_riscv_megrez_dtb_check_unit:
	@python3 -W error::ResourceWarning -m unittest \
		tools.riscv.tests.test_megrez_dtb_check -v

.PHONY: test_riscv_megrez_boot_manifest_unit
test_riscv_megrez_boot_manifest_unit:
	@python3 -W error::ResourceWarning -m unittest \
		tools.riscv.tests.test_megrez_boot_manifest \
		tools.riscv.tests.test_megrez_rockos_attestation -v

.PHONY: prepare_riscv_megrez_desktop_boot
prepare_riscv_megrez_desktop_boot:
	@test -f "$(MEGREZ_DESKTOP_BOOT_PLAN)" || \
		{ echo "MEGREZ_DESKTOP_BOOT_PLAN must name a regular file" >&2; exit 2; }
	@test ! -e "$(MEGREZ_DESKTOP_BOOT_PREPARE_OUTPUT)" || \
		{ echo "MEGREZ_DESKTOP_BOOT_PREPARE_OUTPUT already exists" >&2; exit 2; }
	@tools/riscv/rt megrez-desktop prepare \
		--plan "$(MEGREZ_DESKTOP_BOOT_PLAN)" \
		--device "$(MEGREZ_DESKTOP_BOOT_DEVICE)" \
		--host-address "$(MEGREZ_DESKTOP_BOOT_HOST_ADDRESS)" \
		--port "$(MEGREZ_DESKTOP_BOOT_PORT)" \
		--factory-login \
		--output "$(MEGREZ_DESKTOP_BOOT_PREPARE_OUTPUT)"

.PHONY: run_riscv_megrez_desktop
run_riscv_megrez_desktop:
	@test -f "$(MEGREZ_DESKTOP_BOOT_PLAN)" || \
		{ echo "MEGREZ_DESKTOP_BOOT_PLAN must name a regular file" >&2; exit 2; }
	@test ! -e "$(MEGREZ_DESKTOP_BOOT_START_OUTPUT)" || \
		{ echo "MEGREZ_DESKTOP_BOOT_START_OUTPUT already exists" >&2; exit 2; }
	@tools/riscv/rt megrez-desktop start \
		--plan "$(MEGREZ_DESKTOP_BOOT_PLAN)" \
		--device "$(MEGREZ_DESKTOP_BOOT_DEVICE)" \
		--device-profile "$(MEGREZ_DESKTOP_BOOT_DEVICE_PROFILE)" \
		--output "$(MEGREZ_DESKTOP_BOOT_START_OUTPUT)"

.PHONY: prepare_riscv_megrez_firefox_daily_use
prepare_riscv_megrez_firefox_daily_use:
	@test -n "$(MEGREZ_FIREFOX_DAILY_USE_PLAN)" || \
		{ echo "MEGREZ_FIREFOX_DAILY_USE_PLAN is required" >&2; exit 2; }
	@test -n "$(MEGREZ_FIREFOX_DAILY_USE_DEVICE)" || \
		{ echo "MEGREZ_FIREFOX_DAILY_USE_DEVICE is required" >&2; exit 2; }
	@case "$(MEGREZ_FIREFOX_DAILY_USE_DEVICE)" in \
		/dev/serial/by-id/*) ;; \
		*) echo "MEGREZ_FIREFOX_DAILY_USE_DEVICE must be an absolute /dev/serial/by-id/ path" >&2; exit 2 ;; \
	esac
	@test -n "$(MEGREZ_FIREFOX_DAILY_USE_OUTPUT)" || \
		{ echo "MEGREZ_FIREFOX_DAILY_USE_OUTPUT is required" >&2; exit 2; }
	@test ! -e "$(MEGREZ_FIREFOX_DAILY_USE_OUTPUT)" || \
		{ echo "MEGREZ_FIREFOX_DAILY_USE_OUTPUT already exists" >&2; exit 2; }
	@test "$(MEGREZ_FIREFOX_DAILY_USE_FIXTURE_BIND)" = 10.100.19.216 || \
		{ echo "MEGREZ_FIREFOX_DAILY_USE_FIXTURE_BIND must be 10.100.19.216" >&2; exit 2; }
	@test "$(MEGREZ_FIREFOX_DAILY_USE_FIXTURE_PORT)" = 17894 || \
		{ echo "MEGREZ_FIREFOX_DAILY_USE_FIXTURE_PORT must be 17894" >&2; exit 2; }
	@test "$(MEGREZ_FIREFOX_DAILY_USE_BOARD_PEER)" = 10.100.19.200 || \
		{ echo "MEGREZ_FIREFOX_DAILY_USE_BOARD_PEER must be 10.100.19.200" >&2; exit 2; }
	@set -eu; count=0; \
	for value in \
		"$(MEGREZ_FIREFOX_DAILY_USE_MMC_KERNEL)" \
		"$(MEGREZ_FIREFOX_DAILY_USE_MMC_INITRAMFS)" \
		"$(MEGREZ_FIREFOX_DAILY_USE_MMC_DTB)"; do \
		test -z "$$value" || count=$$((count + 1)); \
	done; \
	test "$$count" -eq 0 -o "$$count" -eq 3 || \
		{ echo "all three MEGREZ_FIREFOX_DAILY_USE_MMC_* values are required together" >&2; exit 2; }
	@set -eu; set -- tools/riscv/rt megrez-firefox \
		"$(MEGREZ_FIREFOX_DAILY_USE_DEVICE)" \
		--plan "$(MEGREZ_FIREFOX_DAILY_USE_PLAN)" \
		--output-directory "$(MEGREZ_FIREFOX_DAILY_USE_OUTPUT)" \
		--fixture-bind "$(MEGREZ_FIREFOX_DAILY_USE_FIXTURE_BIND)" \
		--fixture-port "$(MEGREZ_FIREFOX_DAILY_USE_FIXTURE_PORT)" \
		--board-peer "$(MEGREZ_FIREFOX_DAILY_USE_BOARD_PEER)" \
		--profile-timeout 120 --open-timeout 60 --artifact-timeout 300 \
		--boot-timeout 300 --upload-timeout 30 --recovery-timeout 930; \
	if [ -n "$(MEGREZ_FIREFOX_DAILY_USE_MMC_KERNEL)" ]; then \
		set -- "$$@" \
			--mmc-kernel "$(MEGREZ_FIREFOX_DAILY_USE_MMC_KERNEL)" \
			--mmc-initramfs "$(MEGREZ_FIREFOX_DAILY_USE_MMC_INITRAMFS)" \
			--mmc-dtb "$(MEGREZ_FIREFOX_DAILY_USE_MMC_DTB)"; \
	fi; \
	"$$@" --prepare-only

.PHONY: test_riscv_ltp
test_riscv_ltp: test_riscv_ltp_unit
	@test -n "$(ASTERINAS_RISCV_BOOTI)" || \
		{ echo "ASTERINAS_RISCV_BOOTI is required" >&2; exit 2; }
	@tools/riscv/rt ltp-run run \
		--kernel "$(ASTERINAS_RISCV_BOOTI)" --smp "$(RISCV_LTP_SMP)" \
		--suite "$(RISCV_LTP_SUITE)"

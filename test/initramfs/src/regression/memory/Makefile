# SPDX-License-Identifier: MPL-2.0

SUBDIRS := \
	mmap \

ifeq ($(HOST_PLATFORM), riscv64-linux)
SUBDIRS += riscv_icache riscv_page_access
endif

include ../common/Makefile

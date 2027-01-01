// SPDX-License-Identifier: MPL-2.0
//
// Standalone userspace bring-up probe for ESWIN EIC7700X Vision DSP (/dev/es-dsp0..3).
//
// Usage:
//   dsp_probe [--core N] [--op NAME] [--dir PATH]
//
// Exercises:
//   1. open(/dev/es-dspN) -> boots Vision DSP core + SMMUv3 Stage-1 domain on first touch.
//   2. DSP_IOCTL_ENABLE_PERF & DSP_IOCTL_GET_FW_PERF_DATA.
//   3. /dev/dma_heap/mmz_nid_0_part_0 DMA-BUF alloc + DSP_IOCTL_PREPARE_DMA / UNPREPARE_DMA.
//   4. Optional DSP_IOCTL_LOAD_OP / DSP_IOCTL_UNLOAD_OP on a real Xtensa `.pkg.lib`.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define DSP_IOCTL_LOAD_OP           _IO('e', 11)
#define DSP_IOCTL_UNLOAD_OP         _IO('e', 12)
#define DSP_IOCTL_PREPARE_DMA       _IO('e', 20)
#define DSP_IOCTL_UNPREPARE_DMA     _IO('e', 21)
#define DSP_IOCTL_ENABLE_PERF       _IO('e', 22)
#define DSP_IOCTL_GET_FW_PERF_DATA  _IO('e', 24)

#define DMA_HEAP_IOC_MAGIC 'H'
struct dma_heap_allocation_data {
    uint64_t len;
    uint32_t fd;
    uint32_t fd_flags;
    uint64_t heap_flags;
};
#define DMA_HEAP_IOCTL_ALLOC _IOWR(DMA_HEAP_IOC_MAGIC, 0x0, struct dma_heap_allocation_data)

struct __attribute__((packed)) dsp_ioctl_load_s {
    int32_t dsp_id;
    uint64_t op_name;
    uint64_t op_lib_dir;
    int32_t op_handle;
};

struct __attribute__((packed)) es_dev_buf_s {
    uint64_t mem_fd;
    uint64_t offset;
    uint64_t size;
    uint64_t reserve;
};

struct __attribute__((packed)) dsp_fw_perf_t {
    uint32_t die;
    uint32_t core_id;
    uint32_t op_index;
    uint32_t op_type;
    char op_name[128];
    uint32_t flat1_start_time;
    uint32_t prepare_start_time;
    uint32_t prepare_end_time;
    uint32_t eval_start_time;
    uint32_t eval_end_time;
    uint32_t notify_start_time;
    uint32_t flat1_end_time;
};

static int probe_core(int core_id, const char *op_name, const char *op_dir)
{
    char dev_path[64];
    snprintf(dev_path, sizeof(dev_path), "/dev/es-dsp%d", core_id);

    int fd = open(dev_path, O_RDWR);
    if (fd < 0) {
        fprintf(stderr, "[FAIL] open(%s): %s\n", dev_path, strerror(errno));
        return 1;
    }
    printf("[OK]   open(%s) -> fd=%d\n", dev_path, fd);

    uint32_t enable = 1;
    if (ioctl(fd, DSP_IOCTL_ENABLE_PERF, &enable) < 0) {
        fprintf(stderr, "[FAIL] DSP_IOCTL_ENABLE_PERF: %s\n", strerror(errno));
        close(fd);
        return 1;
    }

    struct dsp_fw_perf_t perf;
    memset(&perf, 0, sizeof(perf));
    if (ioctl(fd, DSP_IOCTL_GET_FW_PERF_DATA, &perf) < 0) {
        fprintf(stderr, "[FAIL] DSP_IOCTL_GET_FW_PERF_DATA: %s\n", strerror(errno));
        close(fd);
        return 1;
    }
    printf("[OK]   fw_perf core=%u op_idx=%u op_type=%u flat1=[%u..%u]\n",
           perf.core_id, perf.op_index, perf.op_type,
           perf.flat1_start_time, perf.flat1_end_time);

    /* Test DMA-BUF prepare/unprepare through ARM SMMUv3 if heap exists. */
    int heap_fd = open("/dev/dma_heap/mmz_nid_0_part_0", O_RDWR);
    if (heap_fd < 0) {
        heap_fd = open("/dev/dma_heap/system", O_RDWR);
    }
    if (heap_fd >= 0) {
        struct dma_heap_allocation_data alloc = {
            .len = 65536,
            .fd = 0,
            .fd_flags = O_RDWR | O_CLOEXEC,
            .heap_flags = 0,
        };
        if (ioctl(heap_fd, DMA_HEAP_IOCTL_ALLOC, &alloc) == 0) {
            struct es_dev_buf_s buf = {
                .mem_fd = alloc.fd,
                .offset = 0,
                .size = 65536,
                .reserve = 0,
            };
            if (ioctl(fd, DSP_IOCTL_PREPARE_DMA, &buf) < 0) {
                fprintf(stderr, "[FAIL] DSP_IOCTL_PREPARE_DMA: %s\n", strerror(errno));
                close((int)alloc.fd);
                close(heap_fd);
                close(fd);
                return 1;
            }
            printf("[OK]   DSP_IOCTL_PREPARE_DMA dmabuf_fd=%u\n", alloc.fd);

            uint32_t unprep_fd = alloc.fd;
            if (ioctl(fd, DSP_IOCTL_UNPREPARE_DMA, &unprep_fd) < 0) {
                fprintf(stderr, "[FAIL] DSP_IOCTL_UNPREPARE_DMA: %s\n", strerror(errno));
                close((int)alloc.fd);
                close(heap_fd);
                close(fd);
                return 1;
            }
            printf("[OK]   DSP_IOCTL_UNPREPARE_DMA dmabuf_fd=%u\n", alloc.fd);
            close((int)alloc.fd);
        } else {
            fprintf(stderr, "[WARN] DMA_HEAP_IOCTL_ALLOC failed: %s\n", strerror(errno));
        }
        close(heap_fd);
    } else {
        fprintf(stderr, "[WARN] no /dev/dma_heap/* device found, skipping DMA prepare check\n");
    }

    /* Optional operator load/unload test. */
    if (op_name && op_name[0] != '\0') {
        struct dsp_ioctl_load_s load = {
            .dsp_id = core_id,
            .op_name = (uint64_t)(uintptr_t)op_name,
            .op_lib_dir = (uint64_t)(uintptr_t)op_dir,
            .op_handle = -1,
        };
        if (ioctl(fd, DSP_IOCTL_LOAD_OP, &load) < 0) {
            fprintf(stderr, "[FAIL] DSP_IOCTL_LOAD_OP(%s from %s): %s\n",
                    op_name, op_dir ? op_dir : "<default>", strerror(errno));
            close(fd);
            return 1;
        }
        printf("[OK]   DSP_IOCTL_LOAD_OP(%s) -> handle=%d\n", op_name, load.op_handle);

        /* ESWIN's `dsp_ioctl_unload_op` copies a single `int` handle from `arg`. */
        int32_t unload_handle = load.op_handle;
        if (ioctl(fd, DSP_IOCTL_UNLOAD_OP, &unload_handle) < 0) {
            fprintf(stderr, "[FAIL] DSP_IOCTL_UNLOAD_OP(%d): %s\n",
                    unload_handle, strerror(errno));
            close(fd);
            return 1;
        }
        printf("[OK]   DSP_IOCTL_UNLOAD_OP(%d)\n", unload_handle);
    }

    close(fd);
    return 0;
}

int main(int argc, char **argv)
{
    int core_id = -1;
    const char *op_name = NULL;
    const char *op_dir = "/lib/firmware/dsp_kernels";

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--core") == 0 && i + 1 < argc) {
            core_id = atoi(argv[++i]);
        } else if (strcmp(argv[i], "--op") == 0 && i + 1 < argc) {
            op_name = argv[++i];
        } else if (strcmp(argv[i], "--dir") == 0 && i + 1 < argc) {
            op_dir = argv[++i];
        } else {
            fprintf(stderr, "Usage: %s [--core 0..3] [--op NAME] [--dir PATH]\n", argv[0]);
            return 2;
        }
    }

    if (core_id >= 0) {
        return probe_core(core_id, op_name, op_dir);
    }

    int failures = 0;
    for (int c = 0; c < 4; c++) {
        failures += probe_core(c, op_name, op_dir);
    }
    return failures ? 1 : 0;
}

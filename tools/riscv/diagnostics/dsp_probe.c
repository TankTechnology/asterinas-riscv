// SPDX-License-Identifier: MPL-2.0
//
// Standalone userspace bring-up & compute self-test probe for ESWIN EIC7700X
// Vision DSP (/dev/es-dsp0..3).
//
// Usage:
//   dsp_probe [--core N] [--op NAME] [--dir PATH] [--compute] [--selftest-math]
//
// Exercises:
//   1. open(/dev/es-dspN) -> boots Vision DSP core + SMMUv3 Stage-1 domain on first touch.
//   2. DSP_IOCTL_ENABLE_PERF & DSP_IOCTL_GET_FW_PERF_DATA.
//   3. /dev/dma_heap/mmz_nid_0_part_0 DMA-BUF alloc + DSP_IOCTL_PREPARE_DMA / UNPREPARE_DMA.
//   4. Optional DSP_IOCTL_LOAD_OP / DSP_IOCTL_UNLOAD_OP on a real Xtensa `.pkg.lib`.
//   5. Optional --compute: submits real `rms_norm_f16s8` via both sync
//      (DSP_IOCTL_SUBMIT_TSK) and async+report (DSP_IOCTL_SUBMIT_TSK_ASYNC +
//      DSP_IOCTL_PROCESS_REPORT) paths and verifies all 896 int8 outputs against
//      an IEEE-754 float32 CPU reference.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#define DSP_IOCTL_LOAD_OP           _IO('e', 11)
#define DSP_IOCTL_UNLOAD_OP         _IO('e', 12)
#define DSP_IOCTL_SUBMIT_TSK        _IO('e', 13)
#define DSP_IOCTL_SUBMIT_TSK_ASYNC  _IO('e', 17)
#define DSP_IOCTL_PROCESS_REPORT    _IO('e', 19)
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

#define DMA_BUF_BASE 'b'
#define DMA_BUF_SYNC_READ  (1ULL << 0)
#define DMA_BUF_SYNC_WRITE (2ULL << 0)
#define DMA_BUF_SYNC_RW    (DMA_BUF_SYNC_READ | DMA_BUF_SYNC_WRITE)
#define DMA_BUF_SYNC_START (0ULL << 2)
#define DMA_BUF_SYNC_END   (1ULL << 2)
struct dma_buf_sync {
    uint64_t flags;
};
#define DMA_BUF_IOCTL_SYNC _IOW(DMA_BUF_BASE, 0, struct dma_buf_sync)

#define BUFFER_CNT_MAXSIZE 64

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

struct __attribute__((packed)) es_dsp_task_s {
    int32_t operator_handle;
    struct es_dev_buf_s buffers[BUFFER_CNT_MAXSIZE];
    uint32_t buffer_cnt_cfg;
    uint32_t buffer_cnt_input;
    uint32_t buffer_cnt_output;
    uint32_t priority;
    uint32_t sync_cache;
    uint32_t poll_mode;
    int32_t task_handle;
    uint64_t callback;
    uint64_t cb_arg;
    uint32_t reserved;
};

struct __attribute__((packed)) dsp_ioctl_task_s {
    uint32_t task_num;
    struct es_dsp_task_s task;
    int32_t result;
};

struct __attribute__((packed)) dsp_ioctl_async_process_s {
    int32_t timeout;
    uint32_t task_num;
    uint32_t return_num;
    uint64_t task_ptr;
};

struct __attribute__((packed)) dsp_task_status_s {
    uint64_t callback;
    uint64_t cb_arg;
    int32_t finish;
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

_Static_assert(sizeof(struct dsp_ioctl_load_s) == 24, "dsp_ioctl_load_s size");
_Static_assert(sizeof(struct es_dev_buf_s) == 32, "es_dev_buf_s size");
_Static_assert(sizeof(struct es_dsp_task_s) == 2100, "es_dsp_task_s size");
_Static_assert(sizeof(struct dsp_ioctl_task_s) == 2108, "dsp_ioctl_task_s size");
_Static_assert(sizeof(struct dsp_ioctl_async_process_s) == 20, "dsp_ioctl_async_process_s size");
_Static_assert(sizeof(struct dsp_task_status_s) == 20, "dsp_task_status_s size");
_Static_assert(sizeof(struct dsp_fw_perf_t) == 172, "dsp_fw_perf_t size");

static uint16_t f32_to_f16(float f)
{
    uint32_t x;
    memcpy(&x, &f, sizeof(x));
    uint32_t sign = (x >> 16) & 0x8000U;
    int32_t exp = (int32_t)((x >> 23) & 0xffU) - 127 + 15;
    uint32_t mant = x & 0x007fffffU;
    if (exp <= 0) {
        return (uint16_t)sign;
    }
    if (exp >= 31) {
        return (uint16_t)(sign | 0x7c00U);
    }
    return (uint16_t)(sign | ((uint32_t)exp << 10) | ((mant + 0x1000U) >> 13));
}

static float f16_to_f32(uint16_t h)
{
    uint32_t sign = ((uint32_t)(h & 0x8000U)) << 16;
    uint32_t exp = (h >> 10) & 0x1fU;
    uint32_t mant = h & 0x03ffU;
    uint32_t bits;
    if (exp == 0) {
        if (mant == 0) {
            bits = sign;
        } else {
            exp = 127 - 14;
            while ((mant & 0x0400U) == 0) {
                mant <<= 1;
                exp--;
            }
            mant &= 0x03ffU;
            bits = sign | (exp << 23) | (mant << 13);
        }
    } else if (exp == 31) {
        bits = sign | 0x7f800000U | (mant << 13);
    } else {
        bits = sign | ((exp + 127 - 15) << 23) | (mant << 13);
    }
    float out;
    memcpy(&out, &bits, sizeof(out));
    return out;
}

static void cpu_rms_norm_f16s8_ref(
    const uint16_t *in_f16,
    const uint16_t *gamma_f16,
    int n,
    float inv_out_scale,
    float out_zp,
    int8_t *out_s8)
{
    double sum_sq = 0.0;
    for (int i = 0; i < n; i++) {
        double v = (double)f16_to_f32(in_f16[i]);
        sum_sq += v * v;
    }
    double inv_rms = 1.0 / sqrt(sum_sq / (double)n + 1e-6);
    for (int i = 0; i < n; i++) {
        double y = (double)f16_to_f32(in_f16[i]) * inv_rms * (double)f16_to_f32(gamma_f16[i]);
        long q = lrint(y * (double)inv_out_scale + (double)out_zp);
        if (q < -128) q = -128;
        if (q > 127) q = 127;
        out_s8[i] = (int8_t)q;
    }
}

/* Exact 70-word (+8192..+8472) metadata tail for `es_rms_norm_f16s8.pkg.lib`
 * (C = 896 = 0x380, input = 896 x fp16 = 0x700 B, output = 896 x int8 = 0x380 B),
 * extracted verbatim from ESWIN ENNP `modified_block_4_npu_b1.model`. */
static const uint32_t RMS_NORM_F16S8_TAIL[70] = {
    0x00000000U, 0x00000000U, 0x00000001U, 0x00000001U, /* +8192 */
    0x00000001U, 0x00000001U, 0x00000380U, 0x00000380U, /* +8208 */
    0x00000009U, 0x00000000U, 0x00000000U, 0x00000000U, /* +8224 */
    0x00000001U, 0x00000001U, 0x00000001U, 0x00000001U, /* +8240 */
    0x00000380U, 0x00000380U, 0x00000001U, 0x00000000U, /* +8256 */
    0x00000002U, 0x00000001U, 0x00000000U, 0x00000001U, /* +8272 */
    0x3f800000U, 0x3d000000U, 0x42000000U, 0x00000000U, /* +8288: 1.0, 1/32, 32.0, 0.0 */
    0x00000380U, 0x00000380U, 0x00000700U, 0x00000380U, /* +8304 */
    0x00000001U, 0x00000001U, 0x00000000U, 0x00000000U, /* +8320 */
    0x00000700U, 0x00000001U, 0x00000001U, 0x00000700U, /* +8336 */
    0x00000700U, 0x00000700U, 0x00000700U, 0x00000000U, /* +8352 */
    0x00000000U, 0x00000380U, 0x00000001U, 0x00000001U, /* +8368 */
    0x00000380U, 0x00000380U, 0x00000380U, 0x00000380U, /* +8384 */
    0x00000000U, 0x00000000U, 0x00000700U, 0x00000001U, /* +8400 */
    0x00000001U, 0x00000700U, 0x00000700U, 0x00000700U, /* +8416 */
    0x00000700U, 0x00000000U, 0x00000000U, 0x00000380U, /* +8432 */
    0x00000001U, 0x00000001U, 0x00000380U, 0x00000380U, /* +8448 */
    0x00000380U, 0x00000380U                            /* +8464 */
};

static int open_dma_heap(void)
{
    int fd = open("/dev/dma_heap/mmz_nid_0_part_0", O_RDWR);
    if (fd < 0) {
        fd = open("/dev/dma_heap/system", O_RDWR);
    }
    return fd;
}

static int alloc_and_map_dmabuf(int heap_fd, size_t len, int *out_fd, void **out_ptr)
{
    size_t aligned = (len + 4095U) & ~4095U;
    struct dma_heap_allocation_data alloc = {
        .len = aligned,
        .fd = 0,
        .fd_flags = O_RDWR | O_CLOEXEC,
        .heap_flags = 0,
    };
    if (ioctl(heap_fd, DMA_HEAP_IOCTL_ALLOC, &alloc) < 0) {
        return -1;
    }
    void *ptr = mmap(NULL, aligned, PROT_READ | PROT_WRITE, MAP_SHARED, (int)alloc.fd, 0);
    if (ptr == MAP_FAILED) {
        close((int)alloc.fd);
        return -1;
    }
    *out_fd = (int)alloc.fd;
    *out_ptr = ptr;
    return 0;
}

static void sync_dmabuf(int fd, uint64_t flags)
{
    struct dma_buf_sync s = { .flags = flags };
    (void)ioctl(fd, DMA_BUF_IOCTL_SYNC, &s);
}

static int run_rms_norm_compute_test(int dsp_fd, int core_id, const char *op_dir)
{
    enum { N = 896, CFG_SZ = 8472, IN_SZ = N * 2, OUT_SZ = N };
    int heap_fd = open_dma_heap();
    if (heap_fd < 0) {
        fprintf(stderr, "[FAIL] compute: cannot open /dev/dma_heap/*: %s\n", strerror(errno));
        return 1;
    }

    int cfg_fd = -1, in_fd = -1, out_fd = -1;
    void *cfg_ptr = NULL, *in_ptr = NULL, *out_ptr = NULL;
    if (alloc_and_map_dmabuf(heap_fd, CFG_SZ, &cfg_fd, &cfg_ptr) < 0 ||
        alloc_and_map_dmabuf(heap_fd, IN_SZ, &in_fd, &in_ptr) < 0 ||
        alloc_and_map_dmabuf(heap_fd, OUT_SZ, &out_fd, &out_ptr) < 0) {
        fprintf(stderr, "[FAIL] compute: dmabuf alloc/mmap failed: %s\n", strerror(errno));
        if (cfg_ptr) munmap(cfg_ptr, (CFG_SZ + 4095U) & ~4095U);
        if (in_ptr) munmap(in_ptr, (IN_SZ + 4095U) & ~4095U);
        if (out_ptr) munmap(out_ptr, (OUT_SZ + 4095U) & ~4095U);
        if (cfg_fd >= 0) close(cfg_fd);
        if (in_fd >= 0) close(in_fd);
        if (out_fd >= 0) close(out_fd);
        close(heap_fd);
        return 1;
    }

    uint16_t gamma_f16[N];
    uint16_t input_f16[N];
    int8_t ref_s8[N];

    for (int i = 0; i < N; i++) {
        float g = 0.75f + 0.5f * (float)(i % 4) / 3.0f;
        float x = ((i % 7) - 3) * 0.5f + 0.25f;
        gamma_f16[i] = f32_to_f16(g);
        input_f16[i] = f32_to_f16(x);
    }
    cpu_rms_norm_f16s8_ref(input_f16, gamma_f16, N, 32.0f, 0.0f, ref_s8);

    sync_dmabuf(cfg_fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE);
    memset(cfg_ptr, 0, CFG_SZ);
    memcpy(cfg_ptr, gamma_f16, sizeof(gamma_f16));
    memcpy((uint8_t *)cfg_ptr + 8192, RMS_NORM_F16S8_TAIL, sizeof(RMS_NORM_F16S8_TAIL));
    sync_dmabuf(cfg_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE);

    sync_dmabuf(in_fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE);
    memcpy(in_ptr, input_f16, sizeof(input_f16));
    sync_dmabuf(in_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE);

    sync_dmabuf(out_fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE);
    memset(out_ptr, 0x5a, OUT_SZ);
    sync_dmabuf(out_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE);

    const char *op_name = "rms_norm_f16s8";
    struct dsp_ioctl_load_s load = {
        .dsp_id = core_id,
        .op_name = (uint64_t)(uintptr_t)op_name,
        .op_lib_dir = (uint64_t)(uintptr_t)op_dir,
        .op_handle = -1,
    };
    int rc = 1;
    if (ioctl(dsp_fd, DSP_IOCTL_LOAD_OP, &load) < 0) {
        fprintf(stderr, "[FAIL] compute: LOAD_OP(%s): %s\n", op_name, strerror(errno));
        goto cleanup_bufs;
    }

    struct es_dev_buf_s prep[3] = {
        { .mem_fd = (uint64_t)cfg_fd, .offset = 0, .size = CFG_SZ, .reserve = 0 },
        { .mem_fd = (uint64_t)in_fd,  .offset = 0, .size = IN_SZ,  .reserve = 0 },
        { .mem_fd = (uint64_t)out_fd, .offset = 0, .size = OUT_SZ, .reserve = 0 },
    };
    for (int i = 0; i < 3; i++) {
        if (ioctl(dsp_fd, DSP_IOCTL_PREPARE_DMA, &prep[i]) < 0) {
            fprintf(stderr, "[FAIL] compute: PREPARE_DMA[%d]: %s\n", i, strerror(errno));
            goto cleanup_op;
        }
    }

    /* Exercise BOTH async+report (ES_DSP_LL_SubmitTask path) and sync ioctl paths. */
    for (int pass = 0; pass < 2; pass++) {
        sync_dmabuf(out_fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE);
        memset(out_ptr, 0x5a, OUT_SZ);
        sync_dmabuf(out_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE);

        struct dsp_ioctl_task_s t;
        memset(&t, 0, sizeof(t));
        t.task_num = 1;
        t.task.operator_handle = load.op_handle;
        t.task.buffers[0] = prep[0];
        t.task.buffers[1] = prep[1];
        t.task.buffers[2] = prep[2];
        t.task.buffer_cnt_cfg = 1;
        t.task.buffer_cnt_input = 1;
        t.task.buffer_cnt_output = 1;
        t.task.sync_cache = 1;
        t.task.poll_mode = 0;
        t.task.callback = 0x11223344ULL;
        t.task.cb_arg = 0x55667788ULL;

        if (pass == 0) {
            if (ioctl(dsp_fd, DSP_IOCTL_SUBMIT_TSK_ASYNC, &t) < 0) {
                fprintf(stderr, "[FAIL] compute: SUBMIT_TSK_ASYNC: %s\n", strerror(errno));
                goto cleanup_dma;
            }
            struct dsp_task_status_s statuses[4];
            memset(statuses, 0, sizeof(statuses));
            struct dsp_ioctl_async_process_s rep = {
                .timeout = -1,
                .task_num = 4,
                .return_num = 0,
                .task_ptr = (uint64_t)(uintptr_t)statuses,
            };
            if (ioctl(dsp_fd, DSP_IOCTL_PROCESS_REPORT, &rep) < 0 || rep.return_num < 1) {
                fprintf(stderr, "[FAIL] compute: PROCESS_REPORT rc/ret=%u: %s\n",
                        rep.return_num, strerror(errno));
                goto cleanup_dma;
            }
            if (statuses[0].finish != 0) {
                fprintf(stderr, "[FAIL] compute: async task finish=%d\n", statuses[0].finish);
                goto cleanup_dma;
            }
        } else {
            if (ioctl(dsp_fd, DSP_IOCTL_SUBMIT_TSK, &t) < 0 || t.result != 0) {
                fprintf(stderr, "[FAIL] compute: SUBMIT_TSK result=%d: %s\n",
                        t.result, strerror(errno));
                goto cleanup_dma;
            }
        }

        sync_dmabuf(out_fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
        const int8_t *got = (const int8_t *)out_ptr;
        int max_err = 0;
        int bad_cnt = 0;
        for (int i = 0; i < N; i++) {
            int err = abs((int)got[i] - (int)ref_s8[i]);
            if (err > max_err) max_err = err;
            if (err > 2) bad_cnt++;
        }
        struct dsp_fw_perf_t perf;
        memset(&perf, 0, sizeof(perf));
        (void)ioctl(dsp_fd, DSP_IOCTL_GET_FW_PERF_DATA, &perf);
        printf("[%s] compute(%s) core=%d mode=%s max_abs_err=%d bad=%d/%d "
               "got=[%d,%d,%d,%d] ref=[%d,%d,%d,%d] eval_cyc=%u flat1_cyc=%u\n",
               bad_cnt == 0 ? "OK" : "FAIL",
               op_name,
               core_id,
               pass == 0 ? "async+report" : "sync",
               max_err,
               bad_cnt,
               N,
               got[0], got[1], got[2], got[3],
               ref_s8[0], ref_s8[1], ref_s8[2], ref_s8[3],
               perf.eval_end_time - perf.eval_start_time,
               perf.flat1_end_time - perf.flat1_start_time);
        sync_dmabuf(out_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
        if (bad_cnt > 0) {
            goto cleanup_dma;
        }
    }
    rc = 0;

cleanup_dma:
    for (int i = 0; i < 3; i++) {
        uint32_t ufd = (uint32_t)prep[i].mem_fd;
        (void)ioctl(dsp_fd, DSP_IOCTL_UNPREPARE_DMA, &ufd);
    }
cleanup_op:
    {
        int32_t h = load.op_handle;
        (void)ioctl(dsp_fd, DSP_IOCTL_UNLOAD_OP, &h);
    }
cleanup_bufs:
    munmap(cfg_ptr, (CFG_SZ + 4095U) & ~4095U);
    munmap(in_ptr, (IN_SZ + 4095U) & ~4095U);
    munmap(out_ptr, (OUT_SZ + 4095U) & ~4095U);
    close(cfg_fd);
    close(in_fd);
    close(out_fd);
    close(heap_fd);
    return rc;
}

static int run_math_selftest(void)
{
    uint16_t in[8], g[8];
    int8_t out[8];
    for (int i = 0; i < 8; i++) {
        in[i] = f32_to_f16((i % 2 == 0) ? 2.0f : -2.0f);
        g[i] = f32_to_f16(1.0f);
    }
    cpu_rms_norm_f16s8_ref(in, g, 8, 32.0f, 0.0f, out);
    for (int i = 0; i < 8; i++) {
        int expected = (i % 2 == 0) ? 32 : -32;
        if (abs((int)out[i] - expected) > 1) {
            fprintf(stderr, "[FAIL] selftest-math idx=%d got=%d exp=%d\n", i, out[i], expected);
            return 1;
        }
    }
    printf("[OK]   dsp_probe --selftest-math passed (ABI static asserts + fp16/RMSNorm ref)\n");
    return 0;
}

static int probe_core(int core_id, const char *op_name, const char *op_dir, int do_compute)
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
    int heap_fd = open_dma_heap();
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

    int comp_rc = 0;
    if (do_compute) {
        comp_rc = run_rms_norm_compute_test(fd, core_id, op_dir);
    }

    close(fd);
    return comp_rc;
}

int main(int argc, char **argv)
{
    int core_id = -1;
    int do_compute = 0;
    const char *op_name = NULL;
    const char *op_dir = "/lib/firmware/dsp_kernels";

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--core") == 0 && i + 1 < argc) {
            core_id = atoi(argv[++i]);
        } else if (strcmp(argv[i], "--op") == 0 && i + 1 < argc) {
            op_name = argv[++i];
        } else if (strcmp(argv[i], "--dir") == 0 && i + 1 < argc) {
            op_dir = argv[++i];
        } else if (strcmp(argv[i], "--compute") == 0) {
            do_compute = 1;
        } else if (strcmp(argv[i], "--selftest-math") == 0) {
            return run_math_selftest();
        } else {
            fprintf(stderr,
                    "Usage: %s [--core 0..3] [--op NAME] [--dir PATH] [--compute] [--selftest-math]\n",
                    argv[0]);
            return 2;
        }
    }

    if (core_id >= 0) {
        return probe_core(core_id, op_name, op_dir, do_compute);
    }

    int failures = 0;
    for (int c = 0; c < 4; c++) {
        failures += probe_core(c, op_name, op_dir, do_compute);
    }
    return failures ? 1 : 0;
}

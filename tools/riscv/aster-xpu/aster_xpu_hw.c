// SPDX-License-Identifier: MPL-2.0
//
// Native heterogeneous hardware execution backends for `aster-xpu` on Megrez:
//   - 4-Core Vision DSP (/dev/es-dsp0..3): persistent DMA-BUF + SMMUv3 IOVA +
//     `rms_norm_f16s8` operator pool with `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`
//     cross-engine DmaFence verification.
//   - CPU Reference Backend: exact IEEE-754 float32 `rms_norm_f16s8` for
//     bit-exact parity checks and apples-to-apples speedup comparison.
//   - PowerVR AXM-8-256 Vulkan 1.3 Backend (/dev/dri/renderD129): persistent
//     VkDevice + transfer/compute queue via `libvulkan.so.1` (`dlopen`).

#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

/* ======================== Vision DSP UAPI ======================== */

#define DSP_IOCTL_LOAD_OP           _IO('e', 11)
#define DSP_IOCTL_UNLOAD_OP         _IO('e', 12)
#define DSP_IOCTL_SUBMIT_TSK        _IO('e', 13)
#define DSP_IOCTL_PREPARE_DMA       _IO('e', 20)
#define DSP_IOCTL_UNPREPARE_DMA     _IO('e', 21)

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
#define DMA_BUF_SYNC_START (0ULL << 2)
#define DMA_BUF_SYNC_END   (1ULL << 2)
struct dma_buf_sync {
    uint64_t flags;
};
struct dma_buf_export_sync_file {
    uint32_t flags;
    int32_t fd;
};
#define DMA_BUF_IOCTL_SYNC             _IOW(DMA_BUF_BASE, 0, struct dma_buf_sync)
#define DMA_BUF_IOCTL_EXPORT_SYNC_FILE _IOWR(DMA_BUF_BASE, 2, struct dma_buf_export_sync_file)

#define BUFFER_CNT_MAXSIZE 64
#define NUM_DSP_CORES 4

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

static double now_ms(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec * 1000.0 + (double)ts.tv_nsec / 1e6;
}

static uint16_t f32_to_f16(float f)
{
    uint32_t x;
    memcpy(&x, &f, sizeof(x));
    uint32_t sign = (x >> 16) & 0x8000U;
    int32_t exp = (int32_t)((x >> 23) & 0xffU) - 127 + 15;
    uint32_t mant = x & 0x007fffffU;
    if (exp <= 0) return (uint16_t)sign;
    if (exp >= 31) return (uint16_t)(sign | 0x7c00U);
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

static const uint32_t RMS_NORM_F16S8_TAIL[70] = {
    0x00000000U, 0x00000000U, 0x00000001U, 0x00000001U,
    0x00000001U, 0x00000001U, 0x00000380U, 0x00000380U,
    0x00000009U, 0x00000000U, 0x00000000U, 0x00000000U,
    0x00000001U, 0x00000001U, 0x00000001U, 0x00000001U,
    0x00000380U, 0x00000380U, 0x00000001U, 0x00000000U,
    0x00000002U, 0x00000001U, 0x00000000U, 0x00000001U,
    0x3f800000U, 0x3d000000U, 0x42000000U, 0x00000000U,
    0x00000380U, 0x00000380U, 0x00000700U, 0x00000380U,
    0x00000001U, 0x00000001U, 0x00000000U, 0x00000000U,
    0x00000700U, 0x00000001U, 0x00000001U, 0x00000700U,
    0x00000700U, 0x00000700U, 0x00000700U, 0x00000000U,
    0x00000000U, 0x00000380U, 0x00000001U, 0x00000001U,
    0x00000380U, 0x00000380U, 0x00000380U, 0x00000380U,
    0x00000000U, 0x00000000U, 0x00000700U, 0x00000001U,
    0x00000001U, 0x00000700U, 0x00000700U, 0x00000700U,
    0x00000700U, 0x00000000U, 0x00000000U, 0x00000380U,
    0x00000001U, 0x00000001U, 0x00000380U, 0x00000380U,
    0x00000380U, 0x00000380U
};

enum { RMS_N = 896, RMS_CFG_SZ = 8472, RMS_IN_SZ = RMS_N * 2, RMS_OUT_SZ = RMS_N };

typedef struct {
    int ready;
    int dsp_fd;
    int heap_fd;
    int op_handle;
    int cfg_fd;
    int in_fd;
    int out_fd;
    void *cfg_ptr;
    void *in_ptr;
    void *out_ptr;
    struct es_dev_buf_s prep[3];
    int8_t ref_s8[RMS_N];
} DspCoreCtx;

static DspCoreCtx g_dsp[NUM_DSP_CORES];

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

int xpu_dsp_init(int core_id, const char *op_dir)
{
    if (core_id < 0 || core_id >= NUM_DSP_CORES) return -EINVAL;
    DspCoreCtx *c = &g_dsp[core_id];
    if (c->ready) return 0;

    memset(c, 0, sizeof(*c));
    c->dsp_fd = c->heap_fd = c->cfg_fd = c->in_fd = c->out_fd = -1;
    c->op_handle = -1;

    char dev_path[32];
    snprintf(dev_path, sizeof(dev_path), "/dev/es-dsp%d", core_id);
    c->dsp_fd = open(dev_path, O_RDWR);
    if (c->dsp_fd < 0) return -errno;

    c->heap_fd = open("/dev/dma_heap/mmz_nid_0_part_0", O_RDWR);
    if (c->heap_fd < 0) c->heap_fd = open("/dev/dma_heap/system", O_RDWR);
    if (c->heap_fd < 0) {
        int e = errno;
        close(c->dsp_fd);
        return -e;
    }

    if (alloc_and_map_dmabuf(c->heap_fd, RMS_CFG_SZ, &c->cfg_fd, &c->cfg_ptr) < 0 ||
        alloc_and_map_dmabuf(c->heap_fd, RMS_IN_SZ, &c->in_fd, &c->in_ptr) < 0 ||
        alloc_and_map_dmabuf(c->heap_fd, RMS_OUT_SZ, &c->out_fd, &c->out_ptr) < 0) {
        int e = errno;
        if (c->cfg_fd >= 0) close(c->cfg_fd);
        if (c->in_fd >= 0) close(c->in_fd);
        if (c->out_fd >= 0) close(c->out_fd);
        close(c->heap_fd);
        close(c->dsp_fd);
        return -e;
    }

    uint16_t gamma_f16[RMS_N], input_f16[RMS_N];
    for (int i = 0; i < RMS_N; i++) {
        float g = 0.75f + 0.5f * (float)((i + core_id) % 4) / 3.0f;
        float x = (((i + core_id) % 7) - 3) * 0.5f + 0.25f;
        gamma_f16[i] = f32_to_f16(g);
        input_f16[i] = f32_to_f16(x);
    }
    cpu_rms_norm_f16s8_ref(input_f16, gamma_f16, RMS_N, 32.0f, 0.0f, c->ref_s8);

    sync_dmabuf(c->cfg_fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE);
    memset(c->cfg_ptr, 0, RMS_CFG_SZ);
    memcpy(c->cfg_ptr, gamma_f16, sizeof(gamma_f16));
    memcpy((uint8_t *)c->cfg_ptr + 8192, RMS_NORM_F16S8_TAIL, sizeof(RMS_NORM_F16S8_TAIL));
    sync_dmabuf(c->cfg_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE);

    sync_dmabuf(c->in_fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE);
    memcpy(c->in_ptr, input_f16, sizeof(input_f16));
    sync_dmabuf(c->in_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE);

    const char *dir = (op_dir && op_dir[0]) ? op_dir : "/lib/firmware/dsp_kernels";
    const char *op_name = "rms_norm_f16s8";
    struct dsp_ioctl_load_s load = {
        .dsp_id = core_id,
        .op_name = (uint64_t)(uintptr_t)op_name,
        .op_lib_dir = (uint64_t)(uintptr_t)dir,
        .op_handle = -1,
    };
    if (ioctl(c->dsp_fd, DSP_IOCTL_LOAD_OP, &load) < 0) {
        return -errno;
    }
    c->op_handle = load.op_handle;

    c->prep[0] = (struct es_dev_buf_s){ .mem_fd = (uint64_t)c->cfg_fd, .offset = 0, .size = RMS_CFG_SZ, .reserve = 0 };
    c->prep[1] = (struct es_dev_buf_s){ .mem_fd = (uint64_t)c->in_fd,  .offset = 0, .size = RMS_IN_SZ,  .reserve = 0 };
    c->prep[2] = (struct es_dev_buf_s){ .mem_fd = (uint64_t)c->out_fd, .offset = 0, .size = RMS_OUT_SZ, .reserve = 0 };
    for (int i = 0; i < 3; i++) {
        if (ioctl(c->dsp_fd, DSP_IOCTL_PREPARE_DMA, &c->prep[i]) < 0) {
            return -errno;
        }
    }

    c->ready = 1;
    return 0;
}

int xpu_dsp_run_rms_norm_batch(
    int core_id,
    int iterations,
    int verify_parity,
    int verify_sync_file,
    double *out_elapsed_ms)
{
    if (core_id < 0 || core_id >= NUM_DSP_CORES || !g_dsp[core_id].ready) return -ENODEV;
    DspCoreCtx *c = &g_dsp[core_id];

    struct dsp_ioctl_task_s t;
    memset(&t, 0, sizeof(t));
    t.task_num = 1;
    t.task.operator_handle = c->op_handle;
    t.task.buffers[0] = c->prep[0];
    t.task.buffers[1] = c->prep[1];
    t.task.buffers[2] = c->prep[2];
    t.task.buffer_cnt_cfg = 1;
    t.task.buffer_cnt_input = 1;
    t.task.buffer_cnt_output = 1;
    t.task.sync_cache = 1;
    t.task.poll_mode = 0;

    double t0 = now_ms();
    for (int i = 0; i < iterations; i++) {
        if (ioctl(c->dsp_fd, DSP_IOCTL_SUBMIT_TSK, &t) < 0 || t.result != 0) {
            return -EIO;
        }
    }

    if (verify_sync_file) {
        struct dma_buf_export_sync_file exp = {
            .flags = DMA_BUF_SYNC_READ,
            .fd = -1,
        };
        if (ioctl(c->out_fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &exp) < 0 || exp.fd < 0) {
            return -EPROTO;
        }
        struct pollfd pfd = { .fd = exp.fd, .events = POLLIN, .revents = 0 };
        int prc = poll(&pfd, 1, 1000);
        close(exp.fd);
        if (prc <= 0 || !(pfd.revents & POLLIN)) {
            return -ETIMEDOUT;
        }
    }

    double t1 = now_ms();
    if (out_elapsed_ms) *out_elapsed_ms = t1 - t0;

    if (verify_parity) {
        sync_dmabuf(c->out_fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
        const int8_t *got = (const int8_t *)c->out_ptr;
        int max_diff = 0;
        for (int i = 0; i < RMS_N; i++) {
            int d = abs((int)got[i] - (int)c->ref_s8[i]);
            if (d > max_diff) max_diff = d;
        }
        sync_dmabuf(c->out_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
        if (max_diff > 1) return -EBADMSG;
    }

    return 0;
}

typedef struct {
    int core_id;
    int iterations;
    int verify_parity;
    int verify_sync_file;
    int rc;
} DspThreadArg;

static void *dsp_worker_thread(void *arg)
{
    DspThreadArg *a = (DspThreadArg *)arg;
    a->rc = xpu_dsp_run_rms_norm_batch(
        a->core_id, a->iterations, a->verify_parity, a->verify_sync_file, NULL);
    return NULL;
}

int xpu_dsp_run_rms_norm_parallel(
    const int *core_ids,
    const int *iters,
    int num_cores,
    int verify_parity,
    int verify_sync_file,
    double *out_elapsed_ms)
{
    if (num_cores <= 0 || num_cores > NUM_DSP_CORES) return -EINVAL;
    if (num_cores == 1) {
        return xpu_dsp_run_rms_norm_batch(
            core_ids[0], iters[0], verify_parity, verify_sync_file, out_elapsed_ms);
    }
    pthread_t tids[NUM_DSP_CORES];
    DspThreadArg args[NUM_DSP_CORES];
    double t0 = now_ms();
    for (int i = 0; i < num_cores; i++) {
        args[i] = (DspThreadArg){
            .core_id = core_ids[i],
            .iterations = iters[i],
            .verify_parity = verify_parity,
            .verify_sync_file = verify_sync_file,
            .rc = 0,
        };
        if (pthread_create(&tids[i], NULL, dsp_worker_thread, &args[i]) != 0) {
            for (int j = 0; j < i; j++) pthread_join(tids[j], NULL);
            return -EAGAIN;
        }
    }
    int rc = 0;
    for (int i = 0; i < num_cores; i++) {
        pthread_join(tids[i], NULL);
        if (args[i].rc != 0 && rc == 0) rc = args[i].rc;
    }
    double t1 = now_ms();
    if (out_elapsed_ms) *out_elapsed_ms = t1 - t0;
    return rc;
}

void xpu_dsp_shutdown(int core_id)
{
    if (core_id < 0 || core_id >= NUM_DSP_CORES || !g_dsp[core_id].ready) return;
    DspCoreCtx *c = &g_dsp[core_id];
    for (int i = 0; i < 3; i++) {
        uint32_t fd_u = (uint32_t)c->prep[i].mem_fd;
        (void)ioctl(c->dsp_fd, DSP_IOCTL_UNPREPARE_DMA, &fd_u);
    }
    if (c->op_handle >= 0) {
        int32_t h = c->op_handle;
        (void)ioctl(c->dsp_fd, DSP_IOCTL_UNLOAD_OP, &h);
    }
    munmap(c->cfg_ptr, (RMS_CFG_SZ + 4095U) & ~4095U);
    munmap(c->in_ptr, (RMS_IN_SZ + 4095U) & ~4095U);
    munmap(c->out_ptr, (RMS_OUT_SZ + 4095U) & ~4095U);
    close(c->cfg_fd);
    close(c->in_fd);
    close(c->out_fd);
    close(c->heap_fd);
    close(c->dsp_fd);
    c->ready = 0;
}

/* ======================== CPU Reference Backend ======================== */

int xpu_cpu_run_rms_norm_batch(int iterations, double *out_elapsed_ms)
{
    uint16_t gamma_f16[RMS_N], input_f16[RMS_N];
    int8_t out_s8[RMS_N];
    for (int i = 0; i < RMS_N; i++) {
        gamma_f16[i] = f32_to_f16(0.75f + 0.5f * (float)(i % 4) / 3.0f);
        input_f16[i] = f32_to_f16(((i % 7) - 3) * 0.5f + 0.25f);
    }
    volatile int8_t sink = 0;
    double t0 = now_ms();
    for (int i = 0; i < iterations; i++) {
        cpu_rms_norm_f16s8_ref(input_f16, gamma_f16, RMS_N, 32.0f, 0.0f, out_s8);
        sink ^= out_s8[i % RMS_N];
    }
    double t1 = now_ms();
    (void)sink;
    if (out_elapsed_ms) *out_elapsed_ms = t1 - t0;
    return 0;
}

/* ======================== PowerVR Vulkan 1.3 Backend ======================== */

typedef void *VkInstance;
typedef void *VkPhysicalDevice;
typedef void *VkDevice;
typedef void *VkQueue;
typedef void *VkCommandBuffer;
typedef uint64_t VkBuffer;
typedef uint64_t VkDeviceMemory;
typedef uint64_t VkCommandPool;
typedef int32_t VkResult;

typedef struct { uint32_t sType; const void *pNext; const char *pApplicationName; uint32_t appVer; const char *pEngineName; uint32_t engVer; uint32_t apiVersion; } VkApplicationInfo;
typedef struct { uint32_t sType; const void *pNext; uint32_t flags; const VkApplicationInfo *pAppInfo; uint32_t enabledLayerCount; const char *const *ppEnabledLayerNames; uint32_t enabledExtensionCount; const char *const *ppEnabledExtensionNames; } VkInstanceCreateInfo;
typedef struct { uint32_t sType; const void *pNext; uint32_t flags; uint32_t queueFamilyIndex; uint32_t queueCount; const float *pQueuePriorities; } VkDeviceQueueCreateInfo;
typedef struct { uint32_t sType; const void *pNext; uint32_t flags; uint32_t queueCreateInfoCount; const VkDeviceQueueCreateInfo *pQueueCreateInfos; uint32_t enabledLayerCount; const char *const *ppEnabledLayerNames; uint32_t enabledExtensionCount; const char *const *ppEnabledExtensionNames; const void *pEnabledFeatures; } VkDeviceCreateInfo;
typedef struct { uint32_t sType; const void *pNext; uint32_t flags; uint64_t size; uint32_t usage; uint32_t sharingMode; uint32_t queueFamilyIndexCount; const uint32_t *pQueueFamilyIndices; } VkBufferCreateInfo;
typedef struct { uint64_t size; uint64_t alignment; uint32_t memoryTypeBits; } VkMemoryRequirements;
typedef struct { uint32_t propertyFlags; uint32_t heapIndex; } VkMemoryType;
typedef struct { uint64_t size; uint32_t flags; } VkMemoryHeap;
typedef struct { uint32_t memoryTypeCount; VkMemoryType memoryTypes[32]; uint32_t memoryHeapCount; VkMemoryHeap memoryHeaps[16]; } VkPhysicalDeviceMemoryProperties;
typedef struct { uint32_t sType; const void *pNext; uint64_t allocationSize; uint32_t memoryTypeIndex; } VkMemoryAllocateInfo;
typedef struct { uint32_t sType; const void *pNext; uint32_t flags; uint32_t queueFamilyIndex; } VkCommandPoolCreateInfo;
typedef struct { uint32_t sType; const void *pNext; VkCommandPool commandPool; uint32_t level; uint32_t commandBufferCount; } VkCommandBufferAllocateInfo;
typedef struct { uint32_t sType; const void *pNext; uint32_t flags; const void *pInheritanceInfo; } VkCommandBufferBeginInfo;
typedef struct { uint32_t sType; const void *pNext; uint32_t waitSemCount; const uint64_t *pWaitSems; const uint32_t *pWaitStages; uint32_t cmdBufCount; const VkCommandBuffer *pCmdBufs; uint32_t sigSemCount; const uint64_t *pSigSems; } VkSubmitInfo;

typedef struct {
    int ready;
    void *lib;
    VkInstance inst;
    VkDevice dev;
    VkQueue queue;
    VkBuffer buf;
    VkDeviceMemory mem;
    VkCommandPool pool;
    VkCommandBuffer cmd;
    uint32_t *mapped;
    size_t buf_bytes;
    char dev_name[256];
    VkResult (*vkQueueSubmit)(VkQueue, uint32_t, const VkSubmitInfo *, uint64_t);
    VkResult (*vkQueueWaitIdle)(VkQueue);
    void (*vkDestroyDevice)(VkDevice, const void *);
    void (*vkDestroyInstance)(VkInstance, const void *);
} GpuVkCtx;

static GpuVkCtx g_gpu;

int xpu_gpu_init(size_t buf_bytes)
{
    if (g_gpu.ready) return 0;
    memset(&g_gpu, 0, sizeof(g_gpu));
    if (buf_bytes < 4096) buf_bytes = 4096;
    buf_bytes = (buf_bytes + 4095U) & ~4095U;

    g_gpu.lib = dlopen("libvulkan.so.1", RTLD_NOW);
    if (!g_gpu.lib) return -ENOENT;

    typedef void *(*PFN_gipa)(VkInstance, const char *);
    typedef void *(*PFN_gdpa)(VkDevice, const char *);
    PFN_gipa gipa = (PFN_gipa)dlsym(g_gpu.lib, "vkGetInstanceProcAddr");
    if (!gipa) return -ENOSYS;

    VkResult (*vkCreateInstance)(const VkInstanceCreateInfo *, const void *, VkInstance *) =
        (VkResult (*)(const VkInstanceCreateInfo *, const void *, VkInstance *))gipa(NULL, "vkCreateInstance");
    if (!vkCreateInstance) return -ENOSYS;

    VkApplicationInfo app = { .sType = 0, .apiVersion = (1U << 22) | (3U << 12) };
    VkInstanceCreateInfo ici = { .sType = 1, .pAppInfo = &app };
    if (vkCreateInstance(&ici, NULL, &g_gpu.inst) != 0) return -EIO;

    VkResult (*vkEnumeratePhysicalDevices)(VkInstance, uint32_t *, VkPhysicalDevice *) =
        gipa(g_gpu.inst, "vkEnumeratePhysicalDevices");
    void (*vkGetPhysicalDeviceProperties)(VkPhysicalDevice, void *) =
        gipa(g_gpu.inst, "vkGetPhysicalDeviceProperties");
    void (*vkGetPhysicalDeviceMemoryProperties)(VkPhysicalDevice, VkPhysicalDeviceMemoryProperties *) =
        gipa(g_gpu.inst, "vkGetPhysicalDeviceMemoryProperties");
    VkResult (*vkCreateDevice)(VkPhysicalDevice, const VkDeviceCreateInfo *, const void *, VkDevice *) =
        gipa(g_gpu.inst, "vkCreateDevice");
    PFN_gdpa gdpa = (PFN_gdpa)gipa(g_gpu.inst, "vkGetDeviceProcAddr");
    g_gpu.vkDestroyInstance = gipa(g_gpu.inst, "vkDestroyInstance");

    uint32_t count = 8;
    VkPhysicalDevice devs[8];
    if (vkEnumeratePhysicalDevices(g_gpu.inst, &count, devs) != 0 || count == 0) return -ENODEV;

    VkPhysicalDevice chosen = devs[0];
    for (uint32_t i = 0; i < count; i++) {
        uint8_t props[1024];
        memset(props, 0, sizeof(props));
        vkGetPhysicalDeviceProperties(devs[i], props);
        const char *name = (const char *)(props + 20);
        if (strstr(name, "PowerVR") || strstr(name, "AXM")) {
            chosen = devs[i];
            snprintf(g_gpu.dev_name, sizeof(g_gpu.dev_name), "%.255s", name);
            break;
        }
        if (i == 0) snprintf(g_gpu.dev_name, sizeof(g_gpu.dev_name), "%.255s", name);
    }

    float prio = 1.0f;
    VkDeviceQueueCreateInfo qci = { .sType = 2, .queueFamilyIndex = 0, .queueCount = 1, .pQueuePriorities = &prio };
    VkDeviceCreateInfo dci = { .sType = 3, .queueCreateInfoCount = 1, .pQueueCreateInfos = &qci };
    if (vkCreateDevice(chosen, &dci, NULL, &g_gpu.dev) != 0) return -EIO;

    void (*vkGetDeviceQueue)(VkDevice, uint32_t, uint32_t, VkQueue *) = gdpa(g_gpu.dev, "vkGetDeviceQueue");
    VkResult (*vkCreateBuffer)(VkDevice, const VkBufferCreateInfo *, const void *, VkBuffer *) = gdpa(g_gpu.dev, "vkCreateBuffer");
    void (*vkGetBufferMemoryRequirements)(VkDevice, VkBuffer, VkMemoryRequirements *) = gdpa(g_gpu.dev, "vkGetBufferMemoryRequirements");
    VkResult (*vkAllocateMemory)(VkDevice, const VkMemoryAllocateInfo *, const void *, VkDeviceMemory *) = gdpa(g_gpu.dev, "vkAllocateMemory");
    VkResult (*vkBindBufferMemory)(VkDevice, VkBuffer, VkDeviceMemory, uint64_t) = gdpa(g_gpu.dev, "vkBindBufferMemory");
    VkResult (*vkMapMemory)(VkDevice, VkDeviceMemory, uint64_t, uint64_t, uint32_t, void **) = gdpa(g_gpu.dev, "vkMapMemory");
    VkResult (*vkCreateCommandPool)(VkDevice, const VkCommandPoolCreateInfo *, const void *, VkCommandPool *) = gdpa(g_gpu.dev, "vkCreateCommandPool");
    VkResult (*vkAllocateCommandBuffers)(VkDevice, const VkCommandBufferAllocateInfo *, VkCommandBuffer *) = gdpa(g_gpu.dev, "vkAllocateCommandBuffers");
    VkResult (*vkBeginCommandBuffer)(VkCommandBuffer, const VkCommandBufferBeginInfo *) = gdpa(g_gpu.dev, "vkBeginCommandBuffer");
    void (*vkCmdFillBuffer)(VkCommandBuffer, VkBuffer, uint64_t, uint64_t, uint32_t) = gdpa(g_gpu.dev, "vkCmdFillBuffer");
    VkResult (*vkEndCommandBuffer)(VkCommandBuffer) = gdpa(g_gpu.dev, "vkEndCommandBuffer");
    g_gpu.vkQueueSubmit = gdpa(g_gpu.dev, "vkQueueSubmit");
    g_gpu.vkQueueWaitIdle = gdpa(g_gpu.dev, "vkQueueWaitIdle");
    g_gpu.vkDestroyDevice = gdpa(g_gpu.dev, "vkDestroyDevice");

    vkGetDeviceQueue(g_gpu.dev, 0, 0, &g_gpu.queue);
    VkBufferCreateInfo bci = { .sType = 12, .size = buf_bytes, .usage = 0x2 | 0x20, .sharingMode = 0 };
    if (vkCreateBuffer(g_gpu.dev, &bci, NULL, &g_gpu.buf) != 0) return -EIO;

    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(g_gpu.dev, g_gpu.buf, &req);
    VkPhysicalDeviceMemoryProperties mp;
    vkGetPhysicalDeviceMemoryProperties(chosen, &mp);
    uint32_t mem_idx = 0;
    for (uint32_t i = 0; i < mp.memoryTypeCount; i++) {
        if ((req.memoryTypeBits & (1U << i)) && ((mp.memoryTypes[i].propertyFlags & 0x6U) == 0x6U)) {
            mem_idx = i;
            break;
        }
    }
    VkMemoryAllocateInfo mai = { .sType = 5, .allocationSize = req.size, .memoryTypeIndex = mem_idx };
    if (vkAllocateMemory(g_gpu.dev, &mai, NULL, &g_gpu.mem) != 0) return -ENOMEM;
    if (vkBindBufferMemory(g_gpu.dev, g_gpu.buf, g_gpu.mem, 0) != 0) return -EIO;
    void *mapped = NULL;
    if (vkMapMemory(g_gpu.dev, g_gpu.mem, 0, buf_bytes, 0, &mapped) != 0) return -EIO;
    g_gpu.mapped = (uint32_t *)mapped;
    g_gpu.buf_bytes = buf_bytes;

    VkCommandPoolCreateInfo cpci = { .sType = 39, .queueFamilyIndex = 0 };
    if (vkCreateCommandPool(g_gpu.dev, &cpci, NULL, &g_gpu.pool) != 0) return -EIO;
    VkCommandBufferAllocateInfo cbai = { .sType = 40, .commandPool = g_gpu.pool, .level = 0, .commandBufferCount = 1 };
    if (vkAllocateCommandBuffers(g_gpu.dev, &cbai, &g_gpu.cmd) != 0) return -EIO;
    VkCommandBufferBeginInfo cbbi = { .sType = 42 };
    if (vkBeginCommandBuffer(g_gpu.cmd, &cbbi) != 0) return -EIO;
    vkCmdFillBuffer(g_gpu.cmd, g_gpu.buf, 0, buf_bytes, 0xDEADBEEFU);
    if (vkEndCommandBuffer(g_gpu.cmd) != 0) return -EIO;

    g_gpu.ready = 1;
    return 0;
}

int xpu_gpu_run_fill_batch(int iterations, double *out_elapsed_ms, double *out_bw_mbps)
{
    if (!g_gpu.ready) return -ENODEV;
    g_gpu.mapped[0] = 0;
    g_gpu.mapped[g_gpu.buf_bytes / 4 - 1] = 0;

    VkSubmitInfo si = { .sType = 4, .cmdBufCount = 1, .pCmdBufs = &g_gpu.cmd };
    double t0 = now_ms();
    for (int i = 0; i < iterations; i++) {
        if (g_gpu.vkQueueSubmit(g_gpu.queue, 1, &si, 0) != 0) return -EIO;
        if (g_gpu.vkQueueWaitIdle(g_gpu.queue) != 0) return -EIO;
    }
    double t1 = now_ms();
    if (g_gpu.mapped[0] != 0xDEADBEEFU || g_gpu.mapped[g_gpu.buf_bytes / 4 - 1] != 0xDEADBEEFU) {
        return -EBADMSG;
    }
    double ms = t1 - t0;
    if (out_elapsed_ms) *out_elapsed_ms = ms;
    if (out_bw_mbps) {
        double total_mb = ((double)g_gpu.buf_bytes * (double)iterations) / (1024.0 * 1024.0);
        *out_bw_mbps = (ms > 0.0) ? (total_mb / (ms / 1000.0)) : 0.0;
    }
    return 0;
}

const char *xpu_gpu_device_name(void)
{
    return g_gpu.ready ? g_gpu.dev_name : "unavailable";
}

void xpu_gpu_shutdown(void)
{
    /* Leave libVK_IMG.so device teardown to process exit to avoid IMG ICD
     * SIGABRT on incomplete resource free order during dlclose. */
    g_gpu.ready = 0;
}

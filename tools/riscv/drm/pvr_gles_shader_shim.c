// SPDX-License-Identifier: MPL-2.0
//
// PowerVR AXM-8-256 OpenGL ES 3.2 WebRender shader compatibility shim.
//
// Works around a compiler bug in PowerVR DDK 24.2@6643903 (`libufwriter.so`)
// where the `switch (segment)` inside Firefox WebRender's `cs_border_solid`
// vertex shader helper `get_outer_corner_scale(int segment)` fails with an
// opaque `Compile failed.`, causing Firefox to fall back from hardware PowerVR
// WebRender to CPU Software WebRender.
//
// Replacing the `switch (segment)` with the semantically identical branchless
// expression compiles cleanly on `PowerVR A-Series AXM-8-256` with zero errors
// and unlocks full GPU-accelerated WebRender + zero-copy DMA-BUF presentation.
//
// Built as a thin `DT_NEEDED` wrapper for `/opt/powervr-userspace/libGLESv2_PVR_MESA.so`
// forwarding all other symbols to `libGLESv2_PVR_REAL.so` (no `LD_PRELOAD` or
// `dlsym` interposition required).

#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>

typedef void (*p_glShaderSource)(unsigned int, int, const char *const *, const int *);

static const char *OLD_GOCS =
    "vec2 get_outer_corner_scale(int segment) {\n"
    "    vec2 p;\n\n"
    "    switch (segment) {\n"
    "        case SEGMENT_TOP_LEFT:\n"
    "            p = vec2(0.0, 0.0);\n"
    "            break;\n"
    "        case SEGMENT_TOP_RIGHT:\n"
    "            p = vec2(1.0, 0.0);\n"
    "            break;\n"
    "        case SEGMENT_BOTTOM_RIGHT:\n"
    "            p = vec2(1.0, 1.0);\n"
    "            break;\n"
    "        case SEGMENT_BOTTOM_LEFT:\n"
    "            p = vec2(0.0, 1.0);\n"
    "            break;\n"
    "        default:\n"
    "            // The result is only used for non-default segment cases\n"
    "            p = vec2(0.0);\n"
    "            break;\n"
    "    }\n\n"
    "    return p;\n"
    "}";

static const char *NEW_GOCS =
    "vec2 get_outer_corner_scale(int segment) {\n"
    "    float sx = (segment == SEGMENT_TOP_RIGHT || segment == SEGMENT_BOTTOM_RIGHT) ? 1.0 : 0.0;\n"
    "    float sy = (segment == SEGMENT_BOTTOM_RIGHT || segment == SEGMENT_BOTTOM_LEFT) ? 1.0 : 0.0;\n"
    "    return vec2(sx, sy);\n"
    "}";

static p_glShaderSource g_real_glShaderSource = NULL;

__attribute__((constructor))
static void init_pvr_gles_shader_shim(void) {
    void *h = dlopen("/opt/powervr-userspace/libGLESv2_PVR_REAL.so", RTLD_LAZY | RTLD_LOCAL);
    if (h) {
        p_glShaderSource fn = (p_glShaderSource)dlsym(h, "glShaderSource");
        __atomic_store_n(&g_real_glShaderSource, fn, __ATOMIC_RELEASE);
    }
}

__attribute__((visibility("default")))
void glShaderSource(unsigned int shader, int count, const char *const *strings, const int *lengths) {
    p_glShaderSource real_fn = __atomic_load_n(&g_real_glShaderSource, __ATOMIC_ACQUIRE);
    if (!real_fn) {
        void *h = dlopen("/opt/powervr-userspace/libGLESv2_PVR_REAL.so", RTLD_LAZY | RTLD_LOCAL);
        if (h) {
            real_fn = (p_glShaderSource)dlsym(h, "glShaderSource");
            __atomic_store_n(&g_real_glShaderSource, real_fn, __ATOMIC_RELEASE);
        }
    }
    if (!real_fn) {
        return;
    }

    size_t total = 0;
    for (int i = 0; i < count; i++) {
        if (!strings || !strings[i]) {
            real_fn(shader, count, strings, lengths);
            return;
        }
        size_t len = (lengths && lengths[i] >= 0) ? (size_t)lengths[i] : strlen(strings[i]);
        total += len;
    }

    char *buf = (char *)malloc(total + 1);
    if (!buf) {
        real_fn(shader, count, strings, lengths);
        return;
    }

    size_t off = 0;
    for (int i = 0; i < count; i++) {
        size_t len = (lengths && lengths[i] >= 0) ? (size_t)lengths[i] : strlen(strings[i]);
        memcpy(buf + off, strings[i], len);
        off += len;
    }
    buf[off] = '\0';

    char *hit = strstr(buf, OLD_GOCS);
    if (hit) {
        size_t old_len = strlen(OLD_GOCS);
        size_t new_len = strlen(NEW_GOCS);
        size_t prefix = (size_t)(hit - buf);
        size_t suffix = off - prefix - old_len;
        char *out = (char *)malloc(prefix + new_len + suffix + 1);
        if (out) {
            memcpy(out, buf, prefix);
            memcpy(out + prefix, NEW_GOCS, new_len);
            memcpy(out + prefix + new_len, hit + old_len, suffix);
            out[prefix + new_len + suffix] = '\0';
            const char *arr[1] = { out };
            int len1[1] = { (int)(prefix + new_len + suffix) };
            real_fn(shader, 1, arr, len1);
            free(out);
            free(buf);
            return;
        }
    }

    real_fn(shader, count, strings, lengths);
    free(buf);
}

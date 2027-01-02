// SPDX-License-Identifier: MPL-2.0
//
// FFmpeg/ESMPP zero-copy V4L2-DRM shim for Firefox 153 on Milk-V Megrez
// (ESWIN EIC7700X VC8000D VPU -> DMA-BUF NV12 -> PowerVR EGLImageTargetTexture2D).

#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct AVCodecHead {
    const char *name;
    const char *long_name;
    int32_t type;
    int32_t id;
    int32_t capabilities;
};

typedef void AVCodecContext;
typedef void AVDictionary;

static const void *(*os_codec_iterate)(void **) = NULL;
static const void *(*os_find_by_name)(const char *) = NULL;
static void *(*os_alloc_context3)(const void *) = NULL;
static int (*os_avcodec_open2)(AVCodecContext *, const void *, AVDictionary **) = NULL;
static int (*os_av_dict_set)(AVDictionary **, const char *, const char *, int) = NULL;
static void *(*real_dlsym)(void *, const char *) = NULL;

static const void *cached_h264_hw = NULL;
static const void *cached_hevc_hw = NULL;

#define MAX_V4L2_CTXS 64
static AVCodecContext *v4l2_ctxs[MAX_V4L2_CTXS];
static int v4l2_ctx_idx = 0;

static void mark_v4l2_ctx(AVCodecContext *ctx) {
    if (!ctx) return;
    v4l2_ctxs[v4l2_ctx_idx % MAX_V4L2_CTXS] = ctx;
    v4l2_ctx_idx++;
}

static int is_v4l2_ctx(AVCodecContext *ctx) {
    if (!ctx) return 0;
    for (int i = 0; i < MAX_V4L2_CTXS; i++) {
        if (v4l2_ctxs[i] == ctx) return 1;
    }
    return 0;
}

static void init_dlsym(void) {
    if (!real_dlsym) {
        real_dlsym = dlvsym(RTLD_NEXT, "dlsym", "GLIBC_2.27");
        if (!real_dlsym) real_dlsym = dlvsym(RTLD_NEXT, "dlsym", "GLIBC_2.34");
    }
}

static void ensure_rockos_av_dict_set(void) {
    if (os_av_dict_set) return;
    void *lavu = dlopen("/opt/eswin-vpu/ff-only/libavutil.so.59", RTLD_LAZY | RTLD_NOLOAD);
    if (!lavu) lavu = dlopen("libavutil.so.59", RTLD_LAZY | RTLD_NOLOAD);
    if (!lavu) lavu = dlopen("/opt/eswin-vpu/ff-only/libavutil.so.59", RTLD_LAZY);
    if (lavu) os_av_dict_set = real_dlsym(lavu, "av_dict_set");
}

static int is_rockos_avcodec(void *handle) {
    if (!handle || handle == RTLD_NEXT || handle == RTLD_DEFAULT) return 0;
    unsigned (*ver_fn)(void) = real_dlsym(handle, "avcodec_version");
    if (!ver_fn) {
        dlerror();
        return 0;
    }
    unsigned v = ver_fn();
    return ((v >> 16) == 61 && ((v >> 8) & 0xff) == 3);
}

static int want_v4l2_zerocopy(void) {
    const char *e = getenv("ES_FIREFOX_V4L2");
    return (!e || e[0] != '0');
}

static const void *wrapped_find_by_name(const char *name) {
    if (name && want_v4l2_zerocopy()) {
        if (strcmp(name, "h264_v4l2m2m") == 0) {
            if (!cached_h264_hw) cached_h264_hw = os_find_by_name("h264_esmppvdec");
            if (cached_h264_hw) return cached_h264_hw;
        } else if (strcmp(name, "hevc_v4l2m2m") == 0) {
            if (!cached_hevc_hw) cached_hevc_hw = os_find_by_name("hevc_esmppvdec");
            if (cached_hevc_hw) return cached_hevc_hw;
        }
    }
    return os_find_by_name(name);
}

static const void *maybe_swap_sw_codec(const void *codec) {
    if (!codec || !os_find_by_name || want_v4l2_zerocopy()) return codec;
    const struct AVCodecHead *h = (const struct AVCodecHead *)codec;
    if (!h->name) return codec;
    if (strcmp(h->name, "h264") == 0) {
        if (!cached_h264_hw) cached_h264_hw = os_find_by_name("h264_esmppvdec");
        if (cached_h264_hw) return cached_h264_hw;
    } else if (strcmp(h->name, "hevc") == 0) {
        if (!cached_hevc_hw) cached_hevc_hw = os_find_by_name("hevc_esmppvdec");
        if (cached_hevc_hw) return cached_hevc_hw;
    }
    return codec;
}

static const void *wrapped_codec_iterate(void **opaque) {
    while (1) {
        const void *c = os_codec_iterate(opaque);
        if (!c) return NULL;
        const struct AVCodecHead *h = (const struct AVCodecHead *)c;
        if (h->name && strncmp(h->name, "es_", 3) == 0) continue;
        return c;
    }
}

static void *wrapped_alloc_context3(const void *codec) {
    const void *swapped = maybe_swap_sw_codec(codec);
    void *ctx = os_alloc_context3(swapped);
    if (ctx && swapped && want_v4l2_zerocopy()) {
        const struct AVCodecHead *h = (const struct AVCodecHead *)swapped;
        if (h->name && strstr(h->name, "esmppvdec")) mark_v4l2_ctx(ctx);
    }
    return ctx;
}

static int wrapped_avcodec_open2(AVCodecContext *avctx, const void *codec, AVDictionary **options) {
    const void *swapped = maybe_swap_sw_codec(codec);
    const struct AVCodecHead *h = (const struct AVCodecHead *)swapped;
    int v4l2 = is_v4l2_ctx(avctx);
    int is_esmpp = v4l2 || (h && h->name && strstr(h->name, "esmppvdec"));
    if (is_esmpp) {
        ensure_rockos_av_dict_set();
        if (os_av_dict_set) {
            AVDictionary *local_opts = options ? *options : NULL;
            os_av_dict_set(&local_opts, "buf_cache_mode", "0", 0);
            if (want_v4l2_zerocopy() && v4l2) {
                os_av_dict_set(&local_opts, "dfd", "1", 0);
                os_av_dict_set(&local_opts, "dec_pixfmt", "nv12", 0);
                const char *ehf = getenv("ES_EXTRA_HW_FRAMES"); os_av_dict_set(&local_opts, "extra_hw_frames", (ehf && ehf[0]) ? ehf : "12", 0);
            }
            if (options) {
                *options = local_opts;
                return os_avcodec_open2(avctx, swapped, options);
            }
            return os_avcodec_open2(avctx, swapped, &local_opts);
        }
    }
    return os_avcodec_open2(avctx, swapped, options);
}

void *dlsym(void *handle, const char *symbol) {
    init_dlsym();
    void *sym = real_dlsym(handle, symbol);
    if (!sym || !symbol) return sym;
    if (symbol[0] == 'a' && symbol[1] == 'v') {
        if (strcmp(symbol, "av_codec_iterate") == 0 && is_rockos_avcodec(handle)) {
            os_codec_iterate = sym;
            if (!os_find_by_name) os_find_by_name = real_dlsym(handle, "avcodec_find_decoder_by_name");
            return (void *)wrapped_codec_iterate;
        }
        if (strcmp(symbol, "avcodec_find_decoder_by_name") == 0 && is_rockos_avcodec(handle)) {
            os_find_by_name = sym;
            return (void *)wrapped_find_by_name;
        }
        if (strcmp(symbol, "avcodec_alloc_context3") == 0 && is_rockos_avcodec(handle)) {
            os_alloc_context3 = sym;
            if (!os_find_by_name) os_find_by_name = real_dlsym(handle, "avcodec_find_decoder_by_name");
            return (void *)wrapped_alloc_context3;
        }
        if (strcmp(symbol, "avcodec_open2") == 0 && is_rockos_avcodec(handle)) {
            os_avcodec_open2 = sym;
            if (!os_find_by_name) os_find_by_name = real_dlsym(handle, "avcodec_find_decoder_by_name");
            return (void *)wrapped_avcodec_open2;
        }
    }
    return sym;
}

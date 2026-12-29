#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* Minimal CUDA Driver API subset loaded dynamically from libcuda.so.1 */
typedef int CUresult;
typedef uint64_t CUdeviceptr;
typedef void *CUcontext;
typedef void *CUexternalMemory;
typedef void *CUstream;
typedef void *CUarray;
typedef struct { size_t Width, Height, Depth; int Format; unsigned int NumChannels, Flags; } CUDA_ARRAY3D_DESCRIPTOR;
#define CUDA_VERSION 12000

#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_cuda.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libdrm/drm_fourcc.h>
#include <libswscale/swscale.h>

typedef struct {
    int type; /* 1 = CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD */
    union {
        int fd;
        struct {
            void *handle;
            const void *name;
        } win32;
        const void *nvscibuf;
    } handle;
    uint64_t size;
    uint32_t flags;
    uint32_t reserved[16];
} CUDA_EXTERNAL_MEMORY_HANDLE_DESC;

typedef struct {
    uint64_t offset;
    uint64_t size;
    uint32_t flags;
    uint32_t reserved[16];
} CUDA_EXTERNAL_MEMORY_BUFFER_DESC;

typedef struct {
    size_t srcXInBytes, srcY;
    int srcMemoryType; /* 2 = CU_MEMORYTYPE_DEVICE */
    const void *srcHost;
    CUdeviceptr srcDevice;
    void *srcArray;
    size_t srcPitch;

    size_t dstXInBytes, dstY;
    int dstMemoryType; /* 2 = CU_MEMORYTYPE_DEVICE */
    void *dstHost;
    CUdeviceptr dstDevice;
    void *dstArray;
    size_t dstPitch;

    size_t WidthInBytes;
    size_t Height;
} CUDA_MEMCPY2D;

typedef CUresult (*pfn_cuCtxPushCurrent)(CUcontext);
typedef CUresult (*pfn_cuCtxPopCurrent)(CUcontext *);
typedef CUresult (*pfn_cuImportExternalMemory)(CUexternalMemory *, const CUDA_EXTERNAL_MEMORY_HANDLE_DESC *);
typedef CUresult (*pfn_cuExternalMemoryGetMappedBuffer)(CUdeviceptr *, CUexternalMemory, const CUDA_EXTERNAL_MEMORY_BUFFER_DESC *);
typedef CUresult (*pfn_cuDestroyExternalMemory)(CUexternalMemory);
typedef CUresult (*pfn_cuMemcpy2D)(const CUDA_MEMCPY2D *);
typedef CUresult (*pfn_cuCtxSynchronize)(void);

typedef void (*OcPacketCb)(const uint8_t *data, int size, int64_t pts, int key, void *userdata);

enum OcBackend {
    OC_BACKEND_CUDA_ZERO_COPY = 1,
    OC_BACKEND_NVENC_CPU = 2,
    OC_BACKEND_VAAPI_ZERO_COPY = 3,
    OC_BACKEND_VAAPI_CPU = 4,
    OC_BACKEND_X264 = 5,
};

typedef struct {
    AVCodecContext *ctx;
    AVBufferRef *hw_device;
    AVBufferRef *hw_frames;
    AVFrame *last_frame;
    AVFrame *sw_nv12;
    AVPacket *pkt;
    struct SwsContext *sws;
    int sws_w, sws_h, sws_fmt;

    /* CUDA external memory interop (zero-copy Vulkan Compute -> NVENC) */
    void *libcuda;
    pfn_cuCtxPushCurrent cuCtxPushCurrent;
    pfn_cuCtxPopCurrent cuCtxPopCurrent;
    pfn_cuImportExternalMemory cuImportExternalMemory;
    pfn_cuExternalMemoryGetMappedBuffer cuExternalMemoryGetMappedBuffer;
    pfn_cuDestroyExternalMemory cuDestroyExternalMemory;
    pfn_cuMemcpy2D cuMemcpy2D;
    pfn_cuCtxSynchronize cuCtxSynchronize;
    CUexternalMemory cuda_ext_mem;
    CUdeviceptr cuda_ext_ptr;
    uint32_t ext_y_stride;
    uint32_t ext_uv_offset;

    /* VA-API zero-copy filter graph (DRM_PRIME -> VAAPI -> scale_vaapi=nv12) */
    AVFilterGraph *va_graph;
    AVFilterContext *va_src;
    AVFilterContext *va_sink;
    int va_src_w, va_src_h;
    AVBufferRef *drm_device;

    uint32_t w, h, fps;
    int backend;
    char name[96];
    char notes[256];
} OcEncoder;

static int load_cuda(OcEncoder *e) {
    e->libcuda = dlopen("libcuda.so.1", RTLD_LAZY);
    if (!e->libcuda) return -1;
    e->cuCtxPushCurrent = (pfn_cuCtxPushCurrent)dlsym(e->libcuda, "cuCtxPushCurrent_v2");
    if (!e->cuCtxPushCurrent) e->cuCtxPushCurrent = (pfn_cuCtxPushCurrent)dlsym(e->libcuda, "cuCtxPushCurrent");
    e->cuCtxPopCurrent = (pfn_cuCtxPopCurrent)dlsym(e->libcuda, "cuCtxPopCurrent_v2");
    if (!e->cuCtxPopCurrent) e->cuCtxPopCurrent = (pfn_cuCtxPopCurrent)dlsym(e->libcuda, "cuCtxPopCurrent");
    e->cuImportExternalMemory = (pfn_cuImportExternalMemory)dlsym(e->libcuda, "cuImportExternalMemory");
    e->cuExternalMemoryGetMappedBuffer = (pfn_cuExternalMemoryGetMappedBuffer)dlsym(e->libcuda, "cuExternalMemoryGetMappedBuffer");
    e->cuDestroyExternalMemory = (pfn_cuDestroyExternalMemory)dlsym(e->libcuda, "cuDestroyExternalMemory");
    e->cuMemcpy2D = (pfn_cuMemcpy2D)dlsym(e->libcuda, "cuMemcpy2D_v2");
    if (!e->cuMemcpy2D) e->cuMemcpy2D = (pfn_cuMemcpy2D)dlsym(e->libcuda, "cuMemcpy2D");
    e->cuCtxSynchronize = (pfn_cuCtxSynchronize)dlsym(e->libcuda, "cuCtxSynchronize");
    if (!e->cuCtxPushCurrent || !e->cuCtxPopCurrent || !e->cuImportExternalMemory ||
        !e->cuExternalMemoryGetMappedBuffer || !e->cuDestroyExternalMemory || !e->cuMemcpy2D) {
        dlclose(e->libcuda);
        e->libcuda = NULL;
        return -1;
    }
    return 0;
}

static void apply_rate_control(AVCodecContext *ctx, const char *codec_name, int rc_mode, uint32_t a1, uint32_t a2) {
    /* rc_mode: 0=Quality(q), 1=QualityMax(q,peak), 2=PeakVbr(mean,peak), 3=Vbr(mean) */
    int is_nvenc = strcmp(codec_name, "h264_nvenc") == 0;
    int is_vaapi = strcmp(codec_name, "h264_vaapi") == 0;
    int is_x264  = strcmp(codec_name, "libx264") == 0;

    if (is_nvenc) {
        av_opt_set(ctx->priv_data, "preset", "p4", 0);
        av_opt_set(ctx->priv_data, "tune", "ll", 0);
        av_opt_set(ctx->priv_data, "profile", "main", 0);
        av_opt_set_int(ctx->priv_data, "zerolatency", 1, 0);
        av_opt_set_int(ctx->priv_data, "forced-idr", 1, 0);
        av_opt_set_int(ctx->priv_data, "dpb_size", 1, 0);
        av_opt_set(ctx->priv_data, "rc", "vbr", 0);
        if (rc_mode == 0 || rc_mode == 1) {
            int cq = (int)((100 - (int)(a1 > 100 ? 100 : a1)) * 34 / 100 + 14);
            av_opt_set_int(ctx->priv_data, "cq", cq, 0);
            ctx->bit_rate = 0;
            if (rc_mode == 1) {
                ctx->rc_max_rate = a2;
                ctx->rc_buffer_size = a2;
            }
        } else if (rc_mode == 2) {
            ctx->bit_rate = a1;
            ctx->rc_max_rate = a2;
            ctx->rc_buffer_size = a2;
        } else {
            ctx->bit_rate = a1;
        }
    } else if (is_vaapi) {
        av_opt_set(ctx->priv_data, "profile", "main", 0);
        if (rc_mode == 0 || rc_mode == 1) {
            int qp = (int)((100 - (int)(a1 > 100 ? 100 : a1)) * 34 / 100 + 14);
            av_opt_set_int(ctx->priv_data, "qp", qp, 0);
            if (rc_mode == 1) {
                ctx->rc_max_rate = a2;
                ctx->rc_buffer_size = a2;
            }
        } else if (rc_mode == 2) {
            av_opt_set(ctx->priv_data, "rc_mode", "VBR", 0);
            ctx->bit_rate = a1;
            ctx->rc_max_rate = a2;
            ctx->rc_buffer_size = a2;
        } else {
            av_opt_set(ctx->priv_data, "rc_mode", "VBR", 0);
            ctx->bit_rate = a1;
        }
    } else if (is_x264) {
        av_opt_set(ctx->priv_data, "preset", "ultrafast", 0);
        av_opt_set(ctx->priv_data, "tune", "zerolatency", 0);
        av_opt_set(ctx->priv_data, "profile", "main", 0);
        if (rc_mode == 0 || rc_mode == 1) {
            int crf = (int)((100 - (int)(a1 > 100 ? 100 : a1)) * 34 / 100 + 14);
            av_opt_set_int(ctx->priv_data, "crf", crf, 0);
            if (rc_mode == 1) {
                ctx->rc_max_rate = a2;
                ctx->rc_buffer_size = a2;
            }
        } else if (rc_mode == 2) {
            ctx->bit_rate = a1;
            ctx->rc_max_rate = a2;
            ctx->rc_buffer_size = a2;
        } else {
            ctx->bit_rate = a1;
        }
    }
}

static int open_nvenc(OcEncoder *e, uint32_t w, uint32_t h, uint32_t fps, int rc_mode, uint32_t a1, uint32_t a2,
                      uint32_t gop, int vk_fd, uint64_t vk_size, uint32_t y_stride, uint32_t uv_offset) {
    const AVCodec *codec = avcodec_find_encoder_by_name("h264_nvenc");
    if (!codec) return -1;

    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    if (!ctx) return -1;
    ctx->width = (int)w;
    ctx->height = (int)h;
    ctx->time_base = (AVRational){1, (int)fps};
    ctx->framerate = (AVRational){(int)fps, 1};
    ctx->gop_size = (int)(gop * 300); /* keyframes forced explicitly */
    ctx->max_b_frames = 0;
    ctx->refs = 1;
    ctx->color_primaries = AVCOL_PRI_BT709;
    ctx->color_trc = AVCOL_TRC_BT709;
    ctx->colorspace = AVCOL_SPC_BT709;
    ctx->color_range = AVCOL_RANGE_MPEG;

    apply_rate_control(ctx, "h264_nvenc", rc_mode, a1, a2);

    /* Try zero-copy CUDA HW frames if Vulkan NV12 FD was supplied */
    if (vk_fd >= 0 && load_cuda(e) == 0) {
        if (av_hwdevice_ctx_create(&e->hw_device, AV_HWDEVICE_TYPE_CUDA, NULL, NULL, 0) == 0) {
            AVHWDeviceContext *dctx = (AVHWDeviceContext *)e->hw_device->data;
            AVCUDADeviceContext *cctx = (AVCUDADeviceContext *)dctx->hwctx;

            CUcontext popped = NULL;
            if (e->cuCtxPushCurrent(cctx->cuda_ctx) == 0) {
                int dup_fd = dup(vk_fd);
                CUDA_EXTERNAL_MEMORY_HANDLE_DESC hd;
                memset(&hd, 0, sizeof(hd));
                hd.type = 1; /* CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD */
                hd.handle.fd = dup_fd;
                hd.size = vk_size;

                CUresult cr = e->cuImportExternalMemory(&e->cuda_ext_mem, &hd);
                if (cr == 0) {
                    CUDA_EXTERNAL_MEMORY_BUFFER_DESC bd;
                    memset(&bd, 0, sizeof(bd));
                    bd.offset = 0;
                    bd.size = vk_size;
                    cr = e->cuExternalMemoryGetMappedBuffer(&e->cuda_ext_ptr, e->cuda_ext_mem, &bd);
                } else if (dup_fd >= 0) {
                    close(dup_fd);
                }
                e->cuCtxPopCurrent(&popped);

                if (cr == 0 && e->cuda_ext_ptr != 0) {
                    e->hw_frames = av_hwframe_ctx_alloc(e->hw_device);
                    AVHWFramesContext *fctx = (AVHWFramesContext *)e->hw_frames->data;
                    fctx->format = AV_PIX_FMT_CUDA;
                    fctx->sw_format = AV_PIX_FMT_NV12;
                    fctx->width = (int)w;
                    fctx->height = (int)h;
                    fctx->initial_pool_size = 4;
                    if (av_hwframe_ctx_init(e->hw_frames) == 0) {
                        ctx->pix_fmt = AV_PIX_FMT_CUDA;
                        ctx->hw_frames_ctx = av_buffer_ref(e->hw_frames);
                        if (avcodec_open2(ctx, codec, NULL) == 0) {
                            e->ctx = ctx;
                            e->backend = OC_BACKEND_CUDA_ZERO_COPY;
                            e->ext_y_stride = y_stride;
                            e->ext_uv_offset = uv_offset;
                            snprintf(e->name, sizeof(e->name), "NVIDIA NVENC H.264 (CUDA zero-copy)");
                            return 0;
                        }
                    }
                }
            }
        }
        /* Clean up failed zero-copy attempt and fall through to NVENC CPU upload */
        if (e->cuda_ext_mem) { e->cuDestroyExternalMemory(e->cuda_ext_mem); e->cuda_ext_mem = NULL; }
        av_buffer_unref(&e->hw_frames);
        av_buffer_unref(&e->hw_device);
    }

    ctx->pix_fmt = AV_PIX_FMT_NV12;
    ctx->hw_frames_ctx = NULL;
    if (avcodec_open2(ctx, codec, NULL) == 0) {
        e->ctx = ctx;
        e->backend = OC_BACKEND_NVENC_CPU;
        snprintf(e->name, sizeof(e->name), "NVIDIA NVENC H.264");
        return 0;
    }

    avcodec_free_context(&ctx);
    return -1;
}

static int open_vaapi(OcEncoder *e, uint32_t w, uint32_t h, uint32_t fps, int rc_mode, uint32_t a1, uint32_t a2, uint32_t gop) {
    const AVCodec *codec = avcodec_find_encoder_by_name("h264_vaapi");
    if (!codec) return -1;
    if (av_hwdevice_ctx_create(&e->hw_device, AV_HWDEVICE_TYPE_VAAPI, "/dev/dri/renderD128", NULL, 0) < 0) {
        return -1;
    }
    e->hw_frames = av_hwframe_ctx_alloc(e->hw_device);
    if (!e->hw_frames) { av_buffer_unref(&e->hw_device); return -1; }
    AVHWFramesContext *fctx = (AVHWFramesContext *)e->hw_frames->data;
    fctx->format = AV_PIX_FMT_VAAPI;
    fctx->sw_format = AV_PIX_FMT_NV12;
    fctx->width = (int)w;
    fctx->height = (int)h;
    fctx->initial_pool_size = 8;
    if (av_hwframe_ctx_init(e->hw_frames) < 0) {
        av_buffer_unref(&e->hw_frames);
        av_buffer_unref(&e->hw_device);
        return -1;
    }

    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    ctx->width = (int)w;
    ctx->height = (int)h;
    ctx->time_base = (AVRational){1, (int)fps};
    ctx->framerate = (AVRational){(int)fps, 1};
    ctx->gop_size = (int)(gop * 300);
    ctx->max_b_frames = 0;
    ctx->refs = 1;
    ctx->pix_fmt = AV_PIX_FMT_VAAPI;
    ctx->hw_frames_ctx = av_buffer_ref(e->hw_frames);
    ctx->color_primaries = AVCOL_PRI_BT709;
    ctx->color_trc = AVCOL_TRC_BT709;
    ctx->colorspace = AVCOL_SPC_BT709;
    ctx->color_range = AVCOL_RANGE_MPEG;
    apply_rate_control(ctx, "h264_vaapi", rc_mode, a1, a2);

    if (avcodec_open2(ctx, codec, NULL) == 0) {
        e->ctx = ctx;
        e->backend = OC_BACKEND_VAAPI_ZERO_COPY;
        snprintf(e->name, sizeof(e->name), "VA-API H.264");
        return 0;
    }
    avcodec_free_context(&ctx);
    av_buffer_unref(&e->hw_frames);
    av_buffer_unref(&e->hw_device);
    return -1;
}

static int open_x264(OcEncoder *e, uint32_t w, uint32_t h, uint32_t fps, int rc_mode, uint32_t a1, uint32_t a2, uint32_t gop) {
    const AVCodec *codec = avcodec_find_encoder_by_name("libx264");
    if (!codec) return -1;
    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    ctx->width = (int)w;
    ctx->height = (int)h;
    ctx->time_base = (AVRational){1, (int)fps};
    ctx->framerate = (AVRational){(int)fps, 1};
    ctx->gop_size = (int)(gop * 300);
    ctx->max_b_frames = 0;
    ctx->refs = 1;
    ctx->pix_fmt = AV_PIX_FMT_NV12;
    ctx->color_primaries = AVCOL_PRI_BT709;
    ctx->color_trc = AVCOL_TRC_BT709;
    ctx->colorspace = AVCOL_SPC_BT709;
    ctx->color_range = AVCOL_RANGE_MPEG;
    apply_rate_control(ctx, "libx264", rc_mode, a1, a2);

    if (avcodec_open2(ctx, codec, NULL) == 0) {
        e->ctx = ctx;
        e->backend = OC_BACKEND_X264;
        snprintf(e->name, sizeof(e->name), "x264 H.264 (CPU fallback)");
        return 0;
    }
    avcodec_free_context(&ctx);
    return -1;
}

OcEncoder *oc_enc_open(
    uint32_t w, uint32_t h, uint32_t fps,
    int rc_mode, uint32_t a1, uint32_t a2, uint32_t gop,
    int vk_nv12_fd, uint64_t vk_nv12_size, uint32_t y_stride, uint32_t uv_offset,
    char *err_buf, size_t err_cap
) {
    av_log_set_level(AV_LOG_ERROR);
    OcEncoder *e = calloc(1, sizeof(OcEncoder));
    if (!e) return NULL;
    e->w = w; e->h = h; e->fps = fps;
    e->pkt = av_packet_alloc();
    e->sw_nv12 = av_frame_alloc();
    e->sw_nv12->format = AV_PIX_FMT_NV12;
    e->sw_nv12->width = (int)w;
    e->sw_nv12->height = (int)h;
    av_frame_get_buffer(e->sw_nv12, 32);

    if (open_nvenc(e, w, h, fps, rc_mode, a1, a2, gop, vk_nv12_fd, vk_nv12_size, y_stride, uv_offset) == 0) {
        return e;
    }
    if (open_vaapi(e, w, h, fps, rc_mode, a1, a2, gop) == 0) {
        return e;
    }
    if (open_x264(e, w, h, fps, rc_mode, a1, a2, gop) == 0) {
        return e;
    }
    snprintf(err_buf, err_cap, "No usable H.264 encoder found (tried h264_nvenc, h264_vaapi, libx264)");
    av_frame_free(&e->sw_nv12);
    av_packet_free(&e->pkt);
    free(e);
    return NULL;
}

const char *oc_enc_name(OcEncoder *e) {
    return e ? e->name : "";
}

int oc_enc_backend(OcEncoder *e) {
    return e ? e->backend : 0;
}

static int drain_packets(OcEncoder *e, OcPacketCb cb, void *userdata) {
    while (1) {
        int r = avcodec_receive_packet(e->ctx, e->pkt);
        if (r == AVERROR(EAGAIN) || r == AVERROR_EOF) return 0;
        if (r < 0) return r;
        int key = (e->pkt->flags & AV_PKT_FLAG_KEY) ? 1 : 0;
        if (cb) cb(e->pkt->data, e->pkt->size, e->pkt->pts, key, userdata);
        av_packet_unref(e->pkt);
    }
}

static int submit_frame(OcEncoder *e, AVFrame *frame, int64_t pts, int force_key, OcPacketCb cb, void *userdata) {
    frame->pts = pts;
    frame->pict_type = force_key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
#ifdef AV_FRAME_FLAG_KEY
    if (force_key) frame->flags |= AV_FRAME_FLAG_KEY;
    else frame->flags &= ~AV_FRAME_FLAG_KEY;
#endif
    int r = avcodec_send_frame(e->ctx, frame);
    if (r < 0) return r;
    av_frame_free(&e->last_frame);
    e->last_frame = av_frame_clone(frame);
    return drain_packets(e, cb, userdata);
}

/* Zero-copy NVIDIA path: Vulkan compute shader wrote NV12 into shared CUDA external buffer */
int oc_enc_encode_cuda_ext(OcEncoder *e, int64_t pts, int force_key, OcPacketCb cb, void *userdata) {
    if (!e || e->backend != OC_BACKEND_CUDA_ZERO_COPY) return -EINVAL;
    AVFrame *hw = av_frame_alloc();
    if (!hw) return -ENOMEM;
    int r = av_hwframe_get_buffer(e->hw_frames, hw, 0);
    if (r < 0) { av_frame_free(&hw); return r; }

    AVHWDeviceContext *dctx = (AVHWDeviceContext *)e->hw_device->data;
    AVCUDADeviceContext *cctx = (AVCUDADeviceContext *)dctx->hwctx;
    CUcontext popped = NULL;
    if (e->cuCtxPushCurrent(cctx->cuda_ctx) != 0) {
        av_frame_free(&hw);
        return -EIO;
    }

    /* GPU-to-GPU VRAM copy (Y plane + UV plane) into FFmpeg's pooled NVENC surface */
    CUDA_MEMCPY2D cp;
    memset(&cp, 0, sizeof(cp));
    cp.srcMemoryType = 2; /* DEVICE */
    cp.dstMemoryType = 2; /* DEVICE */
    cp.srcDevice = e->cuda_ext_ptr;
    cp.srcPitch = e->ext_y_stride;
    cp.dstDevice = (CUdeviceptr)hw->data[0];
    cp.dstPitch = (size_t)hw->linesize[0];
    cp.WidthInBytes = e->w;
    cp.Height = e->h;
    CUresult cr = e->cuMemcpy2D(&cp);
    if (cr == 0) {
        cp.srcDevice = e->cuda_ext_ptr + e->ext_uv_offset;
        cp.srcPitch = e->ext_y_stride;
        cp.dstDevice = (CUdeviceptr)hw->data[1];
        cp.dstPitch = (size_t)hw->linesize[1];
        cp.WidthInBytes = e->w;
        cp.Height = e->h / 2;
        cr = e->cuMemcpy2D(&cp);
    }
    if (cr == 0 && e->cuCtxSynchronize) e->cuCtxSynchronize();
    e->cuCtxPopCurrent(&popped);

    if (cr != 0) {
        av_frame_free(&hw);
        return -EIO;
    }
    hw->color_primaries = AVCOL_PRI_BT709;
    hw->color_trc = AVCOL_TRC_BT709;
    hw->colorspace = AVCOL_SPC_BT709;
    hw->color_range = AVCOL_RANGE_MPEG;

    r = submit_frame(e, hw, pts, force_key, cb, userdata);
    av_frame_free(&hw);
    return r;
}

/* Zero-copy AMD/Intel VA-API path: DRM_PRIME DMA-BUF -> VA-API -> scale_vaapi(nv12) -> h264_vaapi */
int oc_enc_encode_dmabuf_vaapi(
    OcEncoder *e,
    int fd, uint32_t src_w, uint32_t src_h, uint32_t fourcc, uint64_t modifier,
    uint32_t stride, uint32_t offset,
    int64_t pts, int force_key, OcPacketCb cb, void *userdata
) {
    if (!e || e->backend != OC_BACKEND_VAAPI_ZERO_COPY || fd < 0) return -EINVAL;

    if (!e->va_graph || e->va_src_w != (int)src_w || e->va_src_h != (int)src_h) {
        if (e->va_graph) avfilter_graph_free(&e->va_graph);
        e->va_graph = avfilter_graph_alloc();
        if (!e->va_graph) return -ENOMEM;

        char args[256];
        snprintf(args, sizeof(args), "video_size=%ux%u:pix_fmt=%d:time_base=1/%u:pixel_aspect=1/1",
                 src_w, src_h, AV_PIX_FMT_VAAPI, e->fps);
        const AVFilter *bufsrc = avfilter_get_by_name("buffer");
        const AVFilter *bufsink = avfilter_get_by_name("buffersink");
        const AVFilter *scale = avfilter_get_by_name("scale_vaapi");
        if (!bufsrc || !bufsink || !scale) return -ENOSYS;

        AVFilterContext *sc = NULL;
        if (avfilter_graph_create_filter(&e->va_src, bufsrc, "in", args, NULL, e->va_graph) < 0) return -EINVAL;
        if (avfilter_graph_create_filter(&e->va_sink, bufsink, "out", NULL, NULL, e->va_graph) < 0) return -EINVAL;
        char sargs[128];
        snprintf(sargs, sizeof(sargs), "w=%u:h=%u:format=nv12", e->w, e->h);
        if (avfilter_graph_create_filter(&sc, scale, "scale", sargs, NULL, e->va_graph) < 0) return -EINVAL;

        /* Attach VA-API hw_device to scale_vaapi and source frames */
        sc->hw_device_ctx = av_buffer_ref(e->hw_device);
        AVBufferRef *in_frames = av_hwframe_ctx_alloc(e->hw_device);
        AVHWFramesContext *ifc = (AVHWFramesContext *)in_frames->data;
        ifc->format = AV_PIX_FMT_VAAPI;
        ifc->sw_format = AV_PIX_FMT_BGRA;
        ifc->width = (int)src_w;
        ifc->height = (int)src_h;
        ifc->initial_pool_size = 2;
        if (av_hwframe_ctx_init(in_frames) < 0) { av_buffer_unref(&in_frames); return -EINVAL; }

        AVBufferSrcParameters *par = av_buffersrc_parameters_alloc();
        par->format = AV_PIX_FMT_VAAPI;
        par->width = (int)src_w;
        par->height = (int)src_h;
        par->hw_frames_ctx = in_frames;
        av_buffersrc_parameters_set(e->va_src, par);
        av_free(par);
        av_buffer_unref(&in_frames);

        if (avfilter_link(e->va_src, 0, sc, 0) < 0 || avfilter_link(sc, 0, e->va_sink, 0) < 0 ||
            avfilter_graph_config(e->va_graph, NULL) < 0) {
            avfilter_graph_free(&e->va_graph);
            return -EINVAL;
        }
        e->va_src_w = (int)src_w;
        e->va_src_h = (int)src_h;
    }

    AVDRMFrameDescriptor desc;
    memset(&desc, 0, sizeof(desc));
    desc.nb_objects = 1;
    desc.objects[0].fd = fd;
    desc.objects[0].size = (size_t)stride * src_h + offset;
    desc.objects[0].format_modifier = modifier;
    desc.nb_layers = 1;
    desc.layers[0].format = fourcc;
    desc.layers[0].nb_planes = 1;
    desc.layers[0].planes[0].object_index = 0;
    desc.layers[0].planes[0].offset = (ptrdiff_t)offset;
    desc.layers[0].planes[0].pitch = (ptrdiff_t)stride;

    AVFrame *drm_f = av_frame_alloc();
    drm_f->format = AV_PIX_FMT_DRM_PRIME;
    drm_f->width = (int)src_w;
    drm_f->height = (int)src_h;
    drm_f->data[0] = (uint8_t *)&desc;

    AVFrame *va_in = av_frame_alloc();
    va_in->format = AV_PIX_FMT_VAAPI;
    va_in->width = (int)src_w;
    va_in->height = (int)src_h;
    va_in->hw_frames_ctx = av_buffer_ref(e->hw_frames);
    int r = av_hwframe_map(va_in, drm_f, AV_HWFRAME_MAP_READ);
    av_frame_free(&drm_f);
    if (r < 0) { av_frame_free(&va_in); return r; }

    va_in->pts = pts;
    r = av_buffersrc_add_frame_flags(e->va_src, va_in, AV_BUFFERSRC_FLAG_KEEP_REF);
    av_frame_free(&va_in);
    if (r < 0) return r;

    AVFrame *out_f = av_frame_alloc();
    r = av_buffersink_get_frame(e->va_sink, out_f);
    if (r == 0) {
        r = submit_frame(e, out_f, pts, force_key, cb, userdata);
    }
    av_frame_free(&out_f);
    return r;
}

/* CPU BGRA/RGBA frame fallback (MemFd / X11 / synthetic test) */
int oc_enc_encode_bgra(
    OcEncoder *e,
    const uint8_t *data, uint32_t stride, uint32_t src_w, uint32_t src_h, uint32_t swap_rb,
    int64_t pts, int force_key, OcPacketCb cb, void *userdata
) {
    if (!e || !data) return -EINVAL;
    enum AVPixelFormat src_fmt = swap_rb ? AV_PIX_FMT_RGBA : AV_PIX_FMT_BGRA;
    if (!e->sws || e->sws_w != (int)src_w || e->sws_h != (int)src_h || e->sws_fmt != src_fmt) {
        if (e->sws) sws_freeContext(e->sws);
        e->sws = sws_getContext((int)src_w, (int)src_h, src_fmt,
                                (int)e->w, (int)e->h, AV_PIX_FMT_NV12,
                                SWS_BILINEAR, NULL, NULL, NULL);
        e->sws_w = (int)src_w; e->sws_h = (int)src_h; e->sws_fmt = src_fmt;
    }
    if (!e->sws) return -ENOMEM;

    av_frame_make_writable(e->sw_nv12);
    const uint8_t *src_slice[1] = { data };
    int src_stride[1] = { (int)stride };
    sws_scale(e->sws, src_slice, src_stride, 0, (int)src_h, e->sw_nv12->data, e->sw_nv12->linesize);
    e->sw_nv12->color_primaries = AVCOL_PRI_BT709;
    e->sw_nv12->color_trc = AVCOL_TRC_BT709;
    e->sw_nv12->colorspace = AVCOL_SPC_BT709;
    e->sw_nv12->color_range = AVCOL_RANGE_MPEG;

    if (e->backend == OC_BACKEND_CUDA_ZERO_COPY || e->backend == OC_BACKEND_VAAPI_ZERO_COPY || e->backend == OC_BACKEND_VAAPI_CPU) {
        AVFrame *hw = av_frame_alloc();
        if (!hw) return -ENOMEM;
        int r = av_hwframe_get_buffer(e->hw_frames, hw, 0);
        if (r == 0) r = av_hwframe_transfer_data(hw, e->sw_nv12, 0);
        if (r == 0) r = submit_frame(e, hw, pts, force_key, cb, userdata);
        av_frame_free(&hw);
        return r;
    }

    return submit_frame(e, e->sw_nv12, pts, force_key, cb, userdata);
}

/* Re-encode the last frame in VRAM as an IDR keyframe for still screens */
int oc_enc_keyframe_again(OcEncoder *e, int64_t pts, OcPacketCb cb, void *userdata) {
    if (!e || !e->last_frame) return 0;
    AVFrame *f = av_frame_clone(e->last_frame);
    if (!f) return -ENOMEM;
    int r = submit_frame(e, f, pts, 1, cb, userdata);
    av_frame_free(&f);
    return r == 0 ? 1 : r;
}

int oc_enc_poll(OcEncoder *e, OcPacketCb cb, void *userdata) {
    if (!e) return 0;
    return drain_packets(e, cb, userdata);
}

void oc_enc_close(OcEncoder *e) {
    if (!e) return;
    if (e->ctx) {
        avcodec_send_frame(e->ctx, NULL);
        drain_packets(e, NULL, NULL);
        avcodec_free_context(&e->ctx);
    }
    av_frame_free(&e->last_frame);
    av_frame_free(&e->sw_nv12);
    av_packet_free(&e->pkt);
    if (e->sws) sws_freeContext(e->sws);
    if (e->va_graph) avfilter_graph_free(&e->va_graph);
    if (e->cuda_ext_mem && e->cuDestroyExternalMemory && e->hw_device) {
        AVHWDeviceContext *dctx = (AVHWDeviceContext *)e->hw_device->data;
        AVCUDADeviceContext *cctx = (AVCUDADeviceContext *)dctx->hwctx;
        CUcontext popped = NULL;
        if (e->cuCtxPushCurrent(cctx->cuda_ctx) == 0) {
            e->cuDestroyExternalMemory(e->cuda_ext_mem);
            e->cuCtxPopCurrent(&popped);
        }
    }
    av_buffer_unref(&e->hw_frames);
    av_buffer_unref(&e->hw_device);
    av_buffer_unref(&e->drm_device);
    if (e->libcuda) dlclose(e->libcuda);
    free(e);
}

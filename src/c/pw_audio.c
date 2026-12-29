#define _GNU_SOURCE
#include <ctype.h>
#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <libavcodec/avcodec.h>
#include <libavutil/channel_layout.h>
#include <libavutil/opt.h>
#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>

static int64_t mono_ns_now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + (int64_t)ts.tv_nsec;
}

/* ------------------------- AAC-LC 48kHz Stereo Encoder ------------------------- */

typedef void (*OcAacCb)(const uint8_t *data, int size, void *userdata);

typedef struct {
    AVCodecContext *ctx;
    AVFrame *frame;
    AVPacket *pkt;
    int64_t pts;
} OcAac;

OcAac *oc_aac_open(uint32_t bitrate) {
    av_log_set_level(AV_LOG_ERROR);
    const AVCodec *codec = avcodec_find_encoder_by_name("aac");
    if (!codec) codec = avcodec_find_encoder(AV_CODEC_ID_AAC);
    if (!codec) return NULL;

    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    if (!ctx) return NULL;
    ctx->sample_rate = 48000;
    av_channel_layout_default(&ctx->ch_layout, 2);
    ctx->sample_fmt = AV_SAMPLE_FMT_FLTP;
    ctx->bit_rate = bitrate > 0 ? (int64_t)bitrate : 160000;
    ctx->profile = AV_PROFILE_AAC_LOW;
    ctx->flags |= AV_CODEC_FLAG_GLOBAL_HEADER; /* raw AAC frames without ADTS */

    if (avcodec_open2(ctx, codec, NULL) < 0) {
        avcodec_free_context(&ctx);
        return NULL;
    }

    OcAac *a = calloc(1, sizeof(OcAac));
    if (!a) { avcodec_free_context(&ctx); return NULL; }
    a->ctx = ctx;
    a->pkt = av_packet_alloc();
    a->frame = av_frame_alloc();
    a->frame->nb_samples = 1024;
    a->frame->format = AV_SAMPLE_FMT_FLTP;
    a->frame->sample_rate = 48000;
    av_channel_layout_default(&a->frame->ch_layout, 2);
    if (av_frame_get_buffer(a->frame, 0) < 0) {
        av_frame_free(&a->frame);
        av_packet_free(&a->pkt);
        avcodec_free_context(&a->ctx);
        free(a);
        return NULL;
    }
    return a;
}

int oc_aac_encode(OcAac *a, const int16_t *pcm, int samples, OcAacCb cb, void *userdata) {
    if (!a || !pcm || samples != 1024) return -EINVAL;
    av_frame_make_writable(a->frame);
    float *l = (float *)a->frame->data[0];
    float *r = (float *)a->frame->data[1];
    const float inv = 1.0f / 32768.0f;
    for (int i = 0; i < 1024; i++) {
        l[i] = (float)pcm[i * 2] * inv;
        r[i] = (float)pcm[i * 2 + 1] * inv;
    }
    a->frame->pts = a->pts;
    a->pts += 1024;

    int rc = avcodec_send_frame(a->ctx, a->frame);
    if (rc < 0) return rc;
    while (1) {
        rc = avcodec_receive_packet(a->ctx, a->pkt);
        if (rc == AVERROR(EAGAIN) || rc == AVERROR_EOF) return 0;
        if (rc < 0) return rc;
        if (cb && a->pkt->size > 0) cb(a->pkt->data, a->pkt->size, userdata);
        av_packet_unref(a->pkt);
    }
}

void oc_aac_close(OcAac *a) {
    if (!a) return;
    if (a->ctx) {
        avcodec_send_frame(a->ctx, NULL);
        while (avcodec_receive_packet(a->ctx, a->pkt) == 0) {
            av_packet_unref(a->pkt);
        }
        avcodec_free_context(&a->ctx);
    }
    av_frame_free(&a->frame);
    av_packet_free(&a->pkt);
    free(a);
}

/* ------------------------- PipeWire Device Enumeration ------------------------- */

typedef void (*OcDevCb)(const char *id, const char *desc, void *userdata);

typedef struct {
    int want_mic;
    OcDevCb cb;
    void *userdata;
    struct pw_main_loop *loop;
    int sync_seq;
} DevListCtx;

static void on_dev_global(void *data, uint32_t id, uint32_t permissions,
                          const char *type, uint32_t version, const struct spa_dict *props) {
    (void)id; (void)permissions; (void)version;
    DevListCtx *c = (DevListCtx *)data;
    if (!props || strcmp(type, PW_TYPE_INTERFACE_Node) != 0) return;
    const char *media_class = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
    if (!media_class) return;
    bool match = c->want_mic
        ? (strcmp(media_class, "Audio/Source") == 0)
        : (strcmp(media_class, "Audio/Sink") == 0);
    if (!match) return;
    const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    const char *desc = spa_dict_lookup(props, PW_KEY_NODE_DESCRIPTION);
    if (!desc) desc = spa_dict_lookup(props, PW_KEY_NODE_NICK);
    if (!desc) desc = name;
    if (name && desc && c->cb) {
        c->cb(name, desc, c->userdata);
    }
}

static void on_dev_done(void *data, uint32_t id, int seq) {
    (void)id;
    DevListCtx *c = (DevListCtx *)data;
    if (seq == c->sync_seq) {
        pw_main_loop_quit(c->loop);
    }
}

static const struct pw_registry_events dev_reg_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global = on_dev_global,
};

static const struct pw_core_events dev_core_events = {
    PW_VERSION_CORE_EVENTS,
    .done = on_dev_done,
};

void oc_audio_list_devices(int want_mic, OcDevCb cb, void *userdata) {
    static int pw_inited = 0;
    if (!pw_inited) { pw_init(NULL, NULL); pw_inited = 1; }

    struct pw_main_loop *loop = pw_main_loop_new(NULL);
    if (!loop) return;
    struct pw_context *ctx = pw_context_new(pw_main_loop_get_loop(loop), NULL, 0);
    struct pw_core *core = pw_context_connect(ctx, NULL, 0);
    if (!core) {
        pw_context_destroy(ctx);
        pw_main_loop_destroy(loop);
        return;
    }
    struct pw_registry *reg = pw_core_get_registry(core, PW_VERSION_REGISTRY, 0);
    struct spa_hook reg_l = {0}, core_l = {0};
    DevListCtx dl = { want_mic, cb, userdata, loop, 0 };
    pw_registry_add_listener(reg, &reg_l, &dev_reg_events, &dl);
    pw_core_add_listener(core, &core_l, &dev_core_events, &dl);
    dl.sync_seq = pw_core_sync(core, PW_ID_CORE, 0);
    pw_main_loop_run(loop);

    spa_hook_remove(&reg_l);
    spa_hook_remove(&core_l);
    pw_proxy_destroy((struct pw_proxy *)reg);
    pw_core_disconnect(core);
    pw_context_destroy(ctx);
    pw_main_loop_destroy(loop);
}

/* ------------------------- PipeWire Multi-Track Audio Capture ------------------------- */

typedef void (*OcAudioPktCb)(int lane, int64_t ts_ns, const int16_t *pcm, int frames, void *userdata);

static const char *VOICE_APPS[] = {
    "discord", "discordptb", "discordcanary", "vesktop", "equibop",
    "armcord", "webcord", "teamspeak", "ts3client_linux_amd64", "mumble", "guilded",
    NULL
};

static bool is_voice_name(const char *s) {
    if (!s || !s[0]) return false;
    char low[128];
    size_t i = 0;
    for (; s[i] && i + 1 < sizeof(low); i++) low[i] = (char)tolower((unsigned char)s[i]);
    low[i] = '\0';
    for (int k = 0; VOICE_APPS[k]; k++) {
        if (strstr(low, VOICE_APPS[k]) != NULL) return true;
    }
    return false;
}

typedef struct OcAudioCap OcAudioCap;

typedef struct {
    OcAudioCap *owner;
    int lane; /* 0 = desktop, 1 = voice, 2 = mic */
    struct pw_stream *stream;
    struct spa_hook listener;
    bool active;
} AudioLaneStream;

struct OcAudioCap {
    struct pw_thread_loop *loop;
    struct pw_context *ctx;
    struct pw_core *core;
    struct pw_registry *reg;
    struct spa_hook reg_listener;

    AudioLaneStream desktop;
    AudioLaneStream voice;
    AudioLaneStream mic;

    bool want_desktop;
    bool want_mic;
    bool want_voice_sep; /* true when desktop is default device */
    char desktop_dev[256];
    char mic_dev[256];
    uint32_t voice_node_id;
    char voice_target_name[256];

    OcAudioPktCb cb;
    void *userdata;
    pthread_mutex_t lock;
};

static void on_audio_process(void *userdata) {
    AudioLaneStream *ls = (AudioLaneStream *)userdata;
    OcAudioCap *cap = ls->owner;
    struct pw_buffer *b = pw_stream_dequeue_buffer(ls->stream);
    if (!b) return;

    struct spa_buffer *sb = b->buffer;
    if (sb && sb->n_datas > 0 && sb->datas[0].data && sb->datas[0].chunk) {
        uint32_t off = sb->datas[0].chunk->offset;
        uint32_t size = sb->datas[0].chunk->size;
        int frames = (int)(size / 4); /* 2 channels * 2 bytes (S16 stereo) */
        if (frames > 0 && cap->cb) {
            int64_t ts = mono_ns_now() - ((int64_t)frames * 1000000000LL / 48000LL);
            const int16_t *pcm = (const int16_t *)((const uint8_t *)sb->datas[0].data + off);
            cap->cb(ls->lane, ts, pcm, frames, cap->userdata);
        }
    }
    pw_stream_queue_buffer(ls->stream, b);
}

static const struct pw_stream_events audio_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .process = on_audio_process,
};

static int connect_audio_stream(
    OcAudioCap *cap, AudioLaneStream *ls, int lane,
    const char *stream_name, bool capture_sink, const char *target_obj, uint32_t target_id
) {
    ls->owner = cap;
    ls->lane = lane;
    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_APP_NAME, "OpenClip",
        PW_KEY_NODE_LATENCY, "1024/48000",
        NULL);
    if (capture_sink) {
        pw_properties_set(props, PW_KEY_STREAM_CAPTURE_SINK, "true");
    }
    if (target_obj && target_obj[0]) {
        pw_properties_set(props, PW_KEY_TARGET_OBJECT, target_obj);
    }

    ls->stream = pw_stream_new(cap->core, stream_name, props);
    if (!ls->stream) return -1;
    pw_stream_add_listener(ls->stream, &ls->listener, &audio_stream_events, ls);

    uint8_t buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    struct spa_audio_info_raw info = {0};
    info.format = SPA_AUDIO_FORMAT_S16;
    info.rate = 48000;
    info.channels = 2;
    info.position[0] = SPA_AUDIO_CHANNEL_FL;
    info.position[1] = SPA_AUDIO_CHANNEL_FR;
    const struct spa_pod *params[1];
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &info);

    int r = pw_stream_connect(ls->stream, PW_DIRECTION_INPUT, target_id,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS,
        params, 1);
    if (r < 0) {
        pw_stream_destroy(ls->stream);
        ls->stream = NULL;
        return r;
    }
    ls->active = true;
    return 0;
}

static void on_cap_global(void *data, uint32_t id, uint32_t permissions,
                          const char *type, uint32_t version, const struct spa_dict *props) {
    (void)permissions; (void)version;
    OcAudioCap *cap = (OcAudioCap *)data;
    if (!cap->want_voice_sep || !props || strcmp(type, PW_TYPE_INTERFACE_Node) != 0) return;

    const char *mclass = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
    if (!mclass || strcmp(mclass, "Stream/Output/Audio") != 0) return;

    const char *bin = spa_dict_lookup(props, PW_KEY_APP_PROCESS_BINARY);
    const char *app = spa_dict_lookup(props, PW_KEY_APP_NAME);
    const char *node_name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    if (!is_voice_name(bin) && !is_voice_name(app) && !is_voice_name(node_name)) return;

    /* Connect separate Voice capture stream targeting this voice app node */
    if (!cap->voice.active) {
        cap->voice_node_id = id;
        if (node_name) snprintf(cap->voice_target_name, sizeof(cap->voice_target_name), "%s", node_name);
        connect_audio_stream(cap, &cap->voice, 1, "OpenClip Voice", false, NULL, id);
    }
}

static void on_cap_global_remove(void *data, uint32_t id) {
    OcAudioCap *cap = (OcAudioCap *)data;
    if (cap->voice.active && cap->voice_node_id == id) {
        if (cap->voice.stream) {
            pw_stream_destroy(cap->voice.stream);
            cap->voice.stream = NULL;
        }
        cap->voice.active = false;
        cap->voice_node_id = 0;
    }
}

static const struct pw_registry_events cap_reg_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global = on_cap_global,
    .global_remove = on_cap_global_remove,
};

OcAudioCap *oc_audio_open(
    int want_desktop, const char *desktop_dev,
    int want_mic, const char *mic_dev,
    OcAudioPktCb cb, void *userdata
) {
    static int pw_inited = 0;
    if (!pw_inited) { pw_init(NULL, NULL); pw_inited = 1; }

    OcAudioCap *cap = calloc(1, sizeof(OcAudioCap));
    if (!cap) return NULL;
    pthread_mutex_init(&cap->lock, NULL);
    cap->want_desktop = want_desktop != 0;
    cap->want_mic = want_mic != 0;
    cap->want_voice_sep = want_desktop && (!desktop_dev || !desktop_dev[0]);
    if (desktop_dev) snprintf(cap->desktop_dev, sizeof(cap->desktop_dev), "%s", desktop_dev);
    if (mic_dev) snprintf(cap->mic_dev, sizeof(cap->mic_dev), "%s", mic_dev);
    cap->cb = cb;
    cap->userdata = userdata;

    cap->loop = pw_thread_loop_new("openclip-pw-audio", NULL);
    if (!cap->loop) { free(cap); return NULL; }
    pw_thread_loop_lock(cap->loop);
    if (pw_thread_loop_start(cap->loop) < 0) {
        pw_thread_loop_unlock(cap->loop);
        pw_thread_loop_destroy(cap->loop);
        free(cap);
        return NULL;
    }

    cap->ctx = pw_context_new(pw_thread_loop_get_loop(cap->loop), NULL, 0);
    cap->core = pw_context_connect(cap->ctx, NULL, 0);
    if (!cap->core) {
        pw_thread_loop_unlock(cap->loop);
        pw_thread_loop_stop(cap->loop);
        pw_context_destroy(cap->ctx);
        pw_thread_loop_destroy(cap->loop);
        free(cap);
        return NULL;
    }

    if (cap->want_desktop) {
        connect_audio_stream(cap, &cap->desktop, 0, "OpenClip Desktop", true,
            cap->desktop_dev[0] ? cap->desktop_dev : NULL, PW_ID_ANY);
    }
    if (cap->want_mic) {
        connect_audio_stream(cap, &cap->mic, 2, "OpenClip Mic", false,
            cap->mic_dev[0] ? cap->mic_dev : NULL, PW_ID_ANY);
    }
    if (cap->want_voice_sep) {
        cap->reg = pw_core_get_registry(cap->core, PW_VERSION_REGISTRY, 0);
        pw_registry_add_listener(cap->reg, &cap->reg_listener, &cap_reg_events, cap);
    }

    pw_thread_loop_unlock(cap->loop);
    return cap;
}

int oc_audio_has_voice(OcAudioCap *cap) {
    if (!cap) return 0;
    return cap->voice.active ? 1 : 0;
}

void oc_audio_close(OcAudioCap *cap) {
    if (!cap) return;
    if (cap->loop) {
        pw_thread_loop_lock(cap->loop);
        if (cap->reg) {
            spa_hook_remove(&cap->reg_listener);
            pw_proxy_destroy((struct pw_proxy *)cap->reg);
        }
        if (cap->desktop.stream) pw_stream_destroy(cap->desktop.stream);
        if (cap->voice.stream) pw_stream_destroy(cap->voice.stream);
        if (cap->mic.stream) pw_stream_destroy(cap->mic.stream);
        if (cap->core) pw_core_disconnect(cap->core);
        if (cap->ctx) pw_context_destroy(cap->ctx);
        pw_thread_loop_unlock(cap->loop);
        pw_thread_loop_stop(cap->loop);
        pw_thread_loop_destroy(cap->loop);
    }
    pthread_mutex_destroy(&cap->lock);
    free(cap);
}

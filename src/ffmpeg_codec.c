/* Opaque codec ownership boundary. No FFmpeg ABI structs cross into Rust.
 * Each instance is serialized by its Rust owner. Output pointers live until
 * the next call on that instance and are copied before releasing its lock. */
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/log.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <libswscale/swscale.h>
#include <errno.h>
#include <limits.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef __linux__
#include "dmabuf_encode.h"
#include <libavutil/hwcontext_vaapi.h>
#endif

typedef struct {
    AVCodecContext *ctx;
    AVPacket *packet;
    AVFrame *frame, *download, *converted, *dithered;
    /* Borrowed from the frames above until the next receive. */
    const AVFrame *decoded;
    struct SwsContext *sws, *sws_dithered;
    /* input_format: what tp_send_frame takes; upload_format: the encoder's
     * hardware frames' software format (VA-API and QSV take 4:4:4 packed). */
    enum AVPixelFormat hw_format, input_format, upload_format;
    int encoder, hdr, width, height, fps, kbps;
    int live_bitrate; /* encoder applies bitrate changes in place */
    /* Encoders opened for GPU input (NVENC on CUDA frames, VA-API on an
     * explicit render node): the DMA-BUF importer of dmabuf_encode.c. */
    void *import;
    char node[32];
} TpCodec;

typedef struct {
    const uint8_t *data;
    int size, width, height, key;
    int64_t pts;
    /* Output 3: a reference to the decoded hardware frame (no download). The
     * caller owns it and releases it with tp_gpu_frame_free. */
    AVFrame *gpu;
} TpOutput;

void tp_gpu_frame_free(AVFrame *frame) { av_frame_free(&frame); }

/* AV_PIX_FMT_VIDEOTOOLBOX stores a CVPixelBufferRef in data[3]. The
 * owning frame is kept alive through Metal command completion. Never
 * hand an unrecognized colour space or siting to the BT.709 shader. */
#ifdef __APPLE__
void *tp_videotoolbox_image(const AVFrame *frame, int *width, int *height, int *cosited) {
    if (!frame || frame->format != AV_PIX_FMT_VIDEOTOOLBOX ||
        frame->color_range != AVCOL_RANGE_MPEG || frame->colorspace != AVCOL_SPC_BT709 ||
        frame->color_primaries != AVCOL_PRI_BT709 || frame->color_trc != AVCOL_TRC_BT709 ||
        (frame->chroma_location != AVCHROMA_LOC_LEFT && frame->chroma_location != AVCHROMA_LOC_CENTER))
        return NULL;
    *width = frame->width;
    *height = frame->height;
    *cosited = frame->chroma_location == AVCHROMA_LOC_LEFT;
    return frame->data[3];
}
#endif

void tp_codec_free(TpCodec *codec) {
    if (!codec) return;
#ifdef __linux__
    tp_import_free(codec->import); /* before the frames context it converts into */
#endif
    /* SVT-AV1 wants an end of stream before it is closed. Low delay: there is
     * nothing left to drain. */
    if (codec->encoder && codec->ctx && codec->ctx->codec && !strcmp(codec->ctx->codec->name, "libsvtav1")
        && avcodec_is_open(codec->ctx) && avcodec_send_frame(codec->ctx, NULL) >= 0)
        while (avcodec_receive_packet(codec->ctx, codec->packet) >= 0) av_packet_unref(codec->packet);
    avcodec_free_context(&codec->ctx);
    av_packet_free(&codec->packet);
    av_frame_free(&codec->frame);
    av_frame_free(&codec->download);
    av_frame_free(&codec->converted);
    av_frame_free(&codec->dithered);
    sws_freeContext(codec->sws);
    sws_freeContext(codec->sws_dithered);
    free(codec);
}

static enum AVPixelFormat choose_hw(AVCodecContext *ctx, const enum AVPixelFormat *formats) {
    TpCodec *codec = ctx->opaque;
    for (; *formats != AV_PIX_FMT_NONE; ++formats)
        if (*formats == codec->hw_format) return *formats;
    return AV_PIX_FMT_NONE; /* Never claim hardware while silently decoding on CPU. */
}

/* Periodic intra refresh (parsec-comparison G7): instead of periodic IDRs, a
 * column of intra blocks sweeps the picture every `refresh` frames, so a lost
 * or skipped frame heals within that many frames without an IDR burst.
 * Requested keyframes stay IDRs (forced-idr), for decoder starts. Returns 1
 * when this encoder refreshes (libx264, h264_nvenc), 0 otherwise. H.264 only:
 * FFmpeg's H.265 decoder drops every picture after a missing reference. */
static int intra_refresh_options(AVCodecContext *ctx, const char *name, int refresh, AVDictionary **opts) {
    if (refresh <= 0) return 0;
    if (!strcmp(name, "libx264") || !strcmp(name, "h264_nvenc")) {
        av_dict_set(opts, "intra-refresh", "1", 0);
    } else {
        return 0;
    }
    ctx->gop_size = refresh; /* the refresh period; no periodic IDRs */
    return 1;
}

static int dimensions(int width, int height) {
    return width >= 2 && height >= 2 && width <= 7680 && height <= 8192
        && !(width & 1) && !(height & 1) && (int64_t)width * height <= 33554432;
}

static int color_frame(AVFrame *frame, int hdr) {
    frame->color_range = AVCOL_RANGE_MPEG;
    frame->color_primaries = hdr ? AVCOL_PRI_BT2020 : AVCOL_PRI_BT709;
    frame->color_trc = hdr ? AVCOL_TRC_SMPTE2084 : AVCOL_TRC_BT709;
    frame->colorspace = hdr ? AVCOL_SPC_BT2020_NCL : AVCOL_SPC_BT709;
    return 0;
}

/* Encoder speed/quality preset (parsec-comparison G10). 0 keeps the
 * low-latency settings chosen per encoder family in tp_codec_open; 1 and 2
 * trade encode time for quality. None of them adds frame delay: B-frames,
 * look-ahead and NVENC's output delay stay off. Kept apart from the rate
 * control options so both can change independently. */
static void apply_preset(AVDictionary **opts, AVCodecContext *ctx, const char *name, int preset) {
    if (preset <= 0) return;
    int quality = preset >= 2;
    if (strstr(name, "nvenc")) {
        /* p1/ull -> p4/ull -> p6/hq. H.264 adds quarter-resolution two-pass
         * (same frame, no look-ahead): +3.5 dB on desktop text. HEVC does
         * not: with it the RTX 3080 undershot to 3 Mbps at -14 dB. */
        av_dict_set(opts, "preset", quality ? "p6" : "p4", 0);
        av_dict_set(opts, "tune", quality ? "hq" : "ull", 0);
        if (quality && strstr(name, "h264")) av_dict_set(opts, "multipass", "qres", 0);
    } else if (strstr(name, "vaapi")) {
        /* Driver quality level (iHD: 1 best .. 7 fastest); unset by default. */
        ctx->compression_level = quality ? 1 : 4;
    } else if (strstr(name, "qsv")) {
        av_dict_set(opts, "preset", quality ? "slower" : "medium", 0);
    } else if (strstr(name, "libx")) {
        av_dict_set(opts, "preset", quality ? "veryfast" : "superfast", 0);
    }
}

/* SVT-AV1 presets run 0 (slowest) to 13 (fastest), but its low-delay mode
 * maps everything above 10 to 10 (SVT-AV1 3.1); see docs/ffmpeg.md for the
 * measured encode times. */
static void svtav1_preset(AVDictionary **opts, int preset) {
    av_dict_set(opts, "preset", preset >= 2 ? "8" : preset == 1 ? "9" : "10", 0);
}

/* The decoder for `codec` (0 H.264, 1 H.265, 2 AV1) and device type `name`.
 * AV1: dav1d in software; FFmpeg's own AV1 decoder only decodes through a
 * hardware device (NVDEC, VA-API, VideoToolbox). */
static const AVCodec *find_decoder(int codec, const char *name) {
    if (!strcmp(name, "qsv"))
        return avcodec_find_decoder_by_name(codec == 2 ? "av1_qsv" : codec ? "hevc_qsv" : "h264_qsv");
    if (codec == 2)
        return avcodec_find_decoder_by_name(strcmp(name, "software") ? "av1" : "libdav1d");
    return avcodec_find_decoder(codec ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264);
}

/* 1 when an encoder (or a decoder, for `encoder` 0) called `name` is built
 * into this FFmpeg. */
int tp_codec_available(int encoder, const char *name) {
    return (encoder ? avcodec_find_encoder_by_name(name) : avcodec_find_decoder_by_name(name)) != NULL;
}

/* name: an encoder name, or decoder device type ("software", "cuda",
 * "vaapi", "qsv", "videotoolbox", optionally "type@device").
 * codec: 0 H.264, 1 H.265, 2 AV1. chroma444 (encoders, H.264/H.265 SDR): take
 * and encode full-resolution chroma (YUV444P input); decoders need no flag.
 * ten_bit (encoders, H.265/AV1 SDR): take P010 and encode Main 10 with
 * BT.709 tags, as HDR does with BT.2020/PQ.
 * output: 0 RGB24,
 * 1 NV12, 2 P010, 3 GPU frame reference (CUDA, VA-API or VideoToolbox).
 * gpu_input (NVENC, VA-API encoders): also accept DMA-BUF frames
 * (tp_send_dmabuf); NVENC then takes CUDA frames. VA-API encoders use
 * "codec_vaapi@/dev/dri/renderDN" to import on the chosen render node.
 * preset (encoders): 0 lowest latency (the historical settings), 1 balanced,
 * 2 quality; see apply_preset.
 * refresh: intra-refresh period in frames (0: off; see intra_refresh_options). */
static TpCodec *open_codec(int encoder, const char *name, int codec_id, int hdr, int chroma444, int ten_bit,
                       int width, int height, int fps, int kbps, int output, int gop,
                       int gpu_input, int preset, int refresh, const char *va_node, int try_vdenc, int *error) {
#ifndef __linux__
    (void)try_vdenc;
#endif
    int vdenc = 0;
    int result = AVERROR(ENOMEM);
    AVDictionary *opts = NULL;
    int hevc = codec_id == 1, av1 = codec_id == 2;
    int depth10 = hdr || ten_bit;
    const AVCodec *implementation = encoder ? avcodec_find_encoder_by_name(name) : find_decoder(codec_id, name);
    TpCodec *codec = calloc(1, sizeof(*codec));
    if (!codec) { *error = result; return NULL; }
    if (codec_id < 0 || codec_id > 2) { result = AVERROR(EINVAL); goto fail; }
    if (!implementation) { result = encoder ? AVERROR_ENCODER_NOT_FOUND : AVERROR_DECODER_NOT_FOUND; goto fail; }
    if ((hdr && !hevc) || (chroma444 && (hdr || av1)) || (ten_bit && (hdr || chroma444 || codec_id == 0))
        || (encoder && (!dimensions(width, height) || fps < 1 || fps > 240 || kbps < 1 || kbps > 100000))) {
        result = AVERROR(EINVAL); goto fail;
    }
    codec->ctx = avcodec_alloc_context3(implementation);
    codec->packet = av_packet_alloc();
    codec->frame = av_frame_alloc();
    codec->download = av_frame_alloc();
    codec->converted = av_frame_alloc();
    codec->dithered = av_frame_alloc();
    if (!codec->ctx || !codec->packet || !codec->frame || !codec->download || !codec->converted
        || !codec->dithered) goto fail;
    codec->encoder = encoder; codec->hdr = hdr;
    codec->width = width; codec->height = height; codec->fps = fps; codec->kbps = kbps;
    codec->live_bitrate = encoder && (strstr(name, "nvenc") || !strcmp(name, "libx264"));
    codec->hw_format = AV_PIX_FMT_NONE;
    codec->ctx->opaque = codec;
    codec->ctx->thread_count = 4; /* slice threads: encoder emits 4 slices the decoder can parallelise */
    codec->ctx->max_pixels = 33554432;
    codec->ctx->log_level_offset = 8; /* keep warnings/errors, suppress codec info dumps */
    codec->ctx->thread_type = FF_THREAD_SLICE;
    codec->ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    codec->ctx->pkt_timebase = (AVRational){1, 1000000000};
    if (encoder) {
        AVCodecContext *ctx = codec->ctx;
        ctx->width = width; ctx->height = height;
        ctx->time_base = (AVRational){1, fps};
        ctx->framerate = (AVRational){fps, 1};
        ctx->bit_rate = (int64_t)kbps * 1000;
        ctx->rc_max_rate = ctx->bit_rate;
        ctx->rc_buffer_size = kbps * 1000 / fps * 2;
        /* gop 0 keeps the historical fps/4 interval; session encoders pass a long
         * interval and force IDRs themselves (periodic or client-requested). */
        ctx->gop_size = gop > 0 ? gop : (fps / 4 > 0 ? fps / 4 : 1);
        ctx->max_b_frames = 0;
        /* Four slices let the client decode each frame in parallel. libx264
         * slices via slice threads; NVENC, VAAPI and QSV read ctx->slices. */
        ctx->slices = 4;
        ctx->flags |= AV_CODEC_FLAG_CLOSED_GOP;
        ctx->color_range = AVCOL_RANGE_MPEG;
        ctx->color_primaries = hdr ? AVCOL_PRI_BT2020 : AVCOL_PRI_BT709;
        ctx->color_trc = hdr ? AVCOL_TRC_SMPTE2084 : AVCOL_TRC_BT709;
        ctx->colorspace = hdr ? AVCOL_SPC_BT2020_NCL : AVCOL_SPC_BT709;
        codec->input_format = depth10 ? AV_PIX_FMT_P010LE : chroma444 ? AV_PIX_FMT_YUV444P : AV_PIX_FMT_NV12;
        codec->upload_format = codec->input_format;
        ctx->pix_fmt = codec->input_format;
        if (!strcmp(name, "libsvtav1")) {
            /* SVT-AV1 in its low-delay prediction structure (no B-frames or
             * look-ahead), CBR, scene-change detection off; the preset is
             * set in apply_preset. FFmpeg maps gop_size and closed GOPs to
             * its key-frame interval and refresh type. */
            ctx->pix_fmt = depth10 ? AV_PIX_FMT_YUV420P10LE : AV_PIX_FMT_YUV420P;
            ctx->thread_count = 0; /* every core: 1080p took 25% less time than with 4 */
            av_dict_set(&opts, "svtav1-params",
                "pred-struct=1:rc=2:lookahead=0:scd=0:enable-overlays=0:tile-columns=1:fast-decode=1", 0);
        } else if (strstr(name, "libx")) {
            ctx->pix_fmt = depth10 ? AV_PIX_FMT_YUV420P10LE : chroma444 ? AV_PIX_FMT_YUV444P : AV_PIX_FMT_YUV420P;
            av_dict_set(&opts, "preset", "ultrafast", 0);
            av_dict_set(&opts, "tune", "zerolatency", 0);
            av_dict_set(&opts, hevc ? "x265-params" : "x264-params",
                hevc ? "repeat-headers=1:annexb=1:open-gop=0:bframes=0:rc-lookahead=0:pools=1:frame-threads=1:log-level=error"
                     : "repeat-headers=1:annexb=1:bframes=0:rc-lookahead=0:scenecut=0", 0);
            av_dict_set(&opts, "forced-idr", "1", 0); /* requested keyframes are IDR */
        } else if (strstr(name, "nvenc")) {
            av_dict_set(&opts, "preset", "p1", 0);
            av_dict_set(&opts, "tune", "ull", 0);
            av_dict_set(&opts, "zerolatency", "1", 0);
            av_dict_set(&opts, "delay", "0", 0);
            av_dict_set(&opts, "rc", "cbr", 0);
            av_dict_set(&opts, "rc-lookahead", "0", 0);
            av_dict_set(&opts, "forced-idr", "1", 0);
            if (gpu_input && !hdr) {
                /* 4:4:4 and 10-bit SDR too: the DMA-BUF shader then writes
                 * three planes, or 16-bit ones. */
                /* CUDA frames: imported DMA-BUFs are converted straight into
                 * them; CPU frames are uploaded by tp_send_frame. */
                result = av_hwdevice_ctx_create(&ctx->hw_device_ctx, AV_HWDEVICE_TYPE_CUDA, NULL, NULL, 0);
                if (result < 0) goto fail;
                codec->hw_format = AV_PIX_FMT_CUDA;
                ctx->pix_fmt = AV_PIX_FMT_CUDA;
                ctx->hw_frames_ctx = av_hwframe_ctx_alloc(ctx->hw_device_ctx);
                if (!ctx->hw_frames_ctx) { result = AVERROR(ENOMEM); goto fail; }
                AVHWFramesContext *frames = (void *)ctx->hw_frames_ctx->data;
                frames->format = AV_PIX_FMT_CUDA;
                frames->sw_format = codec->input_format;
                frames->width = width; frames->height = height;
                result = av_hwframe_ctx_init(ctx->hw_frames_ctx);
                if (result < 0) goto fail;
            }
        } else if (strstr(name, "vaapi") || strstr(name, "qsv")) {
            enum AVHWDeviceType type = strstr(name, "vaapi") ? AV_HWDEVICE_TYPE_VAAPI : AV_HWDEVICE_TYPE_QSV;
            if (type == AV_HWDEVICE_TYPE_VAAPI && va_node) {
                /* Query DMA-BUF modifiers on the exact device that encodes. */
                if (!*va_node || strlen(va_node) >= sizeof codec->node) { result = AVERROR(EINVAL); goto fail; }
                strcpy(codec->node, va_node);
            } else if (type == AV_HWDEVICE_TYPE_VAAPI && gpu_input) {
                result = AVERROR(ENODEV);
                goto fail;
            }
            result = av_hwdevice_ctx_create(&ctx->hw_device_ctx, type, va_node, NULL, 0);
            if (result < 0) goto fail;
            codec->hw_format = type == AV_HWDEVICE_TYPE_VAAPI ? AV_PIX_FMT_VAAPI : AV_PIX_FMT_QSV;
            ctx->pix_fmt = codec->hw_format;
            ctx->hw_frames_ctx = av_hwframe_ctx_alloc(ctx->hw_device_ctx);
            if (!ctx->hw_frames_ctx) { result = AVERROR(ENOMEM); goto fail; }
            AVHWFramesContext *frames = (void *)ctx->hw_frames_ctx->data;
            frames->format = codec->hw_format;
            /* 4:4:4 surfaces are packed (Intel Ice Lake and later). */
            if (chroma444) codec->upload_format = AV_PIX_FMT_VUYX;
            frames->sw_format = codec->upload_format;
            frames->width = width; frames->height = height; frames->initial_pool_size = 12;
            result = av_hwframe_ctx_init(ctx->hw_frames_ctx);
            if (result < 0) goto fail;
            if (type == AV_HWDEVICE_TYPE_VAAPI) {
                av_dict_set(&opts, "rc_mode", "CBR", 0);
#ifdef __linux__
                AVHWDeviceContext *device = (void *)ctx->hw_device_ctx->data;
                AVVAAPIDeviceContext *va = device->hwctx;
                const char *vendor = vaQueryVendorString(va->display);
                /* Intel's fixed-function VDEnc avoids the legacy encoder's
                 * render work. Keep the requested slice count and CBR limits. */
                if (try_vdenc && !av1 && !chroma444 && !depth10 && vendor && strstr(vendor, "Intel iHD")) {
                    vdenc = 1;
                    av_dict_set(&opts, "low_power", "1", 0);
                    if (!preset) ctx->compression_level = 7;
                }
                /* Respect each AMD VCN generation's reported slice limit.
                 * Preserve the requested count if the driver gives no limit. */
                if (!av1 && !chroma444 && vendor && (strstr(vendor, "AMD") || strstr(vendor, "radeonsi"))) {
                    VAProfile profile = hevc ? (depth10 ? VAProfileHEVCMain10 : VAProfileHEVCMain)
                                             : VAProfileH264High;
                    VAConfigAttrib limit = {.type = VAConfigAttribEncMaxSlices};
                    if (vaGetConfigAttributes(va->display, profile, VAEntrypointEncSlice, &limit, 1)
                            == VA_STATUS_SUCCESS && limit.value > 0 && limit.value < (unsigned)ctx->slices)
                        ctx->slices = (int)limit.value;
                }
#endif
            }
            av_dict_set(&opts, "async_depth", "1", 0);
            if (type == AV_HWDEVICE_TYPE_QSV) {
                av_dict_set(&opts, "look_ahead", "0", 0);
                av_dict_set(&opts, "preset", "veryfast", 0);
                av_dict_set(&opts, "forced_idr", "1", 0);
            }
        }
    } else if (strcmp(name, "software")) {
        /* "type@device" opens a specific device, e.g. "vaapi@/dev/dri/renderD128"
         * to decode on the GPU that presents the frames. */
        char type_name[32];
        const char *device = strchr(name, '@');
        size_t type_length = device ? (size_t)(device - name) : strlen(name);
        if (type_length >= sizeof type_name || (device && !device[1])) { result = AVERROR(EINVAL); goto fail; }
        memcpy(type_name, name, type_length);
        type_name[type_length] = '\0';
        if (device) device++;
        enum AVHWDeviceType type = av_hwdevice_find_type_by_name(type_name);
        if (type == AV_HWDEVICE_TYPE_NONE) { result = AVERROR(ENOSYS); goto fail; }
        for (int index = 0;; ++index) {
            const AVCodecHWConfig *config = avcodec_get_hw_config(implementation, index);
            if (!config) { result = AVERROR(ENOSYS); goto fail; }
            if (config->device_type == type && (config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX)) {
                codec->hw_format = config->pix_fmt; break;
            }
        }
        result = av_hwdevice_ctx_create(&codec->ctx->hw_device_ctx, type, device, NULL, 0);
        if (result < 0) goto fail;
        codec->ctx->get_format = choose_hw;
        /* Without this QSV buffers three frames, so the low-delay probe
         * finishes before the first frame is returned. */
        if (type == AV_HWDEVICE_TYPE_QSV)
            av_dict_set(&opts, "async_depth", "1", 0);
        /* GPU presentation holds the newest frame until it is drawn. */
        if (output == 3) codec->ctx->extra_hw_frames = 3;
    }
    if (encoder && !strcmp(name, "libsvtav1")) svtav1_preset(&opts, preset);
    else if (encoder) apply_preset(&opts, codec->ctx, name, preset);
    if (encoder) intra_refresh_options(codec->ctx, name, refresh, &opts);
    result = avcodec_open2(codec->ctx, implementation, &opts);
    av_dict_free(&opts);
    if (result < 0 && vdenc) {
        /* Older GPUs and systems without HuC firmware can lack VDEnc CBR.
         * Retry once with a fresh context and the regular VA-API entrypoint. */
        tp_codec_free(codec);
        return open_codec(encoder, name, codec_id, hdr, chroma444, ten_bit, width, height,
                          fps, kbps, output, gop, gpu_input, preset, refresh, va_node, 0, error);
    }
    if (result < 0) goto fail;
    *error = 0;
    return codec;
fail:
    av_dict_free(&opts);
    tp_codec_free(codec);
    *error = result;
    return NULL;
}

TpCodec *tp_codec_open(int encoder, const char *name, int codec_id, int hdr, int chroma444, int ten_bit,
                       int width, int height, int fps, int kbps, int output, int gop,
                       int gpu_input, int preset, int refresh, int *error) {
    const char *va_node = encoder ? strchr(name, '@') : NULL;
    char base[32];
    if (va_node) {
        size_t length = (size_t)(va_node - name);
        if (length >= sizeof base || length < 6 || memcmp(va_node - 6, "_vaapi", 6)) {
            *error = AVERROR(EINVAL);
            return NULL;
        }
        memcpy(base, name, length);
        base[length] = '\0';
        name = base;
        va_node++;
    }
    return open_codec(encoder, name, codec_id, hdr, chroma444, ten_bit, width, height,
                      fps, kbps, output, gop, gpu_input, preset, refresh, va_node, 1, error);
}

int tp_send_packet(TpCodec *codec, const uint8_t *data, int size, int64_t pts) {
    if (!codec || codec->encoder || size <= 0 || size > 16777216) return AVERROR(EINVAL);
    av_packet_unref(codec->packet);
    int result = av_new_packet(codec->packet, size); /* includes mandatory zero padding */
    if (result < 0) return result;
    memcpy(codec->packet->data, data, size);
    codec->packet->pts = pts;
    codec->packet->dts = pts;
    return avcodec_send_packet(codec->ctx, codec->packet);
}

int tp_send_frame(TpCodec *codec, const uint8_t *data, int size, int64_t pts, int force_key) {
    if (!codec || !codec->encoder) return AVERROR(EINVAL);
    int required = av_image_get_buffer_size(codec->input_format, codec->width, codec->height, 1);
    if (required < 0 || required != size) return AVERROR(EINVAL);
    av_frame_unref(codec->frame);
    AVFrame *frame = codec->frame;
    frame->format = codec->hw_format != AV_PIX_FMT_NONE ? codec->upload_format : codec->ctx->pix_fmt;
    frame->width = codec->width; frame->height = codec->height;
    int result = av_frame_get_buffer(frame, 32);
    if (result < 0) return result;
    uint8_t *planes[4]; int strides[4];
    result = av_image_fill_arrays(planes, strides, data, codec->input_format, codec->width, codec->height, 1);
    if (result < 0) return result;
    codec->sws = sws_getCachedContext(codec->sws, codec->width, codec->height, codec->input_format,
        codec->width, codec->height, frame->format, SWS_POINT, NULL, NULL, NULL);
    if (!codec->sws) return AVERROR(ENOMEM);
    result = sws_scale(codec->sws, (const uint8_t *const *)planes, strides, 0, codec->height, frame->data, frame->linesize);
    if (result != codec->height) return AVERROR(EINVAL);
    frame->pts = pts;
    /* Copied to the hardware frame by av_frame_copy_props below. With forced
     * IDR configured, an I picture starts a new closed GOP on every encoder. */
    frame->pict_type = force_key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    color_frame(frame, codec->hdr);
    if (codec->hw_format != AV_PIX_FMT_NONE) {
        av_frame_unref(codec->download);
        result = av_hwframe_get_buffer(codec->ctx->hw_frames_ctx, codec->download, 0);
        if (result < 0) return result;
        result = av_hwframe_transfer_data(codec->download, frame, 0);
        if (result < 0) return result;
        result = av_frame_copy_props(codec->download, frame);
        if (result < 0) return result;
        frame = codec->download;
    }
    return avcodec_send_frame(codec->ctx, frame);
}

#ifdef __linux__
static int dmabuf_ready(TpCodec *codec) {
    if (!codec || !codec->encoder || !codec->ctx->hw_frames_ctx) return 0;
    enum AVHWDeviceType type = ((AVHWFramesContext *)codec->ctx->hw_frames_ctx->data)->device_ctx->type;
    return type == AV_HWDEVICE_TYPE_CUDA || (type == AV_HWDEVICE_TYPE_VAAPI && codec->node[0]);
}

/* DRM format modifiers of `fourcc` that tp_send_dmabuf can import; 0 when
 * this encoder was not opened for GPU input or its GPU cannot import. */
int tp_codec_dmabuf_modifiers(TpCodec *codec, uint32_t fourcc, uint64_t *modifiers, int capacity) {
    if (!dmabuf_ready(codec)) return 0;
    return tp_import_modifiers((TpImport **)&codec->import, codec->ctx->hw_frames_ctx, codec->node,
        fourcc, modifiers, capacity);
}

/* Encode a captured DMA-BUF: converted on the GPU into the encoder's own
 * frames, never mapped. The buffer may be reused once this returns. */
int tp_send_dmabuf(TpCodec *codec, const TpDmabuf *source, int64_t pts, int force_key) {
    if (!dmabuf_ready(codec)) return AVERROR(ENOSYS);
    AVFrame *frame = codec->download;
    int result = tp_import_convert((TpImport **)&codec->import, codec->ctx->hw_frames_ctx, codec->node,
        source, frame);
    if (result < 0) return result;
    frame->pts = pts;
    frame->pict_type = force_key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    color_frame(frame, codec->hdr);
    return avcodec_send_frame(codec->ctx, frame);
}
#endif

int tp_receive_packet(TpCodec *codec, TpOutput *output) {
    av_packet_unref(codec->packet);
    int result = avcodec_receive_packet(codec->ctx, codec->packet);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) return 0;
    if (result < 0) return result;
    *output = (TpOutput){.data = codec->packet->data, .size = codec->packet->size,
        .key = !!(codec->packet->flags & AV_PKT_FLAG_KEY), .pts = codec->packet->pts};
    return 1;
}

/* P010 to NV12 with a 2x2 ordered dither: the two bits an 8-bit output
 * drops become a fine pattern instead of contours (swscale truncates). */
static void dither_p010(const AVFrame *p010, AVFrame *nv12) {
    static const uint16_t bayer[2][2] = {{0, 2}, {3, 1}};
    for (int plane = 0; plane < 2; plane++) {
        int rows = plane ? p010->height / 2 : p010->height;
        for (int y = 0; y < rows; y++) {
            const uint16_t *in = (const uint16_t *)(p010->data[plane] + (ptrdiff_t)y * p010->linesize[plane]);
            uint8_t *out = nv12->data[plane] + (ptrdiff_t)y * nv12->linesize[plane];
            for (int x = 0; x < p010->width; x++) {
                /* Chroma pairs share their pixel column's threshold. */
                unsigned value = ((unsigned)(in[x] >> 6) + bayer[y & 1][(plane ? x >> 1 : x) & 1]) >> 2;
                out[x] = value > 255 ? 255 : (uint8_t)value;
            }
        }
    }
}

/* Copy directly from FFmpeg's (possibly padded) planes into Rust's final
 * packed buffer. No temporary AVPacket or intermediate full-frame copy. */
int tp_copy_frame(const TpCodec *codec, uint8_t *data, int size) {
    const AVFrame *frame = codec->decoded;
    if (!frame || !data || size <= 0) return AVERROR(EINVAL);
    return av_image_copy_to_buffer(data, size, (const uint8_t *const *)frame->data,
        frame->linesize, frame->format, frame->width, frame->height, 1);
}

static int cpu_output(TpCodec *codec, TpOutput *output, const AVFrame *frame, int64_t pts) {
    int size = av_image_get_buffer_size(frame->format, frame->width, frame->height, 1);
    if (size < 0) return size;
    codec->decoded = frame;
    *output = (TpOutput){.size = size, .width = frame->width, .height = frame->height, .pts = pts};
    return 1;
}

/* Presentation may switch from GPU interop to CPU upload while keeping
 * the same compressed stream, hardware decoder and reference frames. */
int tp_receive_frame(TpCodec *codec, TpOutput *output, int output_format) {
    codec->decoded = NULL;
    av_frame_unref(codec->frame);
    int result = avcodec_receive_frame(codec->ctx, codec->frame);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) return 0;
    if (result < 0) return result;
    AVFrame *frame = codec->frame;
    if (!dimensions(frame->width, frame->height)) return AVERROR(EINVAL);
    int64_t pts = frame->pts;
    if (output_format == 3) {
        if (frame->format != AV_PIX_FMT_CUDA && frame->format != AV_PIX_FMT_VAAPI &&
            frame->format != AV_PIX_FMT_VIDEOTOOLBOX && frame->format != AV_PIX_FMT_D3D11)
            return AVERROR(EINVAL);
        AVFrame *reference = av_frame_clone(frame);
        if (!reference) return AVERROR(ENOMEM);
        *output = (TpOutput){.width = frame->width, .height = frame->height, .pts = pts, .gpu = reference};
        return 1;
    }
    if (codec->hw_format != AV_PIX_FMT_NONE) {
        if (frame->format != codec->hw_format) return AVERROR(EINVAL);
        av_frame_unref(codec->download);
        result = av_hwframe_transfer_data(codec->download, frame, 0);
        if (result < 0) return result;
        result = av_frame_copy_props(codec->download, frame);
        if (result < 0) return result;
        frame = codec->download;
    }
    const AVPixFmtDescriptor *description = av_pix_fmt_desc_get(frame->format);
    if (!description) return AVERROR(EINVAL);
    if (codec->hdr && (description->comp[0].depth < 10 || frame->color_primaries != AVCOL_PRI_BT2020
        || frame->color_trc != AVCOL_TRC_SMPTE2084 || frame->colorspace != AVCOL_SPC_BT2020_NCL)) return AVERROR(EINVAL);
    enum AVPixelFormat target = output_format == 2 ? AV_PIX_FMT_P010LE
        : output_format == 1 ? AV_PIX_FMT_NV12 : AV_PIX_FMT_RGB24;
    /* Hardware downloads are commonly already in the requested format. */
    if (frame->format == target && frame->color_range != AVCOL_RANGE_JPEG &&
        frame->colorspace == (codec->hdr ? AVCOL_SPC_BT2020_NCL : AVCOL_SPC_BT709))
        return cpu_output(codec, output, frame, pts);
    /* 10-bit SDR shown at 8 bits: through P010 and an ordered dither. */
    int dither = !codec->hdr && description->comp[0].depth > 8 && target != AV_PIX_FMT_P010LE;
    enum AVPixelFormat final_target = target;
    if (dither) target = AV_PIX_FMT_P010LE;
    av_frame_unref(codec->converted);
    codec->converted->format = target;
    codec->converted->width = frame->width; codec->converted->height = frame->height;
    result = av_frame_get_buffer(codec->converted, 1);
    if (result < 0) return result;
    codec->sws = sws_getCachedContext(codec->sws, frame->width, frame->height, frame->format,
        frame->width, frame->height, target, SWS_POINT, NULL, NULL, NULL);
    if (!codec->sws) return AVERROR(ENOMEM);
    int matrix = frame->colorspace == AVCOL_SPC_BT2020_NCL ? SWS_CS_BT2020
        : frame->colorspace == AVCOL_SPC_BT470BG || frame->colorspace == AVCOL_SPC_SMPTE170M ? SWS_CS_ITU601 : SWS_CS_ITU709;
    sws_setColorspaceDetails(codec->sws, sws_getCoefficients(matrix), frame->color_range == AVCOL_RANGE_JPEG,
        sws_getCoefficients(codec->hdr ? SWS_CS_BT2020 : SWS_CS_ITU709), target == AV_PIX_FMT_RGB24, 0, 1 << 16, 1 << 16);
    result = sws_scale(codec->sws, (const uint8_t *const *)frame->data, frame->linesize,
        0, frame->height, codec->converted->data, codec->converted->linesize);
    if (result != frame->height) return AVERROR(EINVAL);
    AVFrame *done = codec->converted;
    if (dither) {
        av_frame_unref(codec->dithered);
        codec->dithered->format = AV_PIX_FMT_NV12;
        codec->dithered->width = frame->width; codec->dithered->height = frame->height;
        result = av_frame_get_buffer(codec->dithered, 1);
        if (result < 0) return result;
        dither_p010(codec->converted, codec->dithered);
        done = codec->dithered;
        if (final_target == AV_PIX_FMT_RGB24) {
            av_frame_unref(codec->converted);
            codec->converted->format = AV_PIX_FMT_RGB24;
            codec->converted->width = frame->width; codec->converted->height = frame->height;
            result = av_frame_get_buffer(codec->converted, 1);
            if (result < 0) return result;
            codec->sws_dithered = sws_getCachedContext(codec->sws_dithered, frame->width, frame->height,
                AV_PIX_FMT_NV12, frame->width, frame->height, AV_PIX_FMT_RGB24, SWS_POINT, NULL, NULL, NULL);
            if (!codec->sws_dithered) return AVERROR(ENOMEM);
            sws_setColorspaceDetails(codec->sws_dithered, sws_getCoefficients(SWS_CS_ITU709), 0,
                sws_getCoefficients(SWS_CS_ITU709), 1, 0, 1 << 16, 1 << 16);
            result = sws_scale(codec->sws_dithered, (const uint8_t *const *)done->data, done->linesize,
                0, frame->height, codec->converted->data, codec->converted->linesize);
            if (result != frame->height) return AVERROR(EINVAL);
            done = codec->converted;
        }
    }
    return cpu_output(codec, output, done, pts);
}

void tp_codec_flush(TpCodec *codec) { avcodec_flush_buffers(codec->ctx); }

/* NVENC (nvEncReconfigureEncoder) and libx264 (x264_encoder_reconfig) pick up
 * bit_rate / rc_max_rate / rc_buffer_size changes at the next frame, without a
 * new hardware session or forced IDR. Other encoders report ENOSYS so the
 * caller reopens them instead. */
int tp_codec_set_bitrate(TpCodec *codec, int kbps) {
    if (!codec || !codec->encoder || kbps <= 0) return AVERROR(EINVAL);
    if (!codec->live_bitrate) return AVERROR(ENOSYS);
    codec->ctx->bit_rate = (int64_t)kbps * 1000;
    codec->ctx->rc_max_rate = codec->ctx->bit_rate;
    codec->ctx->rc_buffer_size = kbps * 1000 / codec->fps * 2;
    codec->kbps = kbps;
    return 0;
}
void tp_codec_error(int error, char *buffer, int length) { av_strerror(error, buffer, length); }

/* Route av_log through `sink` one whole line at a time, so Rust decides how
 * loudly each message is logged (expected probe failures at debug, the rest
 * as warnings or errors) instead of FFmpeg printing to stderr. Pieces of a
 * line arrive in separate calls on the same thread; they are joined per
 * thread and keep the most severe level seen. */
typedef void (*TpLogSink)(int level, const char *line);
static TpLogSink log_sink;
static _Thread_local char log_line[1024];
static _Thread_local size_t log_used;
static _Thread_local int log_prefix = 1, log_level = INT_MAX;

static void log_callback(void *avcl, int level, const char *fmt, va_list vl) {
    char piece[sizeof log_line];
    size_t length, room;
    if (level > av_log_get_level() || !log_sink) return;
    if (av_log_format_line2(avcl, level, fmt, vl, piece, sizeof piece, &log_prefix) < 0) return;
    length = strlen(piece);
    room = sizeof log_line - 1 - log_used;
    if (length > room) length = room;
    memcpy(log_line + log_used, piece, length);
    log_used += length;
    log_line[log_used] = 0;
    if (level < log_level) log_level = level;
    if (!log_used || (log_line[log_used - 1] != '\n' && log_used < sizeof log_line - 1)) return;
    while (log_used && (log_line[log_used - 1] == '\n' || log_line[log_used - 1] == '\r'))
        log_line[--log_used] = 0;
    if (log_used) log_sink(log_level, log_line);
    log_used = 0;
    log_level = INT_MAX;
}

void tp_log_install(TpLogSink sink) {
    log_sink = sink;
    av_log_set_callback(log_callback);
}

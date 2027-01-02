#ifdef _WIN32
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d11.h>
#include <d3d10.h>
#endif

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/cpu.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/opt.h>
#include <libavutil/pixfmt.h>

#ifdef _WIN32
#include <libavutil/hwcontext_d3d11va.h>
#endif

#include "ff_bridge.h"

static void set_err(char *buf, size_t cap, const char *msg, int averr) {
    if (!buf || cap == 0) {
        return;
    }
    if (averr < 0) {
        char avbuf[128];
        av_strerror(averr, avbuf, sizeof(avbuf));
        snprintf(buf, cap, "%s (%s)", msg ? msg : "ffmpeg error", avbuf);
    } else {
        snprintf(buf, cap, "%s", msg ? msg : "unknown error");
    }
    buf[cap - 1] = '\0';
}

void ff_strerror(int errnum, char *buf, size_t cap) {
    if (!buf || cap == 0) {
        return;
    }
    av_strerror(errnum, buf, cap);
    buf[cap - 1] = '\0';
}

void ff_frame_unref(void *avframe_ptr) {
    if (avframe_ptr) {
        AVFrame *f = (AVFrame *)avframe_ptr;
        av_frame_free(&f);
    }
}

void ff_enc_packet_free(FfEncPacket *pkt) {
    if (!pkt) {
        return;
    }
    if (pkt->_avpkt) {
        AVPacket *avpkt = (AVPacket *)pkt->_avpkt;
        av_packet_free(&avpkt);
    }
    memset(pkt, 0, sizeof(*pkt));
}

#ifdef _WIN32

/* {9B7E4E00-342C-4106-A19F-4F2704F689F0} */
static const GUID FLUXDESK_IID_ID3D10Multithread = {
    0x9b7e4e00, 0x342c, 0x4106, { 0xa1, 0x9f, 0x4f, 0x27, 0x04, 0xf6, 0x89, 0xf0 }
};

static void d3d11_lock_ctx(void *lock_ctx) {
    ID3D10Multithread *mt = (ID3D10Multithread *)lock_ctx;
    if (mt) {
        ID3D10Multithread_Enter(mt);
    }
}

static void d3d11_unlock_ctx(void *lock_ctx) {
    ID3D10Multithread *mt = (ID3D10Multithread *)lock_ctx;
    if (mt) {
        ID3D10Multithread_Leave(mt);
    }
}

static int check_device_lost(ID3D11Device *dev) {
    if (!dev) {
        return 0;
    }
    HRESULT hr = ID3D11Device_GetDeviceRemovedReason(dev);
    return hr != S_OK;
}

static int create_shared_d3d11_hw_device_ctx(
    ID3D11Device *d3d_dev,
    AVBufferRef **out_hw_dev_ctx,
    ID3D11DeviceContext **out_d3d_ctx,
    ID3D10Multithread **out_mt,
    char *err_buf,
    size_t err_cap
) {
    if (!d3d_dev) {
        set_err(err_buf, err_cap, "null ID3D11Device", 0);
        return FF_STATUS_ERR_INIT;
    }

    ID3D11DeviceContext *d3d_ctx = NULL;
    ID3D11Device_GetImmediateContext(d3d_dev, &d3d_ctx);
    if (!d3d_ctx) {
        set_err(err_buf, err_cap, "ID3D11Device::GetImmediateContext returned null", 0);
        return FF_STATUS_ERR_INIT;
    }

    ID3D10Multithread *mt = NULL;
    HRESULT hr = ID3D11Device_QueryInterface(d3d_dev, &FLUXDESK_IID_ID3D10Multithread, (void **)&mt);
    if (SUCCEEDED(hr) && mt) {
        ID3D10Multithread_SetMultithreadProtected(mt, TRUE);
    } else {
        mt = NULL;
    }

    AVBufferRef *hw_dev_ref = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA);
    if (!hw_dev_ref) {
        if (mt) ID3D10Multithread_Release(mt);
        ID3D11DeviceContext_Release(d3d_ctx);
        set_err(err_buf, err_cap, "av_hwdevice_ctx_alloc(D3D11VA) failed", 0);
        return FF_STATUS_ERR_INIT;
    }

    AVHWDeviceContext *hw_dev = (AVHWDeviceContext *)hw_dev_ref->data;
    AVD3D11VADeviceContext *d3d11_hw = (AVD3D11VADeviceContext *)hw_dev->hwctx;

    ID3D11Device_AddRef(d3d_dev);
    ID3D11DeviceContext_AddRef(d3d_ctx);
    d3d11_hw->device = d3d_dev;
    d3d11_hw->device_context = d3d_ctx;
    d3d11_hw->lock = d3d11_lock_ctx;
    d3d11_hw->unlock = d3d11_unlock_ctx;
    d3d11_hw->lock_ctx = mt;
    if (mt) {
        ID3D10Multithread_AddRef(mt);
    }

    /* FFmpeg takes ownership of device/context refs; video_device/context stay NULL so FFmpeg queries them if needed. */
    int rc = av_hwdevice_ctx_init(hw_dev_ref);
    if (rc < 0) {
        av_buffer_unref(&hw_dev_ref);
        if (mt) ID3D10Multithread_Release(mt);
        ID3D11DeviceContext_Release(d3d_ctx);
        set_err(err_buf, err_cap, "av_hwdevice_ctx_init(D3D11VA) failed", rc);
        return FF_STATUS_ERR_INIT;
    }

    *out_hw_dev_ctx = hw_dev_ref;
    if (out_d3d_ctx) {
        *out_d3d_ctx = d3d_ctx;
    } else {
        ID3D11DeviceContext_Release(d3d_ctx);
    }
    if (out_mt) {
        *out_mt = mt;
    } else if (mt) {
        ID3D10Multithread_Release(mt);
    }
    return FF_STATUS_OK;
}

#endif /* _WIN32 */

static const char *resolve_encoder_name(int32_t codec, int32_t backend) {
    switch (backend) {
    case FF_BACKEND_NVENC:
        if (codec == FF_CODEC_H264) return "h264_nvenc";
        if (codec == FF_CODEC_HEVC) return "hevc_nvenc";
        return NULL;
    case FF_BACKEND_AMF:
        if (codec == FF_CODEC_H264) return "h264_amf";
        if (codec == FF_CODEC_HEVC) return "hevc_amf";
        return NULL;
    case FF_BACKEND_QSV:
        if (codec == FF_CODEC_H264) return "h264_qsv";
        if (codec == FF_CODEC_HEVC) return "hevc_qsv";
        return NULL;
    case FF_BACKEND_MF:
        if (codec == FF_CODEC_H264) return "h264_mf";
        if (codec == FF_CODEC_HEVC) return "hevc_mf";
        return NULL;
    case FF_BACKEND_OPENH264:
        if (codec == FF_CODEC_H264) return "libopenh264";
        return NULL;
    case FF_BACKEND_VPX:
        if (codec == FF_CODEC_VP9) return "libvpx-vp9";
        return NULL;
    default:
        return NULL;
    }
}

static enum AVCodecID resolve_av_codec_id(int32_t codec) {
    switch (codec) {
    case FF_CODEC_H264: return AV_CODEC_ID_H264;
    case FF_CODEC_HEVC: return AV_CODEC_ID_HEVC;
    case FF_CODEC_VP9:  return AV_CODEC_ID_VP9;
    default:            return AV_CODEC_ID_NONE;
    }
}

#define FF_ENC_PTS_MAP_SIZE 32

struct FfEncoder {
    int32_t        codec;
    int32_t        backend;
    uint32_t       width;
    uint32_t       height;
    int32_t        is_hardware;
    int32_t        is_p010;
    int32_t        is_yuv444;
    AVCodecContext *ctx;
    AVBufferRef    *hw_dev_ref;
    AVFrame        *frame;
    int64_t        next_frame_pts;
    int64_t        pts_map_key[FF_ENC_PTS_MAP_SIZE];
    int64_t        pts_map_val[FF_ENC_PTS_MAP_SIZE];
#ifdef _WIN32
    ID3D11Device        *d3d_dev;
    ID3D11DeviceContext *d3d_ctx;
    ID3D10Multithread   *d3d_mt;
#endif
};

static int64_t alloc_encoder_pts(FfEncoder *enc, int64_t orig_pts_us) {
    int64_t enc_pts = enc->next_frame_pts++;
    size_t slot = (size_t)((uint64_t)enc_pts % FF_ENC_PTS_MAP_SIZE);
    enc->pts_map_key[slot] = enc_pts;
    enc->pts_map_val[slot] = orig_pts_us;
    return enc_pts;
}

static int64_t resolve_original_pts_us(const FfEncoder *enc, int64_t pkt_pts) {
    if (pkt_pts == AV_NOPTS_VALUE || pkt_pts < 0) {
        return 0;
    }
    size_t slot = (size_t)((uint64_t)pkt_pts % FF_ENC_PTS_MAP_SIZE);
    if (enc->pts_map_key[slot] == pkt_pts) {
        return enc->pts_map_val[slot];
    }
    return pkt_pts;
}

static int configure_encoder_options(AVCodecContext *ctx, const FfEncConfig *cfg, int backend_variant) {
    int fps = (int)(cfg->fps > 0 ? cfg->fps : 60);
    ctx->width = (int)cfg->width;
    ctx->height = (int)cfg->height;
    /* Keep time_base = 1/fps for full AMF/QSV/NVENC/MFT/OpenH264 compatibility and pass monotonic
       frame indices as AVFrame->pts while preserving original pts_us in FfEncoder::pts_map. */
    ctx->time_base = (AVRational){ 1, fps };
    ctx->framerate = (AVRational){ fps, 1 };
    ctx->bit_rate = (int64_t)cfg->bitrate_bps;
    ctx->rc_max_rate = (cfg->backend == FF_BACKEND_AMF)
        ? ((int64_t)cfg->bitrate_bps * 110) / 100
        : ((int64_t)cfg->bitrate_bps * 125) / 100;
    {
        /* Keep VBV tight (71ms on AMF, 100ms on NVENC, 125ms on QSV/MF, 250ms on SW) so
           keyframes stay bounded and do not spike into huge UDP bursts on residential uplinks. */
        int64_t vbv_bits =
            (cfg->backend == FF_BACKEND_AMF)
                ? (int64_t)cfg->bitrate_bps / 14
                : (cfg->backend == FF_BACKEND_NVENC)
                    ? (int64_t)cfg->bitrate_bps / 10
                    : (cfg->backend == FF_BACKEND_QSV || cfg->backend == FF_BACKEND_MF)
                        ? (int64_t)cfg->bitrate_bps / 8
                        : (int64_t)cfg->bitrate_bps / 4;
        if (vbv_bits < 262144) {
            vbv_bits = 262144;
        }
        if (vbv_bits > 80000000) {
            vbv_bits = 80000000;
        }
        ctx->rc_buffer_size = (int)vbv_bits;
    }
    ctx->gop_size = 36000; /* Long GOP; keyframes are triggered explicitly via AV_PICTURE_TYPE_I */
    ctx->keyint_min = 0;
    ctx->max_b_frames = 0;
    ctx->flags &= ~AV_CODEC_FLAG_GLOBAL_HEADER;
    if (cfg->is_p010) {
        ctx->color_range = AVCOL_RANGE_MPEG;
        ctx->colorspace = AVCOL_SPC_BT2020_NCL;
        ctx->color_primaries = AVCOL_PRI_BT2020;
        ctx->color_trc = AVCOL_TRC_SMPTE2084;
    } else {
        /* Use BT.709 Limited Range (AVCOL_RANGE_MPEG) for 8-bit 4:2:0 so AMD AMF, NVENC,
           QSV, MediaFoundation, and Apple VideoToolbox match without driver range mismatches;
           preserve Full Range only for native NVENC YUV444 BGRA input. */
        ctx->color_range = cfg->is_yuv444 ? AVCOL_RANGE_JPEG : AVCOL_RANGE_MPEG;
        ctx->colorspace = AVCOL_SPC_BT709;
        ctx->color_primaries = AVCOL_PRI_BT709;
        ctx->color_trc = AVCOL_TRC_BT709;
    }

    double pixels_per_sec = (double)cfg->width * (double)cfg->height * (double)fps;
    double bpp = pixels_per_sec > 0.0 ? ((double)cfg->bitrate_bps / pixels_per_sec) : 0.10;
    int high_throughput = (pixels_per_sec >= 240000000.0);

    switch (cfg->backend) {
    case FF_BACKEND_NVENC:
        if (backend_variant == 0) {
            int init_qp = (bpp >= 0.22) ? 15 : (bpp >= 0.14) ? 18 : (bpp >= 0.08) ? 22 : 25;
            int max_qp  = (bpp >= 0.22) ? 24 : (bpp >= 0.14) ? 28 : (bpp >= 0.08) ? 32 : 36;
            /* Use single-pass ultra-low-latency tuning to stay strictly within the 16.67ms
               frame budget at 4K@60 / high-refresh streams without spatial-AQ overhead. */
            av_opt_set(ctx->priv_data, "preset",
                high_throughput ? "p1" : ((bpp >= 0.14) ? "p3" : "p2"), 0);
            av_opt_set(ctx->priv_data, "tune", "ull", 0);
            av_opt_set(ctx->priv_data, "rc", "vbr", 0);
            av_opt_set(ctx->priv_data, "multipass", "disabled", 0);
            av_opt_set_int(ctx->priv_data, "spatial-aq", high_throughput ? 0 : 1, 0);
            if (!high_throughput) {
                av_opt_set_int(ctx->priv_data, "aq-strength", 6, 0);
            }
            av_opt_set_int(ctx->priv_data, "init_qpI", init_qp, 0);
            av_opt_set_int(ctx->priv_data, "init_qpP", init_qp, 0);
            ctx->qmin = 8;
            ctx->qmax = max_qp;
        } else {
            av_opt_set(ctx->priv_data, "preset", "p1", 0);
            av_opt_set(ctx->priv_data, "tune", "ull", 0);
            av_opt_set(ctx->priv_data, "rc", "cbr", 0);
            av_opt_set(ctx->priv_data, "multipass", "disabled", 0);
        }
        av_opt_set(ctx->priv_data, "zerolatency", "1", 0);
        av_opt_set_int(ctx->priv_data, "delay", 0, 0);
        av_opt_set(ctx->priv_data, "forced-idr", "1", 0);
        if (cfg->is_yuv444) {
            av_opt_set(ctx->priv_data, "rgb_mode", "yuv444", 0);
            ctx->slices = (cfg->width >= 2560) ? 8 : 4;
            if (cfg->codec == FF_CODEC_H264) {
                av_opt_set(ctx->priv_data, "profile", "high444p", 0);
            } else if (cfg->codec == FF_CODEC_HEVC) {
                av_opt_set(ctx->priv_data, "profile", "rext", 0);
            }
        }
        break;
    case FF_BACKEND_AMF:
        if (backend_variant == 0) {
            av_opt_set(ctx->priv_data, "usage", "lowlatency", 0);
            av_opt_set(ctx->priv_data, "quality",
                high_throughput ? "speed" : ((bpp >= 0.14) ? "quality" : "balanced"), 0);
            av_opt_set(ctx->priv_data, "rc", "vbr_peak", 0);
        } else {
            av_opt_set(ctx->priv_data, "usage", "ultralowlatency", 0);
            av_opt_set(ctx->priv_data, "quality", "speed", 0);
            av_opt_set(ctx->priv_data, "rc", "cbr", 0);
        }
        av_opt_set(ctx->priv_data, "header_insertion_mode", "idr", 0);
        av_opt_set_int(ctx->priv_data, "forced_idr", 1, 0);
        av_opt_set_int(ctx->priv_data, "enforce_hrd", 1, 0);
        av_opt_set_int(ctx->priv_data, "filler_data", 0, 0);
        av_opt_set_int(ctx->priv_data, "vbaq", 0, 0);
        av_opt_set_int(ctx->priv_data, "latency", 1, 0);
        av_opt_set_int(ctx->priv_data, "preencode", 0, 0);
        av_opt_set_int(ctx->priv_data, "query_timeout", 20, 0);
        break;
    case FF_BACKEND_QSV:
        av_opt_set(ctx->priv_data, "preset", "veryfast", 0);
        av_opt_set_int(ctx->priv_data, "async_depth", 1, 0);
        av_opt_set_int(ctx->priv_data, "low_power", backend_variant ? 0 : 1, 0);
        av_opt_set_int(ctx->priv_data, "idr_interval", 0, 0);
        break;
    case FF_BACKEND_MF:
        av_opt_set_int(ctx->priv_data, "hw_encoding", 1, 0);
        av_opt_set(ctx->priv_data, "rate_control", "cbr", 0);
        av_opt_set_int(ctx->priv_data, "quality", 75, 0);
        break;
    case FF_BACKEND_OPENH264:
        av_opt_set(ctx->priv_data, "profile", "constrained_baseline", 0);
        av_opt_set(ctx->priv_data, "rc_mode", "bitrate", 0);
        av_opt_set_int(ctx->priv_data, "allow_skip_frames", 0, 0);
        ctx->thread_count = 2;
        break;
    case FF_BACKEND_VPX:
        av_opt_set(ctx->priv_data, "deadline", "realtime", 0);
        av_opt_set_int(ctx->priv_data, "cpu-used", 8, 0);
        av_opt_set_int(ctx->priv_data, "lag-in-frames", 0, 0);
        av_opt_set(ctx->priv_data, "error-resilient", "default", 0);
        ctx->thread_count = 4;
        break;
    default:
        break;
    }
    return 0;
}

int ff_enc_create(
    const FfEncConfig *cfg,
    FfEncoder        **out_enc,
    char              *err_buf,
    size_t             err_cap
) {
    if (!cfg || !out_enc) {
        set_err(err_buf, err_cap, "invalid arguments to ff_enc_create", 0);
        return FF_STATUS_ERR_INIT;
    }
    *out_enc = NULL;

    const char *name = resolve_encoder_name(cfg->codec, cfg->backend);
    if (!name) {
        set_err(err_buf, err_cap, "unsupported codec/backend combination", 0);
        return FF_STATUS_ERR_INIT;
    }

    const AVCodec *av_codec = avcodec_find_encoder_by_name(name);
    if (!av_codec) {
        set_err(err_buf, err_cap, "encoder not compiled or unavailable in libavcodec", 0);
        return FF_STATUS_ERR_INIT;
    }

    /* Only NVENC and AMF accept AV_PIX_FMT_D3D11 surfaces directly; QSV and MediaFoundation
       consume AV_PIX_FMT_NV12 and manage their own internal D3D11/VDBox upload. */
    int is_hw = (cfg->backend == FF_BACKEND_NVENC ||
                 cfg->backend == FF_BACKEND_AMF);

    FfEncoder *enc = (FfEncoder *)calloc(1, sizeof(FfEncoder));
    if (!enc) {
        set_err(err_buf, err_cap, "out of memory", 0);
        return FF_STATUS_ERR_INIT;
    }
    enc->codec = cfg->codec;
    enc->backend = cfg->backend;
    enc->width = cfg->width;
    enc->height = cfg->height;
    enc->is_hardware = is_hw;
    enc->is_p010 = cfg->is_p010;
    enc->is_yuv444 = cfg->is_yuv444;

    int rc = 0;
    int max_attempts = 1;
    if (cfg->backend == FF_BACKEND_NVENC) {
        max_attempts = 3; /* 0: p3+ll+vbr+aq, 1: p1+ull+cbr, 2: p1+ull+cbr without RTV bind */
    } else if (cfg->backend == FF_BACKEND_QSV || cfg->backend == FF_BACKEND_AMF) {
        max_attempts = 2;
    }

    for (int attempt = 0; attempt < max_attempts; ++attempt) {
        int variant = attempt;

        enc->ctx = avcodec_alloc_context3(av_codec);
        if (!enc->ctx) {
            set_err(err_buf, err_cap, "avcodec_alloc_context3 failed", 0);
            ff_enc_destroy(enc);
            return FF_STATUS_ERR_INIT;
        }

        configure_encoder_options(enc->ctx, cfg, variant);

        if (is_hw) {
#ifdef _WIN32
            if (!cfg->d3d11_device) {
                set_err(err_buf, err_cap, "hardware encoder requires ID3D11Device", 0);
                ff_enc_destroy(enc);
                return FF_STATUS_ERR_INIT;
            }
            if (!enc->hw_dev_ref) {
                enc->d3d_dev = (ID3D11Device *)cfg->d3d11_device;
                ID3D11Device_AddRef(enc->d3d_dev);
                int hr_rc = create_shared_d3d11_hw_device_ctx(
                    enc->d3d_dev,
                    &enc->hw_dev_ref,
                    &enc->d3d_ctx,
                    &enc->d3d_mt,
                    err_buf,
                    err_cap
                );
                if (hr_rc != FF_STATUS_OK) {
                    ff_enc_destroy(enc);
                    return hr_rc;
                }
            }

            AVBufferRef *hw_frames_ref = av_hwframe_ctx_alloc(enc->hw_dev_ref);
            if (!hw_frames_ref) {
                set_err(err_buf, err_cap, "av_hwframe_ctx_alloc failed", 0);
                ff_enc_destroy(enc);
                return FF_STATUS_ERR_INIT;
            }
            AVHWFramesContext *frames_ctx = (AVHWFramesContext *)hw_frames_ref->data;
            frames_ctx->format = AV_PIX_FMT_D3D11;
            if (cfg->backend == FF_BACKEND_NVENC && cfg->is_yuv444) {
                frames_ctx->sw_format = AV_PIX_FMT_BGRA;
            } else {
                frames_ctx->sw_format = cfg->is_p010 ? AV_PIX_FMT_P010 : AV_PIX_FMT_NV12;
            }
            frames_ctx->width = (int)cfg->width;
            frames_ctx->height = (int)cfg->height;
            /* Use pooled ArraySize=1 surfaces via d3d11va_alloc_single; D3D11 rejects NV12 Texture2D arrays with RTV/SRV bind flags. */
            frames_ctx->initial_pool_size = 0;

            AVD3D11VAFramesContext *d3d_frames = (AVD3D11VAFramesContext *)frames_ctx->hwctx;
            if (cfg->backend == FF_BACKEND_NVENC && attempt >= 2) {
                d3d_frames->BindFlags = D3D11_BIND_SHADER_RESOURCE;
            } else {
                d3d_frames->BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
            }

            rc = av_hwframe_ctx_init(hw_frames_ref);
            if (rc < 0) {
                av_buffer_unref(&hw_frames_ref);
                if (attempt + 1 < max_attempts) {
                    avcodec_free_context(&enc->ctx);
                    continue;
                }
                set_err(err_buf, err_cap, "av_hwframe_ctx_init failed", rc);
                ff_enc_destroy(enc);
                return FF_STATUS_ERR_INIT;
            }
            enc->ctx->pix_fmt = AV_PIX_FMT_D3D11;
            enc->ctx->hw_frames_ctx = hw_frames_ref;
#else
            set_err(err_buf, err_cap, "D3D11 hardware encoder only supported on Windows", 0);
            ff_enc_destroy(enc);
            return FF_STATUS_ERR_INIT;
#endif
        } else if (cfg->backend == FF_BACKEND_QSV || cfg->backend == FF_BACKEND_MF) {
            enc->ctx->pix_fmt = AV_PIX_FMT_NV12;
        } else {
            enc->ctx->pix_fmt = AV_PIX_FMT_YUV420P;
        }

        rc = avcodec_open2(enc->ctx, av_codec, NULL);
        if (rc == 0) {
            break;
        }

        if (attempt + 1 < max_attempts) {
            avcodec_free_context(&enc->ctx);
            continue;
        }

        set_err(err_buf, err_cap, "avcodec_open2 failed", rc);
        ff_enc_destroy(enc);
        return (rc == AVERROR(EINVAL)) ? FF_STATUS_ERR_UNSUPPORTED_RES : FF_STATUS_ERR_INIT;
    }

    enc->frame = av_frame_alloc();
    if (!enc->frame) {
        set_err(err_buf, err_cap, "av_frame_alloc failed", 0);
        ff_enc_destroy(enc);
        return FF_STATUS_ERR_INIT;
    }

    if (!is_hw) {
        enc->frame->format =
            (cfg->backend == FF_BACKEND_QSV || cfg->backend == FF_BACKEND_MF)
                ? AV_PIX_FMT_NV12
                : AV_PIX_FMT_YUV420P;
        enc->frame->width = (int)cfg->width;
        enc->frame->height = (int)cfg->height;
        rc = av_frame_get_buffer(enc->frame, 32);
        if (rc < 0) {
            set_err(err_buf, err_cap, "av_frame_get_buffer failed", rc);
            ff_enc_destroy(enc);
            return FF_STATUS_ERR_INIT;
        }
    }

    *out_enc = enc;
    return FF_STATUS_OK;
}

static int receive_encoded_packet(
    FfEncoder   *enc,
    FfEncPacket *out_pkt,
    char        *err_buf,
    size_t       err_cap
) {
    AVPacket *pkt = av_packet_alloc();
    if (!pkt) {
        set_err(err_buf, err_cap, "av_packet_alloc failed", 0);
        return FF_STATUS_ERR_RUNTIME;
    }

    int rc = avcodec_receive_packet(enc->ctx, pkt);
    if (rc == AVERROR(EAGAIN) || rc == AVERROR_EOF) {
        av_packet_free(&pkt);
        return FF_STATUS_NEED_MORE_INPUT;
    }
    if (rc < 0) {
        av_packet_free(&pkt);
#ifdef _WIN32
        if (check_device_lost(enc->d3d_dev)) {
            set_err(err_buf, err_cap, "D3D11 device lost during encode", rc);
            return FF_STATUS_ERR_DEVICE_LOST;
        }
#endif
        set_err(err_buf, err_cap, "avcodec_receive_packet failed", rc);
        return FF_STATUS_ERR_RUNTIME;
    }

    out_pkt->data = pkt->data;
    out_pkt->size = (size_t)pkt->size;
    out_pkt->pts_us = resolve_original_pts_us(enc, pkt->pts);
    out_pkt->is_keyframe = (pkt->flags & AV_PKT_FLAG_KEY) ? 1 : 0;
    out_pkt->_avpkt = pkt;
    return FF_STATUS_OK;
}

int ff_enc_encode_d3d11(
    FfEncoder   *enc,
    void        *d3d11_texture,
    uint32_t     subresource,
    int64_t      pts_us,
    int32_t      force_idr,
    FfEncPacket *out_pkt,
    char        *err_buf,
    size_t       err_cap
) {
    if (!enc || !out_pkt) {
        set_err(err_buf, err_cap, "invalid arguments to ff_enc_encode_d3d11", 0);
        return FF_STATUS_ERR_RUNTIME;
    }
    memset(out_pkt, 0, sizeof(*out_pkt));

#ifdef _WIN32
    if (!enc->is_hardware || !d3d11_texture || !enc->ctx->hw_frames_ctx) {
        set_err(err_buf, err_cap, "D3D11 texture input invalid for current encoder", 0);
        return FF_STATUS_ERR_RUNTIME;
    }

    av_frame_unref(enc->frame);
    int rc = av_hwframe_get_buffer(enc->ctx->hw_frames_ctx, enc->frame, 0);
    if (rc < 0) {
        set_err(err_buf, err_cap, "av_hwframe_get_buffer failed", rc);
        return FF_STATUS_ERR_RUNTIME;
    }

    ID3D11Texture2D *dst_tex = (ID3D11Texture2D *)enc->frame->data[0];
    UINT dst_sub = (UINT)(uintptr_t)enc->frame->data[1];
    ID3D11Texture2D *src_tex = (ID3D11Texture2D *)d3d11_texture;

    d3d11_lock_ctx(enc->d3d_mt);
    ID3D11DeviceContext_CopySubresourceRegion(
        enc->d3d_ctx,
        (ID3D11Resource *)dst_tex,
        dst_sub,
        0, 0, 0,
        (ID3D11Resource *)src_tex,
        subresource,
        NULL
    );
    ID3D11DeviceContext_Flush(enc->d3d_ctx);
    d3d11_unlock_ctx(enc->d3d_mt);

    enc->frame->pts = alloc_encoder_pts(enc, pts_us);
    enc->frame->pict_type = force_idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    enc->frame->color_range = (!enc->is_p010 && enc->is_yuv444) ? AVCOL_RANGE_JPEG : AVCOL_RANGE_MPEG;
    enc->frame->colorspace = enc->is_p010 ? AVCOL_SPC_BT2020_NCL : AVCOL_SPC_BT709;

    rc = avcodec_send_frame(enc->ctx, enc->frame);
    av_frame_unref(enc->frame);
    if (rc < 0) {
        if (check_device_lost(enc->d3d_dev)) {
            set_err(err_buf, err_cap, "D3D11 device lost during send_frame", rc);
            return FF_STATUS_ERR_DEVICE_LOST;
        }
        set_err(err_buf, err_cap, "avcodec_send_frame(D3D11) failed", rc);
        return FF_STATUS_ERR_RUNTIME;
    }

    return receive_encoded_packet(enc, out_pkt, err_buf, err_cap);
#else
    (void)d3d11_texture;
    (void)subresource;
    (void)pts_us;
    (void)force_idr;
    set_err(err_buf, err_cap, "ff_enc_encode_d3d11 only supported on Windows", 0);
    return FF_STATUS_ERR_RUNTIME;
#endif
}

int ff_enc_encode_nv12(
    FfEncoder     *enc,
    const uint8_t *y_ptr,
    uint32_t       y_stride,
    const uint8_t *uv_ptr,
    uint32_t       uv_stride,
    int64_t        pts_us,
    int32_t        force_idr,
    FfEncPacket   *out_pkt,
    char          *err_buf,
    size_t         err_cap
) {
    if (!enc || !y_ptr || !uv_ptr || !out_pkt || enc->is_hardware) {
        set_err(err_buf, err_cap, "invalid arguments to ff_enc_encode_nv12", 0);
        return FF_STATUS_ERR_RUNTIME;
    }
    memset(out_pkt, 0, sizeof(*out_pkt));

    int rc = av_frame_make_writable(enc->frame);
    if (rc < 0) {
        set_err(err_buf, err_cap, "av_frame_make_writable failed", rc);
        return FF_STATUS_ERR_RUNTIME;
    }

    uint32_t w = enc->width;
    uint32_t h = enc->height;
    for (uint32_t row = 0; row < h; ++row) {
        memcpy(
            enc->frame->data[0] + (size_t)row * (size_t)enc->frame->linesize[0],
            y_ptr + (size_t)row * (size_t)y_stride,
            w
        );
    }

    uint32_t ch = h / 2;
    if (enc->frame->format == AV_PIX_FMT_NV12) {
        for (uint32_t row = 0; row < ch; ++row) {
            memcpy(
                enc->frame->data[1] + (size_t)row * (size_t)enc->frame->linesize[1],
                uv_ptr + (size_t)row * (size_t)uv_stride,
                w
            );
        }
    } else {
        uint32_t cw = w / 2;
        for (uint32_t row = 0; row < ch; ++row) {
            const uint8_t *src_uv = uv_ptr + (size_t)row * (size_t)uv_stride;
            uint8_t *dst_u = enc->frame->data[1] + (size_t)row * (size_t)enc->frame->linesize[1];
            uint8_t *dst_v = enc->frame->data[2] + (size_t)row * (size_t)enc->frame->linesize[2];
            for (uint32_t col = 0; col < cw; ++col) {
                dst_u[col] = src_uv[col * 2];
                dst_v[col] = src_uv[col * 2 + 1];
            }
        }
    }

    enc->frame->pts = alloc_encoder_pts(enc, pts_us);
    enc->frame->pict_type = force_idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    enc->frame->color_range = AVCOL_RANGE_MPEG;
    enc->frame->colorspace = AVCOL_SPC_BT709;

    rc = avcodec_send_frame(enc->ctx, enc->frame);
    if (rc < 0) {
        set_err(err_buf, err_cap, "avcodec_send_frame(NV12->YUV420P) failed", rc);
        return FF_STATUS_ERR_RUNTIME;
    }
    return receive_encoded_packet(enc, out_pkt, err_buf, err_cap);
}

int ff_enc_reconfigure_bitrate(
    FfEncoder *enc,
    uint32_t   bitrate_bps,
    uint32_t   fps,
    char      *err_buf,
    size_t     err_cap
) {
    (void)fps;
    if (!enc || !enc->ctx) {
        set_err(err_buf, err_cap, "invalid encoder handle", 0);
        return FF_STATUS_ERR_RUNTIME;
    }
    /* FFmpeg's hevc_amf/h264_amf only reads bit_rate during avcodec_open2 and ignores live
       AVCodecContext mutations; report unsupported so the pipeline recreates the encoder. */
    if (enc->backend == FF_BACKEND_AMF) {
        set_err(err_buf, err_cap, "AMF requires encoder recreation for bitrate changes", 0);
        return FF_STATUS_ERR_RUNTIME;
    }
    /* Never mutate time_base, framerate, or rc_buffer_size on a live AVCodecContext:
       changing rc_buffer_size forces FFmpeg NVENC to call nvEncReconfigureEncoder(forceIDR=1)
       and resets VBV, causing periodic IDR bursts and QP pumping. */
    enc->ctx->bit_rate = (int64_t)bitrate_bps;
    enc->ctx->rc_max_rate = ((int64_t)bitrate_bps * 125) / 100;
    return FF_STATUS_OK;
}

int ff_enc_drain(
    FfEncoder   *enc,
    FfEncPacket *out_pkt,
    char        *err_buf,
    size_t       err_cap
) {
    if (!enc || !out_pkt) {
        set_err(err_buf, err_cap, "invalid arguments to ff_enc_drain", 0);
        return FF_STATUS_ERR_RUNTIME;
    }
    memset(out_pkt, 0, sizeof(*out_pkt));
    return receive_encoded_packet(enc, out_pkt, err_buf, err_cap);
}

void ff_enc_destroy(FfEncoder *enc) {
    if (!enc) {
        return;
    }
    if (enc->frame) {
        av_frame_free(&enc->frame);
    }
    if (enc->ctx) {
        avcodec_free_context(&enc->ctx);
    }
    if (enc->hw_dev_ref) {
        av_buffer_unref(&enc->hw_dev_ref);
    }
#ifdef _WIN32
    if (enc->d3d_mt) {
        ID3D10Multithread_Release(enc->d3d_mt);
    }
    if (enc->d3d_ctx) {
        ID3D11DeviceContext_Release(enc->d3d_ctx);
    }
    if (enc->d3d_dev) {
        ID3D11Device_Release(enc->d3d_dev);
    }
#endif
    free(enc);
}

struct FfDecoder {
    int32_t         codec;
    int32_t         backend;
    AVCodecContext *ctx;
    AVBufferRef    *hw_dev_ref;
    AVPacket       *pkt;
    AVFrame        *frame;
    uint8_t        *uv_scratch;
    size_t          uv_scratch_cap;
#ifdef _WIN32
    ID3D11Device        *d3d_dev;
    ID3D11DeviceContext *d3d_ctx;
    ID3D10Multithread   *d3d_mt;
#endif
};

#ifdef _WIN32
static enum AVPixelFormat select_d3d11va_format(AVCodecContext *ctx, const enum AVPixelFormat *pix_fmts) {
    (void)ctx;
    for (const enum AVPixelFormat *p = pix_fmts; *p != AV_PIX_FMT_NONE; ++p) {
        if (*p == AV_PIX_FMT_D3D11) {
            return *p;
        }
    }
    return AV_PIX_FMT_NONE;
}
#endif

int ff_dec_create(
    const FfDecConfig *cfg,
    FfDecoder        **out_dec,
    char              *err_buf,
    size_t             err_cap
) {
    if (!cfg || !out_dec) {
        set_err(err_buf, err_cap, "invalid arguments to ff_dec_create", 0);
        return FF_STATUS_ERR_INIT;
    }
    *out_dec = NULL;

    enum AVCodecID codec_id = resolve_av_codec_id(cfg->codec);
    if (codec_id == AV_CODEC_ID_NONE) {
        set_err(err_buf, err_cap, "unsupported decoder codec", 0);
        return FF_STATUS_ERR_INIT;
    }

    const AVCodec *av_codec = (cfg->codec == FF_CODEC_VP9 && cfg->backend == FF_BACKEND_SW)
        ? avcodec_find_decoder_by_name("libvpx-vp9")
        : avcodec_find_decoder(codec_id);
    if (!av_codec) {
        av_codec = avcodec_find_decoder(codec_id);
    }
    if (!av_codec) {
        set_err(err_buf, err_cap, "decoder not compiled or unavailable in libavcodec", 0);
        return FF_STATUS_ERR_INIT;
    }

    FfDecoder *dec = (FfDecoder *)calloc(1, sizeof(FfDecoder));
    if (!dec) {
        set_err(err_buf, err_cap, "out of memory", 0);
        return FF_STATUS_ERR_INIT;
    }
    dec->codec = cfg->codec;
    dec->backend = cfg->backend;

    dec->ctx = avcodec_alloc_context3(av_codec);
    if (!dec->ctx) {
        set_err(err_buf, err_cap, "avcodec_alloc_context3 failed", 0);
        ff_dec_destroy(dec);
        return FF_STATUS_ERR_INIT;
    }

    dec->ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    dec->ctx->width = (int)cfg->width;
    dec->ctx->height = (int)cfg->height;

    if (cfg->backend == FF_BACKEND_D3D11VA) {
#ifdef _WIN32
        if (cfg->codec == FF_CODEC_VP9) {
            set_err(err_buf, err_cap, "D3D11VA backend only supports H.264/HEVC", 0);
            ff_dec_destroy(dec);
            return FF_STATUS_ERR_INIT;
        }
        if (!cfg->d3d11_device) {
            set_err(err_buf, err_cap, "D3D11VA decoder requires ID3D11Device", 0);
            ff_dec_destroy(dec);
            return FF_STATUS_ERR_INIT;
        }
        dec->d3d_dev = (ID3D11Device *)cfg->d3d11_device;
        ID3D11Device_AddRef(dec->d3d_dev);
        int hr_rc = create_shared_d3d11_hw_device_ctx(
            dec->d3d_dev,
            &dec->hw_dev_ref,
            &dec->d3d_ctx,
            &dec->d3d_mt,
            err_buf,
            err_cap
        );
        if (hr_rc != FF_STATUS_OK) {
            ff_dec_destroy(dec);
            return hr_rc;
        }
        dec->ctx->hw_device_ctx = av_buffer_ref(dec->hw_dev_ref);
        dec->ctx->get_format = select_d3d11va_format;
        dec->ctx->thread_count = 1; /* Prevent multi-frame DPB buffering latency */
        dec->ctx->extra_hw_frames = 4; /* Headroom for zero-copy DirectComposition presentation queue */
#else
        set_err(err_buf, err_cap, "D3D11VA only supported on Windows", 0);
        ff_dec_destroy(dec);
        return FF_STATUS_ERR_INIT;
#endif
    } else {
        int cpus = av_cpu_count();
        int threads = cpus;
        if (threads < 4) threads = 4;
        if (threads > 8) threads = 8;
        dec->ctx->thread_count = threads;
        dec->ctx->thread_type = FF_THREAD_SLICE;
    }

    int rc = avcodec_open2(dec->ctx, av_codec, NULL);
    if (rc < 0) {
        set_err(err_buf, err_cap, "avcodec_open2(decoder) failed", rc);
        ff_dec_destroy(dec);
        return FF_STATUS_ERR_INIT;
    }

    dec->pkt = av_packet_alloc();
    dec->frame = av_frame_alloc();
    if (!dec->pkt || !dec->frame) {
        set_err(err_buf, err_cap, "failed to allocate AVPacket/AVFrame", 0);
        ff_dec_destroy(dec);
        return FF_STATUS_ERR_INIT;
    }

    *out_dec = dec;
    return FF_STATUS_OK;
}

int ff_dec_decode(
    FfDecoder     *dec,
    const uint8_t *data,
    size_t         size,
    int64_t        pts_us,
    FfDecFrame    *out_frame,
    char          *err_buf,
    size_t         err_cap
) {
    if (!dec || !data || size == 0 || !out_frame) {
        set_err(err_buf, err_cap, "invalid arguments to ff_dec_decode", 0);
        return FF_STATUS_ERR_RUNTIME;
    }
    memset(out_frame, 0, sizeof(*out_frame));

    av_frame_unref(dec->frame);
    av_packet_unref(dec->pkt);
    dec->pkt->data = (uint8_t *)data;
    dec->pkt->size = (int)size;
    dec->pkt->pts = pts_us;

    int rc = avcodec_send_packet(dec->ctx, dec->pkt);
    if (rc < 0) {
#ifdef _WIN32
        if (check_device_lost(dec->d3d_dev)) {
            set_err(err_buf, err_cap, "D3D11 device lost during decode send_packet", rc);
            return FF_STATUS_ERR_DEVICE_LOST;
        }
#endif
        set_err(err_buf, err_cap, "avcodec_send_packet failed", rc);
        return FF_STATUS_ERR_RUNTIME;
    }

    av_frame_unref(dec->frame);
    rc = avcodec_receive_frame(dec->ctx, dec->frame);
    if (rc == AVERROR(EAGAIN) || rc == AVERROR_EOF) {
        return FF_STATUS_NEED_MORE_INPUT;
    }
    if (rc < 0) {
#ifdef _WIN32
        if (check_device_lost(dec->d3d_dev)) {
            set_err(err_buf, err_cap, "D3D11 device lost during receive_frame", rc);
            return FF_STATUS_ERR_DEVICE_LOST;
        }
#endif
        set_err(err_buf, err_cap, "avcodec_receive_frame failed", rc);
        return FF_STATUS_ERR_RUNTIME;
    }

    out_frame->width = (uint32_t)dec->frame->width;
    out_frame->height = (uint32_t)dec->frame->height;
    out_frame->pts_us = (dec->frame->pts != AV_NOPTS_VALUE) ? dec->frame->pts : pts_us;
    out_frame->color_range = (int32_t)dec->frame->color_range;
    out_frame->ctx_color_range = (int32_t)dec->ctx->color_range;
    out_frame->colorspace = (int32_t)dec->frame->colorspace;
    out_frame->color_primaries = (int32_t)dec->frame->color_primaries;
    out_frame->color_trc = (int32_t)dec->frame->color_trc;
    out_frame->av_pix_fmt = (int32_t)dec->frame->format;
    /* Follow H.264/HEVC VUI standard: treat streams as full range only when explicitly tagged
       AVCOL_RANGE_JPEG (e.g. macOS VT full-range or NVENC YUV444); fall back to codec context
       range if the hardware frame leaves color_range unspecified, otherwise default to limited. */
    {
        enum AVColorRange eff_range = (dec->frame->color_range != AVCOL_RANGE_UNSPECIFIED)
            ? dec->frame->color_range
            : dec->ctx->color_range;
        out_frame->is_full_range = (eff_range == AVCOL_RANGE_JPEG) ? 1 : 0;
    }

#ifdef _WIN32
    if (dec->frame->format == AV_PIX_FMT_D3D11) {
        AVFrame *pinned = av_frame_clone(dec->frame);
        if (!pinned) {
            set_err(err_buf, err_cap, "av_frame_clone failed", 0);
            return FF_STATUS_ERR_RUNTIME;
        }
        av_frame_unref(dec->frame);
        out_frame->is_d3d11 = 1;
        out_frame->d3d11_texture = pinned->data[0];
        out_frame->array_slice = (uint32_t)(uintptr_t)pinned->data[1];
        out_frame->keepalive_avframe = pinned;
        return FF_STATUS_OK;
    }
#endif

    if (dec->frame->format == AV_PIX_FMT_NV12) {
        out_frame->is_d3d11 = 0;
        out_frame->y_plane = dec->frame->data[0];
        out_frame->uv_plane = dec->frame->data[1];
        out_frame->y_stride = (uint32_t)dec->frame->linesize[0];
        out_frame->uv_stride = (uint32_t)dec->frame->linesize[1];
        return FF_STATUS_OK;
    }

    if (dec->frame->format == AV_PIX_FMT_YUV420P || dec->frame->format == AV_PIX_FMT_YUVJ420P) {
        uint32_t w = out_frame->width;
        uint32_t h = out_frame->height;
        uint32_t cw = (w + 1) / 2;
        uint32_t ch = (h + 1) / 2;
        uint32_t uv_stride = cw * 2;
        size_t need = (size_t)uv_stride * (size_t)ch;
        if (need > dec->uv_scratch_cap) {
            uint8_t *next_buf = (uint8_t *)realloc(dec->uv_scratch, need);
            if (!next_buf) {
                set_err(err_buf, err_cap, "out of memory for NV12 UV interleave", 0);
                return FF_STATUS_ERR_RUNTIME;
            }
            dec->uv_scratch = next_buf;
            dec->uv_scratch_cap = need;
        }
        for (uint32_t row = 0; row < ch; ++row) {
            const uint8_t *u_row = dec->frame->data[1] + (size_t)row * (size_t)dec->frame->linesize[1];
            const uint8_t *v_row = dec->frame->data[2] + (size_t)row * (size_t)dec->frame->linesize[2];
            uint8_t *dst_uv = dec->uv_scratch + (size_t)row * (size_t)uv_stride;
            for (uint32_t col = 0; col < cw; ++col) {
                dst_uv[col * 2] = u_row[col];
                dst_uv[col * 2 + 1] = v_row[col];
            }
        }
        out_frame->is_d3d11 = 0;
        out_frame->y_plane = dec->frame->data[0];
        out_frame->uv_plane = dec->uv_scratch;
        out_frame->y_stride = (uint32_t)dec->frame->linesize[0];
        out_frame->uv_stride = uv_stride;
        return FF_STATUS_OK;
    }

    if (dec->frame->format == AV_PIX_FMT_YUV444P || dec->frame->format == AV_PIX_FMT_YUVJ444P) {
        out_frame->is_d3d11 = 0;
        out_frame->is_yuv444 = 1;
        out_frame->y_plane = dec->frame->data[0];
        out_frame->u_plane = dec->frame->data[1];
        out_frame->v_plane = dec->frame->data[2];
        out_frame->y_stride = (uint32_t)dec->frame->linesize[0];
        out_frame->u_stride = (uint32_t)dec->frame->linesize[1];
        out_frame->v_stride = (uint32_t)dec->frame->linesize[2];
        return FF_STATUS_OK;
    }

    set_err(err_buf, err_cap, "unexpected decoded pixel format from libavcodec", 0);
    return FF_STATUS_ERR_RUNTIME;
}

void ff_dec_flush(FfDecoder *dec) {
    if (dec) {
        if (dec->frame) {
            av_frame_unref(dec->frame);
        }
        if (dec->ctx) {
            avcodec_flush_buffers(dec->ctx);
        }
    }
}

void ff_dec_destroy(FfDecoder *dec) {
    if (!dec) {
        return;
    }
    if (dec->frame) {
        av_frame_free(&dec->frame);
    }
    if (dec->pkt) {
        av_packet_free(&dec->pkt);
    }
    if (dec->ctx) {
        avcodec_free_context(&dec->ctx);
    }
    if (dec->hw_dev_ref) {
        av_buffer_unref(&dec->hw_dev_ref);
    }
    if (dec->uv_scratch) {
        free(dec->uv_scratch);
    }
#ifdef _WIN32
    if (dec->d3d_mt) {
        ID3D10Multithread_Release(dec->d3d_mt);
    }
    if (dec->d3d_ctx) {
        ID3D11DeviceContext_Release(dec->d3d_ctx);
    }
    if (dec->d3d_dev) {
        ID3D11Device_Release(dec->d3d_dev);
    }
#endif
    free(dec);
}

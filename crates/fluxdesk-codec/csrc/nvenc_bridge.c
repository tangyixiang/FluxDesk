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

#ifdef _WIN32

#ifdef _MSC_VER
#pragma warning(push, 0)
#elif defined(__clang__)
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunused-variable"
#pragma clang diagnostic ignored "-Wunused-parameter"
#endif

#include <NVENC/nvEncodeAPI.h>

#ifdef _MSC_VER
#pragma warning(pop)
#elif defined(__clang__)
#pragma clang diagnostic pop
#endif

#endif /* _WIN32 */

#include "nvenc_bridge.h"

#ifdef _WIN32

/* {9B7E4E00-342C-4106-A19F-4F2704F689F0} */
static const GUID FLUXDESK_NVENC_IID_ID3D10Multithread = {
    0x9b7e4e00, 0x342c, 0x4106, { 0xa1, 0x9f, 0x4f, 0x27, 0x04, 0xf6, 0x89, 0xf0 }
};

typedef NVENCSTATUS (NVENCAPI *PFN_NvEncodeAPIGetMaxSupportedVersion)(uint32_t *version);
typedef NVENCSTATUS (NVENCAPI *PFN_NvEncodeAPICreateInstance)(NV_ENCODE_API_FUNCTION_LIST *functionList);

#define NVENC_REG_CACHE_SIZE 16

typedef struct NvencRegEntry {
    ID3D11Texture2D      *tex;
    NV_ENC_REGISTERED_PTR reg_ptr;
    uint64_t              last_used;
} NvencRegEntry;

struct NvencEncoder {
    int32_t              codec;
    uint32_t             width;
    uint32_t             height;
    uint32_t             fps;
    uint32_t             bitrate_bps;
    int32_t              is_p010;
    int32_t              is_yuv444;
    int32_t              variant;
    int32_t              rc_profile;
    int32_t              dyn_bitrate_supported;
    int32_t              zero_copy_disabled;
    uint32_t             driver_api_version;
    uint32_t             frame_idx;
    uint64_t             reg_clock;

    GUID                 encode_guid;
    GUID                 preset_guid;
    NV_ENC_BUFFER_FORMAT buffer_fmt;
    DXGI_FORMAT          expected_dxgi_fmt;

    HMODULE                      dll;
    NV_ENCODE_API_FUNCTION_LIST  api;
    void                        *session;
    NV_ENC_INITIALIZE_PARAMS     init_params;
    NV_ENC_CONFIG                enc_cfg;
    NV_ENC_OUTPUT_PTR            bitstream_buf;

    ID3D11Device                *d3d_dev;
    ID3D11DeviceContext         *d3d_ctx;
    ID3D10Multithread           *d3d_mt;

    NvencRegEntry                reg_cache[NVENC_REG_CACHE_SIZE];
    ID3D11Texture2D             *fallback_tex;
    NV_ENC_REGISTERED_PTR        fallback_reg;
};

static void set_nvenc_err(
    NvencEncoder *enc,
    char         *buf,
    size_t        cap,
    const char   *msg,
    NVENCSTATUS   st
) {
    if (!buf || cap == 0) {
        return;
    }
    const char *driver_detail = NULL;
    if (enc && enc->session && enc->api.nvEncGetLastErrorString) {
        driver_detail = enc->api.nvEncGetLastErrorString(enc->session);
        if (driver_detail && driver_detail[0] == '\0') {
            driver_detail = NULL;
        }
    }
    if (st != NV_ENC_SUCCESS && driver_detail) {
        snprintf(
            buf,
            cap,
            "%s (NVENCSTATUS=%d: %s)",
            msg ? msg : "NVENC error",
            (int)st,
            driver_detail
        );
    } else if (st != NV_ENC_SUCCESS) {
        snprintf(buf, cap, "%s (NVENCSTATUS=%d)", msg ? msg : "NVENC error", (int)st);
    } else {
        snprintf(buf, cap, "%s", msg ? msg : "NVENC error");
    }
    buf[cap - 1] = '\0';
}

static int nvenc_check_device_lost(ID3D11Device *dev) {
    if (!dev) {
        return 0;
    }
    return ID3D11Device_GetDeviceRemovedReason(dev) != S_OK;
}

static void nvenc_lock_d3d(ID3D10Multithread *mt) {
    if (mt) {
        ID3D10Multithread_Enter(mt);
    }
}

static void nvenc_unlock_d3d(ID3D10Multithread *mt) {
    if (mt) {
        ID3D10Multithread_Leave(mt);
    }
}

static int guid_equal(const GUID *a, const GUID *b) {
    return memcmp(a, b, sizeof(GUID)) == 0;
}

static uint32_t compute_vbv_bits(uint32_t target_bps, uint32_t fps, int32_t rc_profile) {
    /* Frame-proportional tight VBV bounds single scrolling P-frames so they drain within
       ~1-1.5 VSync intervals without tripping pacer backpressure:
       - Smooth: ~1.5 frames (~25 ms @ 60 fps)
       - Auto:   ~2.0 frames (~33 ms @ 60 fps)
       - Sharp:  ~3.2 frames (~53 ms @ 60 fps) */
    uint64_t safe_fps = fps > 0 ? (uint64_t)fps : 60ULL;
    uint64_t frame_bits = (uint64_t)target_bps / safe_fps;
    uint64_t vbv;
    if (rc_profile == NVENC_RC_PROFILE_SMOOTH) {
        vbv = (frame_bits * 3ULL) / 2ULL;
    } else if (rc_profile == NVENC_RC_PROFILE_SHARP) {
        vbv = (frame_bits * 16ULL) / 5ULL;
    } else {
        vbv = frame_bits * 2ULL;
    }
    if (vbv < 262144ULL) {
        vbv = 262144ULL;
    }
    if (vbv > 40000000ULL) {
        vbv = 40000000ULL;
    }
    return (uint32_t)vbv;
}

static void compute_qp_bounds(
    uint32_t  width,
    uint32_t  height,
    uint32_t  fps,
    uint32_t  target_bps,
    int32_t   rc_profile,
    uint32_t *out_init_qp,
    uint32_t *out_max_qp_p,
    uint32_t *out_max_qp_i
) {
    double px_per_sec = (double)width * (double)height * (double)(fps > 0 ? fps : 60);
    double bpp = px_per_sec > 0.0 ? ((double)target_bps / px_per_sec) : 0.1;
    uint32_t init_qp = (bpp >= 0.22) ? 16u : (bpp >= 0.14) ? 19u : (bpp >= 0.08) ? 23u : 26u;
    uint32_t max_qp_p;
    uint32_t max_qp_i;
    if (rc_profile == NVENC_RC_PROFILE_SMOOTH) {
        /* Allow brief scroll bursts to lift QP smoothly to preserve uniform 60fps pacing;
           IDLE_REFINE snaps stopped desktop text back to crisp QP within ~100ms. */
        max_qp_p = 44u;
        max_qp_i = 38u;
    } else if (rc_profile == NVENC_RC_PROFILE_SHARP) {
        max_qp_p = (bpp >= 0.14) ? 32u : 35u;
        max_qp_i = 30u;
    } else {
        max_qp_p = (bpp >= 0.22) ? 38u : 40u;
        max_qp_i = 35u;
    }
    *out_init_qp = init_qp;
    *out_max_qp_p = max_qp_p;
    *out_max_qp_i = max_qp_i;
}

static int nvenc_query_cap(NvencEncoder *enc, NV_ENC_CAPS cap, int *out_val) {
    NV_ENC_CAPS_PARAM p;
    memset(&p, 0, sizeof(p));
    p.version = NV_ENC_CAPS_PARAM_VER;
    p.capsToQuery = cap;
    int val = 0;
    NVENCSTATUS st = enc->api.nvEncGetEncodeCaps(enc->session, enc->encode_guid, &p, &val);
    if (st != NV_ENC_SUCCESS) {
        return 0;
    }
    if (out_val) {
        *out_val = val;
    }
    return 1;
}

static int nvenc_codec_supported(NvencEncoder *enc, const GUID *wanted) {
    uint32_t count = 0;
    if (enc->api.nvEncGetEncodeGUIDCount(enc->session, &count) != NV_ENC_SUCCESS || count == 0) {
        return 0;
    }
    GUID *guids = (GUID *)calloc(count, sizeof(GUID));
    if (!guids) {
        return 0;
    }
    uint32_t written = 0;
    int found = 0;
    if (enc->api.nvEncGetEncodeGUIDs(enc->session, guids, count, &written) == NV_ENC_SUCCESS) {
        for (uint32_t i = 0; i < written; ++i) {
            if (guid_equal(&guids[i], wanted)) {
                found = 1;
                break;
            }
        }
    }
    free(guids);
    return found;
}

static void apply_vui_parameters(
    NV_ENC_CONFIG_H264_VUI_PARAMETERS *vui,
    int32_t                            is_p010,
    int32_t                            is_yuv444
) {
    memset(vui, 0, sizeof(*vui));
    vui->videoSignalTypePresentFlag = 1;
    vui->videoFormat = 5; /* Unspecified */
    vui->colourDescriptionPresentFlag = 1;
    if (is_p010) {
        /* 10-bit HDR10 BT.2020 NCL + SMPTE ST 2084 PQ Limited Range */
        vui->videoFullRangeFlag = 0;
        vui->colourPrimaries = 9;
        vui->transferCharacteristics = 16;
        vui->colourMatrix = 9;
    } else {
        /* BT.709 Limited Range for NV12 4:2:0; Full Range for native YUV 4:4:4 BGRA */
        vui->videoFullRangeFlag = is_yuv444 ? 1u : 0u;
        vui->colourPrimaries = 1;
        vui->transferCharacteristics = 1;
        vui->colourMatrix = 1;
    }
}

static void populate_rc_params(
    NV_ENC_RC_PARAMS *rc,
    uint32_t          width,
    uint32_t          height,
    uint32_t          fps,
    uint32_t          target_bps,
    int32_t           rc_profile,
    int32_t           variant
) {
    uint32_t vbv_bits = compute_vbv_bits(target_bps, fps, rc_profile);

    rc->version = NV_ENC_RC_PARAMS_VER;
    rc->multiPass = NV_ENC_MULTI_PASS_DISABLED;
    rc->enableLookahead = 0;
    rc->lookaheadDepth = 0;
    rc->enableTemporalAQ = 0;
    rc->zeroReorderDelay = 1;
    rc->enableNonRefP = 0;
    rc->strictGOPTarget = 0;

    if (variant == 0) {
        uint32_t init_qp = 19;
        uint32_t max_qp_p = 40;
        uint32_t max_qp_i = 35;
        compute_qp_bounds(
            width,
            height,
            fps,
            target_bps,
            rc_profile,
            &init_qp,
            &max_qp_p,
            &max_qp_i
        );

        /* Low-latency CBR with enableFillerDataInsertion=0 emits tiny idle frames while
           strictly capping scrolling P-frame bursts within the tight VBV window. */
        rc->rateControlMode = NV_ENC_PARAMS_RC_CBR;
        rc->averageBitRate = target_bps;
        rc->maxBitRate = target_bps;
        rc->vbvBufferSize = vbv_bits;
        rc->vbvInitialDelay = vbv_bits;
        rc->enableAQ = 0;
        rc->aqStrength = 0;
        rc->enableMinQP = 1;
        rc->minQP.qpInterP = 10;
        rc->minQP.qpInterB = 10;
        rc->minQP.qpIntra = 10;
        rc->enableMaxQP = 1;
        rc->maxQP.qpInterP = max_qp_p;
        rc->maxQP.qpInterB = max_qp_p;
        rc->maxQP.qpIntra = max_qp_i;
        rc->enableInitialRCQP = 1;
        rc->initialRCQP.qpInterP = init_qp;
        rc->initialRCQP.qpInterB = init_qp;
        rc->initialRCQP.qpIntra = init_qp;
    } else {
        rc->rateControlMode = NV_ENC_PARAMS_RC_CBR;
        rc->averageBitRate = target_bps;
        rc->maxBitRate = target_bps;
        rc->vbvBufferSize = vbv_bits;
        rc->vbvInitialDelay = vbv_bits;
        rc->enableAQ = 0;
        rc->aqStrength = 0;
        rc->enableMinQP = 0;
        rc->enableMaxQP = 0;
        rc->enableInitialRCQP = 0;
    }
}

static NVENCSTATUS build_and_init_session_config(
    NvencEncoder         *enc,
    const NvencEncConfig *cfg,
    int32_t               variant
) {
    uint32_t fps = cfg->fps > 0 ? cfg->fps : 60;
    uint32_t target_bps = cfg->bitrate_bps >= 250000 ? cfg->bitrate_bps : 250000;
    double px_per_sec = (double)cfg->width * (double)cfg->height * (double)fps;
    int high_throughput = (px_per_sec >= 240000000.0);

    /* Use P2 for <=1440p and P1 for >=4K ultra-low-latency encoding to trim GPU encode time
       on older architectures (e.g. Pascal) without sacrificing desktop text clarity. */
    GUID preset_guid = (variant == 0 && !high_throughput)
        ? NV_ENC_PRESET_P2_GUID
        : NV_ENC_PRESET_P1_GUID;

    NV_ENC_PRESET_CONFIG preset_cfg;
    memset(&preset_cfg, 0, sizeof(preset_cfg));
    preset_cfg.version = NV_ENC_PRESET_CONFIG_VER;
    preset_cfg.presetCfg.version = NV_ENC_CONFIG_VER;

    NVENCSTATUS st = NV_ENC_ERR_GENERIC;
    if (enc->api.nvEncGetEncodePresetConfigEx) {
        st = enc->api.nvEncGetEncodePresetConfigEx(
            enc->session,
            enc->encode_guid,
            preset_guid,
            NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            &preset_cfg
        );
    }
    if (st != NV_ENC_SUCCESS && enc->api.nvEncGetEncodePresetConfig) {
        st = enc->api.nvEncGetEncodePresetConfig(
            enc->session,
            enc->encode_guid,
            preset_guid,
            &preset_cfg
        );
    }
    if (st != NV_ENC_SUCCESS) {
        return st;
    }

    enc->preset_guid = preset_guid;
    enc->enc_cfg = preset_cfg.presetCfg;
    enc->enc_cfg.version = NV_ENC_CONFIG_VER;
    enc->enc_cfg.gopLength = NVENC_INFINITE_GOPLENGTH;
    enc->enc_cfg.frameIntervalP = 1; /* IPPP only, zero B-frames */
    enc->enc_cfg.frameFieldMode = NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;

    populate_rc_params(
        &enc->enc_cfg.rcParams,
        cfg->width,
        cfg->height,
        fps,
        target_bps,
        enc->rc_profile,
        variant
    );

    if (cfg->codec == NVENC_BRIDGE_CODEC_HEVC) {
        NV_ENC_CONFIG_HEVC *hevc = &enc->enc_cfg.encodeCodecConfig.hevcConfig;
        if (cfg->is_yuv444) {
            enc->enc_cfg.profileGUID = NV_ENC_HEVC_PROFILE_FREXT_GUID;
        } else if (cfg->is_p010) {
            enc->enc_cfg.profileGUID = NV_ENC_HEVC_PROFILE_MAIN10_GUID;
        } else {
            enc->enc_cfg.profileGUID = NV_ENC_HEVC_PROFILE_MAIN_GUID;
        }
        hevc->level = NV_ENC_LEVEL_AUTOSELECT;
        hevc->tier = NV_ENC_TIER_HEVC_MAIN;
        hevc->idrPeriod = NVENC_INFINITE_GOPLENGTH;
        hevc->repeatSPSPPS = 1;
        hevc->disableSPSPPS = 0;
        hevc->outputAUD = 0;
        hevc->outputBufferingPeriodSEI = 0;
        hevc->outputPictureTimingSEI = 0;
        hevc->enableFillerDataInsertion = 0;
        hevc->chromaFormatIDC = cfg->is_yuv444 ? 3u : 1u;
        hevc->pixelBitDepthMinus8 = cfg->is_p010 ? 2u : 0u;
        hevc->maxNumRefFramesInDPB = 1;
        /* Split YUV 4:4:4 frames into independent slices so FFmpeg FF_THREAD_SLICE software
           decoders can parallelize across CPU cores with zero added frame-buffering latency. */
        if (cfg->is_yuv444 && variant == 0) {
            hevc->sliceMode = 3;
            hevc->sliceModeData = (cfg->width >= 2560) ? 8u : 4u;
        } else {
            hevc->sliceMode = 0;
            hevc->sliceModeData = 0;
        }
        apply_vui_parameters(&hevc->hevcVUIParameters, cfg->is_p010, cfg->is_yuv444);
    } else {
        NV_ENC_CONFIG_H264 *h264 = &enc->enc_cfg.encodeCodecConfig.h264Config;
        enc->enc_cfg.profileGUID = cfg->is_yuv444
            ? NV_ENC_H264_PROFILE_HIGH_444_GUID
            : NV_ENC_H264_PROFILE_HIGH_GUID;
        h264->level = NV_ENC_LEVEL_AUTOSELECT;
        h264->idrPeriod = NVENC_INFINITE_GOPLENGTH;
        h264->repeatSPSPPS = 1;
        h264->disableSPSPPS = 0;
        h264->outputAUD = 0;
        h264->outputBufferingPeriodSEI = 0;
        h264->outputPictureTimingSEI = 0;
        h264->enableFillerDataInsertion = 0;
        h264->chromaFormatIDC = cfg->is_yuv444 ? 3u : 1u;
        h264->separateColourPlaneFlag = 0;
        h264->maxNumRefFrames = 1;
        if (cfg->is_yuv444 && variant == 0) {
            h264->sliceMode = 3;
            h264->sliceModeData = (cfg->width >= 2560) ? 8u : 4u;
        } else {
            h264->sliceMode = 0;
            h264->sliceModeData = 0;
        }
        h264->entropyCodingMode = NV_ENC_H264_ENTROPY_CODING_MODE_CABAC;
        apply_vui_parameters(&h264->h264VUIParameters, 0, cfg->is_yuv444);
    }

    memset(&enc->init_params, 0, sizeof(enc->init_params));
    enc->init_params.version = NV_ENC_INITIALIZE_PARAMS_VER;
    enc->init_params.encodeGUID = enc->encode_guid;
    enc->init_params.presetGUID = enc->preset_guid;
    enc->init_params.encodeWidth = cfg->width;
    enc->init_params.encodeHeight = cfg->height;
    enc->init_params.darWidth = cfg->width;
    enc->init_params.darHeight = cfg->height;
    enc->init_params.frameRateNum = fps;
    enc->init_params.frameRateDen = 1;
    enc->init_params.enableEncodeAsync = 0;
    enc->init_params.enablePTD = 1;
    enc->init_params.encodeConfig = &enc->enc_cfg;
    enc->init_params.maxEncodeWidth = cfg->width;
    enc->init_params.maxEncodeHeight = cfg->height;
    enc->init_params.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;

    return enc->api.nvEncInitializeEncoder(enc->session, &enc->init_params);
}

static void release_reg_cache(NvencEncoder *enc) {
    for (int i = 0; i < NVENC_REG_CACHE_SIZE; ++i) {
        if (enc->reg_cache[i].reg_ptr && enc->session && enc->api.nvEncUnregisterResource) {
            (void)enc->api.nvEncUnregisterResource(enc->session, enc->reg_cache[i].reg_ptr);
        }
        if (enc->reg_cache[i].tex) {
            ID3D11Texture2D_Release(enc->reg_cache[i].tex);
        }
        enc->reg_cache[i].tex = NULL;
        enc->reg_cache[i].reg_ptr = NULL;
        enc->reg_cache[i].last_used = 0;
    }
    if (enc->fallback_reg && enc->session && enc->api.nvEncUnregisterResource) {
        (void)enc->api.nvEncUnregisterResource(enc->session, enc->fallback_reg);
        enc->fallback_reg = NULL;
    }
    if (enc->fallback_tex) {
        ID3D11Texture2D_Release(enc->fallback_tex);
        enc->fallback_tex = NULL;
    }
}

static NVENCSTATUS register_d3d11_texture(
    NvencEncoder          *enc,
    ID3D11Texture2D       *tex,
    NV_ENC_REGISTERED_PTR *out_reg
) {
    NV_ENC_REGISTER_RESOURCE reg;
    memset(&reg, 0, sizeof(reg));
    reg.version = NV_ENC_REGISTER_RESOURCE_VER;
    reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
    reg.width = enc->width;
    reg.height = enc->height;
    reg.pitch = 0; /* Must be 0 for DirectX resources */
    reg.subResourceIndex = 0;
    reg.resourceToRegister = (void *)tex;
    reg.bufferFormat = enc->buffer_fmt;
    reg.bufferUsage = NV_ENC_INPUT_IMAGE;

    NVENCSTATUS st = enc->api.nvEncRegisterResource(enc->session, &reg);
    if (st == NV_ENC_SUCCESS) {
        *out_reg = reg.registeredResource;
    }
    return st;
}

static int ensure_fallback_texture(
    NvencEncoder *enc,
    char         *err_buf,
    size_t        err_cap
) {
    if (enc->fallback_tex && enc->fallback_reg) {
        return NVENC_BRIDGE_OK;
    }

    D3D11_TEXTURE2D_DESC desc;
    memset(&desc, 0, sizeof(desc));
    desc.Width = enc->width;
    desc.Height = enc->height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = enc->expected_dxgi_fmt;
    desc.SampleDesc.Count = 1;
    desc.SampleDesc.Quality = 0;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    desc.CPUAccessFlags = 0;
    desc.MiscFlags = 0;

    HRESULT hr = ID3D11Device_CreateTexture2D(enc->d3d_dev, &desc, NULL, &enc->fallback_tex);
    if (FAILED(hr) || !enc->fallback_tex) {
        /* Retry with SHADER_RESOURCE only if RTV is unsupported for the format on older drivers. */
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        hr = ID3D11Device_CreateTexture2D(enc->d3d_dev, &desc, NULL, &enc->fallback_tex);
    }
    if (FAILED(hr) || !enc->fallback_tex) {
        set_nvenc_err(enc, err_buf, err_cap, "CreateTexture2D for NVENC fallback surface failed", NV_ENC_SUCCESS);
        return nvenc_check_device_lost(enc->d3d_dev) ? NVENC_BRIDGE_ERR_DEVICE_LOST : NVENC_BRIDGE_ERR_RUNTIME;
    }

    NVENCSTATUS st = register_d3d11_texture(enc, enc->fallback_tex, &enc->fallback_reg);
    if (st != NV_ENC_SUCCESS) {
        ID3D11Texture2D_Release(enc->fallback_tex);
        enc->fallback_tex = NULL;
        set_nvenc_err(enc, err_buf, err_cap, "nvEncRegisterResource(fallback) failed", st);
        return (st == NV_ENC_ERR_DEVICE_NOT_EXIST || nvenc_check_device_lost(enc->d3d_dev))
            ? NVENC_BRIDGE_ERR_DEVICE_LOST
            : NVENC_BRIDGE_ERR_RUNTIME;
    }
    return NVENC_BRIDGE_OK;
}

static int acquire_registered_resource(
    NvencEncoder          *enc,
    ID3D11Texture2D       *in_tex,
    NV_ENC_REGISTERED_PTR *out_reg,
    char                  *err_buf,
    size_t                 err_cap
) {
    if (!enc->zero_copy_disabled) {
        D3D11_TEXTURE2D_DESC desc;
        ID3D11Texture2D_GetDesc(in_tex, &desc);
        if (desc.Width == enc->width
            && desc.Height == enc->height
            && desc.Format == enc->expected_dxgi_fmt) {
            /* Fast path: hit existing cached registration (pinned via AddRef). */
            int free_slot = -1;
            int lru_slot = 0;
            uint64_t lru_clock = UINT64_MAX;
            for (int i = 0; i < NVENC_REG_CACHE_SIZE; ++i) {
                if (enc->reg_cache[i].tex == in_tex && enc->reg_cache[i].reg_ptr) {
                    enc->reg_cache[i].last_used = ++enc->reg_clock;
                    *out_reg = enc->reg_cache[i].reg_ptr;
                    return NVENC_BRIDGE_OK;
                }
                if (!enc->reg_cache[i].tex && free_slot < 0) {
                    free_slot = i;
                }
                if (enc->reg_cache[i].last_used < lru_clock) {
                    lru_clock = enc->reg_cache[i].last_used;
                    lru_slot = i;
                }
            }

            NV_ENC_REGISTERED_PTR reg_ptr = NULL;
            NVENCSTATUS st = register_d3d11_texture(enc, in_tex, &reg_ptr);
            if (st == NV_ENC_SUCCESS && reg_ptr) {
                int slot = (free_slot >= 0) ? free_slot : lru_slot;
                if (enc->reg_cache[slot].reg_ptr) {
                    (void)enc->api.nvEncUnregisterResource(enc->session, enc->reg_cache[slot].reg_ptr);
                }
                if (enc->reg_cache[slot].tex) {
                    ID3D11Texture2D_Release(enc->reg_cache[slot].tex);
                }
                ID3D11Texture2D_AddRef(in_tex);
                enc->reg_cache[slot].tex = in_tex;
                enc->reg_cache[slot].reg_ptr = reg_ptr;
                enc->reg_cache[slot].last_used = ++enc->reg_clock;
                *out_reg = reg_ptr;
                return NVENC_BRIDGE_OK;
            }
            if (st == NV_ENC_ERR_DEVICE_NOT_EXIST || nvenc_check_device_lost(enc->d3d_dev)) {
                set_nvenc_err(enc, err_buf, err_cap, "GPU device lost during nvEncRegisterResource", st);
                return NVENC_BRIDGE_ERR_DEVICE_LOST;
            }
        }
        /* Direct registration unsupported for this texture layout/flags; switch to internal D3D11 copy. */
        enc->zero_copy_disabled = 1;
    }

    int rc = ensure_fallback_texture(enc, err_buf, err_cap);
    if (rc != NVENC_BRIDGE_OK) {
        return rc;
    }
    D3D11_BOX box;
    box.left = 0;
    box.top = 0;
    box.front = 0;
    box.right = enc->width;
    box.bottom = enc->height;
    box.back = 1;
    ID3D11DeviceContext_CopySubresourceRegion(
        enc->d3d_ctx,
        (ID3D11Resource *)enc->fallback_tex,
        0,
        0,
        0,
        0,
        (ID3D11Resource *)in_tex,
        0,
        &box
    );
    *out_reg = enc->fallback_reg;
    return NVENC_BRIDGE_OK;
}

int nvenc_enc_create(
    const NvencEncConfig *cfg,
    NvencEncoder        **out_enc,
    uint32_t             *out_driver_api_version,
    char                 *err_buf,
    size_t                err_cap
) {
    if (!cfg || !out_enc || !cfg->d3d11_device) {
        set_nvenc_err(NULL, err_buf, err_cap, "invalid arguments to nvenc_enc_create", NV_ENC_SUCCESS);
        return NVENC_BRIDGE_ERR_INIT;
    }
    *out_enc = NULL;
    if (out_driver_api_version) {
        *out_driver_api_version = 0;
    }
    if (cfg->codec != NVENC_BRIDGE_CODEC_H264 && cfg->codec != NVENC_BRIDGE_CODEC_HEVC) {
        set_nvenc_err(NULL, err_buf, err_cap, "native NVENC only supports H.264 and HEVC", NV_ENC_SUCCESS);
        return NVENC_BRIDGE_ERR_INIT;
    }
    if (cfg->is_p010 && cfg->codec != NVENC_BRIDGE_CODEC_HEVC) {
        set_nvenc_err(NULL, err_buf, err_cap, "10-bit P010 input requires HEVC", NV_ENC_SUCCESS);
        return NVENC_BRIDGE_ERR_INIT;
    }
    if (cfg->is_p010 && cfg->is_yuv444) {
        set_nvenc_err(NULL, err_buf, err_cap, "simultaneous P010 and YUV444 is unsupported", NV_ENC_SUCCESS);
        return NVENC_BRIDGE_ERR_INIT;
    }

    NvencEncoder *enc = (NvencEncoder *)calloc(1, sizeof(NvencEncoder));
    if (!enc) {
        set_nvenc_err(NULL, err_buf, err_cap, "out of memory allocating NvencEncoder", NV_ENC_SUCCESS);
        return NVENC_BRIDGE_ERR_INIT;
    }
    enc->codec = cfg->codec;
    enc->width = cfg->width;
    enc->height = cfg->height;
    enc->fps = cfg->fps > 0 ? cfg->fps : 60;
    enc->bitrate_bps = cfg->bitrate_bps >= 250000 ? cfg->bitrate_bps : 250000;
    enc->is_p010 = cfg->is_p010 ? 1 : 0;
    enc->is_yuv444 = cfg->is_yuv444 ? 1 : 0;
    enc->encode_guid = (cfg->codec == NVENC_BRIDGE_CODEC_HEVC)
        ? NV_ENC_CODEC_HEVC_GUID
        : NV_ENC_CODEC_H264_GUID;

    if (enc->is_yuv444) {
        enc->buffer_fmt = NV_ENC_BUFFER_FORMAT_ARGB;
        enc->expected_dxgi_fmt = DXGI_FORMAT_B8G8R8A8_UNORM;
    } else if (enc->is_p010) {
        enc->buffer_fmt = NV_ENC_BUFFER_FORMAT_YUV420_10BIT;
        enc->expected_dxgi_fmt = DXGI_FORMAT_P010;
    } else {
        enc->buffer_fmt = NV_ENC_BUFFER_FORMAT_NV12;
        enc->expected_dxgi_fmt = DXGI_FORMAT_NV12;
    }

    enc->dll = LoadLibraryW(L"nvEncodeAPI64.dll");
    if (!enc->dll) {
        enc->dll = LoadLibraryW(L"nvEncodeAPI.dll");
    }
    if (!enc->dll) {
        set_nvenc_err(NULL, err_buf, err_cap, "nvEncodeAPI64.dll not found", NV_ENC_SUCCESS);
        nvenc_enc_destroy(enc);
        return NVENC_BRIDGE_ERR_INIT;
    }

    PFN_NvEncodeAPIGetMaxSupportedVersion get_max_ver =
        (PFN_NvEncodeAPIGetMaxSupportedVersion)(void *)GetProcAddress(enc->dll, "NvEncodeAPIGetMaxSupportedVersion");
    PFN_NvEncodeAPICreateInstance create_instance =
        (PFN_NvEncodeAPICreateInstance)(void *)GetProcAddress(enc->dll, "NvEncodeAPICreateInstance");
    if (!get_max_ver || !create_instance) {
        set_nvenc_err(NULL, err_buf, err_cap, "nvEncodeAPI entry points missing", NV_ENC_SUCCESS);
        nvenc_enc_destroy(enc);
        return NVENC_BRIDGE_ERR_INIT;
    }

    uint32_t raw_driver_ver = 0;
    NVENCSTATUS st = get_max_ver(&raw_driver_ver);
    if (st != NV_ENC_SUCCESS) {
        set_nvenc_err(NULL, err_buf, err_cap, "NvEncodeAPIGetMaxSupportedVersion failed", st);
        nvenc_enc_destroy(enc);
        return NVENC_BRIDGE_ERR_INIT;
    }
    uint32_t drv_major = raw_driver_ver >> 4;
    uint32_t drv_minor = raw_driver_ver & 0xFu;
    if (drv_major < NVENCAPI_MAJOR_VERSION
        || (drv_major == NVENCAPI_MAJOR_VERSION && drv_minor < NVENCAPI_MINOR_VERSION)) {
        snprintf(
            err_buf,
            err_cap,
            "NVIDIA driver NVENC API %u.%u is older than required %u.%u",
            drv_major,
            drv_minor,
            (unsigned)NVENCAPI_MAJOR_VERSION,
            (unsigned)NVENCAPI_MINOR_VERSION
        );
        if (err_cap > 0) {
            err_buf[err_cap - 1] = '\0';
        }
        nvenc_enc_destroy(enc);
        return NVENC_BRIDGE_ERR_INIT;
    }
    enc->driver_api_version = (drv_major << 16) | drv_minor;

    enc->api.version = NV_ENCODE_API_FUNCTION_LIST_VER;
    st = create_instance(&enc->api);
    if (st != NV_ENC_SUCCESS || !enc->api.nvEncOpenEncodeSessionEx) {
        set_nvenc_err(NULL, err_buf, err_cap, "NvEncodeAPICreateInstance failed", st);
        nvenc_enc_destroy(enc);
        return NVENC_BRIDGE_ERR_INIT;
    }

    enc->d3d_dev = (ID3D11Device *)cfg->d3d11_device;
    ID3D11Device_AddRef(enc->d3d_dev);
    ID3D11Device_GetImmediateContext(enc->d3d_dev, &enc->d3d_ctx);
    if (ID3D11Device_QueryInterface(
            enc->d3d_dev,
            &FLUXDESK_NVENC_IID_ID3D10Multithread,
            (void **)&enc->d3d_mt
        ) == S_OK && enc->d3d_mt) {
        ID3D10Multithread_SetMultithreadProtected(enc->d3d_mt, TRUE);
    }

    nvenc_lock_d3d(enc->d3d_mt);

    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_params;
    memset(&open_params, 0, sizeof(open_params));
    open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
    open_params.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
    open_params.device = (void *)enc->d3d_dev;
    open_params.apiVersion = NVENCAPI_VERSION;

    st = enc->api.nvEncOpenEncodeSessionEx(&open_params, &enc->session);
    if (st != NV_ENC_SUCCESS || !enc->session) {
        nvenc_unlock_d3d(enc->d3d_mt);
        set_nvenc_err(enc, err_buf, err_cap, "nvEncOpenEncodeSessionEx(D3D11) failed", st);
        nvenc_enc_destroy(enc);
        return NVENC_BRIDGE_ERR_INIT;
    }

    if (!nvenc_codec_supported(enc, &enc->encode_guid)) {
        nvenc_unlock_d3d(enc->d3d_mt);
        set_nvenc_err(enc, err_buf, err_cap, "requested codec GUID not supported by this NVIDIA GPU", NV_ENC_SUCCESS);
        nvenc_enc_destroy(enc);
        return NVENC_BRIDGE_ERR_INIT;
    }

    int max_w = 0, max_h = 0, min_w = 0, min_h = 0;
    if (nvenc_query_cap(enc, NV_ENC_CAPS_WIDTH_MAX, &max_w)
        && nvenc_query_cap(enc, NV_ENC_CAPS_HEIGHT_MAX, &max_h)) {
        if ((max_w > 0 && cfg->width > (uint32_t)max_w)
            || (max_h > 0 && cfg->height > (uint32_t)max_h)) {
            nvenc_unlock_d3d(enc->d3d_mt);
            snprintf(
                err_buf,
                err_cap,
                "resolution %ux%u exceeds NVENC hardware max %dx%d",
                cfg->width,
                cfg->height,
                max_w,
                max_h
            );
            if (err_cap > 0) {
                err_buf[err_cap - 1] = '\0';
            }
            nvenc_enc_destroy(enc);
            return NVENC_BRIDGE_ERR_UNSUPPORTED_RES;
        }
    }
    if (nvenc_query_cap(enc, NV_ENC_CAPS_WIDTH_MIN, &min_w)
        && nvenc_query_cap(enc, NV_ENC_CAPS_HEIGHT_MIN, &min_h)) {
        if ((min_w > 0 && cfg->width < (uint32_t)min_w)
            || (min_h > 0 && cfg->height < (uint32_t)min_h)) {
            nvenc_unlock_d3d(enc->d3d_mt);
            set_nvenc_err(enc, err_buf, err_cap, "resolution below NVENC hardware minimum", NV_ENC_SUCCESS);
            nvenc_enc_destroy(enc);
            return NVENC_BRIDGE_ERR_UNSUPPORTED_RES;
        }
    }

    if (enc->is_p010) {
        int has_10bit = 0;
        if (!nvenc_query_cap(enc, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE, &has_10bit) || !has_10bit) {
            nvenc_unlock_d3d(enc->d3d_mt);
            set_nvenc_err(enc, err_buf, err_cap, "10-bit HEVC encode not supported by this NVIDIA GPU", NV_ENC_SUCCESS);
            nvenc_enc_destroy(enc);
            return NVENC_BRIDGE_ERR_INIT;
        }
    }
    if (enc->is_yuv444) {
        int has_444 = 0;
        if (!nvenc_query_cap(enc, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE, &has_444) || !has_444) {
            nvenc_unlock_d3d(enc->d3d_mt);
            set_nvenc_err(enc, err_buf, err_cap, "YUV444 encode not supported by this NVIDIA GPU", NV_ENC_SUCCESS);
            nvenc_enc_destroy(enc);
            return NVENC_BRIDGE_ERR_INIT;
        }
    }

    int dyn_rc = 0;
    if (nvenc_query_cap(enc, NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE, &dyn_rc)) {
        enc->dyn_bitrate_supported = dyn_rc ? 1 : 0;
    } else {
        enc->dyn_bitrate_supported = 1;
    }

    NVENCSTATUS init_st = NV_ENC_ERR_GENERIC;
    for (int32_t variant = 0; variant < 2; ++variant) {
        init_st = build_and_init_session_config(enc, cfg, variant);
        if (init_st == NV_ENC_SUCCESS) {
            enc->variant = variant;
            break;
        }
        if (init_st == NV_ENC_ERR_DEVICE_NOT_EXIST) {
            break;
        }
    }
    if (init_st != NV_ENC_SUCCESS) {
        int dev_lost = (init_st == NV_ENC_ERR_DEVICE_NOT_EXIST || nvenc_check_device_lost(enc->d3d_dev));
        nvenc_unlock_d3d(enc->d3d_mt);
        set_nvenc_err(enc, err_buf, err_cap, "nvEncInitializeEncoder failed", init_st);
        nvenc_enc_destroy(enc);
        return dev_lost ? NVENC_BRIDGE_ERR_DEVICE_LOST : NVENC_BRIDGE_ERR_INIT;
    }

    NV_ENC_CREATE_BITSTREAM_BUFFER bs;
    memset(&bs, 0, sizeof(bs));
    bs.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
    st = enc->api.nvEncCreateBitstreamBuffer(enc->session, &bs);
    if (st != NV_ENC_SUCCESS || !bs.bitstreamBuffer) {
        nvenc_unlock_d3d(enc->d3d_mt);
        set_nvenc_err(enc, err_buf, err_cap, "nvEncCreateBitstreamBuffer failed", st);
        nvenc_enc_destroy(enc);
        return NVENC_BRIDGE_ERR_INIT;
    }
    enc->bitstream_buf = bs.bitstreamBuffer;

    nvenc_unlock_d3d(enc->d3d_mt);

    if (out_driver_api_version) {
        *out_driver_api_version = enc->driver_api_version;
    }
    *out_enc = enc;
    return NVENC_BRIDGE_OK;
}

int nvenc_enc_encode_d3d11(
    NvencEncoder   *enc,
    void           *d3d11_texture,
    int64_t         pts_us,
    int32_t         force_idr,
    NvencEncPacket *out_pkt,
    char           *err_buf,
    size_t          err_cap
) {
    if (!enc || !enc->session || !d3d11_texture || !out_pkt) {
        set_nvenc_err(enc, err_buf, err_cap, "invalid arguments to nvenc_enc_encode_d3d11", NV_ENC_SUCCESS);
        return NVENC_BRIDGE_ERR_RUNTIME;
    }
    memset(out_pkt, 0, sizeof(*out_pkt));

    if (nvenc_check_device_lost(enc->d3d_dev)) {
        set_nvenc_err(enc, err_buf, err_cap, "D3D11 device removed before NVENC encode", NV_ENC_SUCCESS);
        return NVENC_BRIDGE_ERR_DEVICE_LOST;
    }

    nvenc_lock_d3d(enc->d3d_mt);

    NV_ENC_REGISTERED_PTR reg_ptr = NULL;
    int reg_rc = acquire_registered_resource(
        enc,
        (ID3D11Texture2D *)d3d11_texture,
        &reg_ptr,
        err_buf,
        err_cap
    );
    if (reg_rc != NVENC_BRIDGE_OK) {
        nvenc_unlock_d3d(enc->d3d_mt);
        return reg_rc;
    }

    NV_ENC_MAP_INPUT_RESOURCE map;
    memset(&map, 0, sizeof(map));
    map.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
    map.registeredResource = reg_ptr;
    NVENCSTATUS st = enc->api.nvEncMapInputResource(enc->session, &map);
    if (st != NV_ENC_SUCCESS || !map.mappedResource) {
        nvenc_unlock_d3d(enc->d3d_mt);
        set_nvenc_err(enc, err_buf, err_cap, "nvEncMapInputResource failed", st);
        return (st == NV_ENC_ERR_DEVICE_NOT_EXIST || nvenc_check_device_lost(enc->d3d_dev))
            ? NVENC_BRIDGE_ERR_DEVICE_LOST
            : NVENC_BRIDGE_ERR_RUNTIME;
    }

    NV_ENC_PIC_PARAMS pic;
    memset(&pic, 0, sizeof(pic));
    pic.version = NV_ENC_PIC_PARAMS_VER;
    pic.inputWidth = enc->width;
    pic.inputHeight = enc->height;
    pic.inputPitch = enc->width;
    pic.inputBuffer = map.mappedResource;
    pic.outputBitstream = enc->bitstream_buf;
    pic.bufferFmt = map.mappedBufferFmt;
    pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
    pic.inputTimeStamp = (uint64_t)(pts_us >= 0 ? pts_us : 0);
    pic.frameIdx = enc->frame_idx++;
    if (force_idr) {
        pic.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
    }

    st = enc->api.nvEncEncodePicture(enc->session, &pic);
    if (st == NV_ENC_ERR_NEED_MORE_INPUT) {
        (void)enc->api.nvEncUnmapInputResource(enc->session, map.mappedResource);
        nvenc_unlock_d3d(enc->d3d_mt);
        return NVENC_BRIDGE_NEED_MORE_INPUT;
    }
    if (st != NV_ENC_SUCCESS) {
        (void)enc->api.nvEncUnmapInputResource(enc->session, map.mappedResource);
        nvenc_unlock_d3d(enc->d3d_mt);
        set_nvenc_err(enc, err_buf, err_cap, "nvEncEncodePicture failed", st);
        return (st == NV_ENC_ERR_DEVICE_NOT_EXIST || nvenc_check_device_lost(enc->d3d_dev))
            ? NVENC_BRIDGE_ERR_DEVICE_LOST
            : NVENC_BRIDGE_ERR_RUNTIME;
    }

    NV_ENC_LOCK_BITSTREAM lock;
    memset(&lock, 0, sizeof(lock));
    lock.version = NV_ENC_LOCK_BITSTREAM_VER;
    lock.outputBitstream = enc->bitstream_buf;
    st = enc->api.nvEncLockBitstream(enc->session, &lock);
    if (st != NV_ENC_SUCCESS) {
        (void)enc->api.nvEncUnmapInputResource(enc->session, map.mappedResource);
        nvenc_unlock_d3d(enc->d3d_mt);
        set_nvenc_err(enc, err_buf, err_cap, "nvEncLockBitstream failed", st);
        return (st == NV_ENC_ERR_DEVICE_NOT_EXIST || nvenc_check_device_lost(enc->d3d_dev))
            ? NVENC_BRIDGE_ERR_DEVICE_LOST
            : NVENC_BRIDGE_ERR_RUNTIME;
    }

    int ret_rc = NVENC_BRIDGE_NEED_MORE_INPUT;
    if (lock.bitstreamBufferPtr && lock.bitstreamSizeInBytes > 0) {
        uint8_t *copy = (uint8_t *)malloc(lock.bitstreamSizeInBytes);
        if (!copy) {
            (void)enc->api.nvEncUnlockBitstream(enc->session, enc->bitstream_buf);
            (void)enc->api.nvEncUnmapInputResource(enc->session, map.mappedResource);
            nvenc_unlock_d3d(enc->d3d_mt);
            set_nvenc_err(enc, err_buf, err_cap, "out of memory copying NVENC bitstream", NV_ENC_SUCCESS);
            return NVENC_BRIDGE_ERR_RUNTIME;
        }
        memcpy(copy, lock.bitstreamBufferPtr, lock.bitstreamSizeInBytes);
        out_pkt->data = copy;
        out_pkt->size = (size_t)lock.bitstreamSizeInBytes;
        out_pkt->pts_us = (int64_t)lock.outputTimeStamp;
        out_pkt->is_keyframe =
            (lock.pictureType == NV_ENC_PIC_TYPE_IDR || lock.pictureType == NV_ENC_PIC_TYPE_I)
                ? 1
                : 0;
        ret_rc = NVENC_BRIDGE_OK;
    }

    (void)enc->api.nvEncUnlockBitstream(enc->session, enc->bitstream_buf);
    (void)enc->api.nvEncUnmapInputResource(enc->session, map.mappedResource);
    nvenc_unlock_d3d(enc->d3d_mt);
    return ret_rc;
}

static int nvenc_apply_live_rc(
    NvencEncoder *enc,
    uint32_t      next_bps,
    uint32_t      next_fps,
    int32_t       next_profile,
    char         *err_buf,
    size_t        err_cap
) {
    NV_ENC_CONFIG prev_cfg = enc->enc_cfg;
    NV_ENC_INITIALIZE_PARAMS prev_init = enc->init_params;

    /* Only update live-reconfigurable RC fields without toggling AQ/QP enable flags so
       nvEncReconfigureEncoder succeeds in-place with resetEncoder=0 and forceIDR=0. */
    uint32_t vbv_bits = compute_vbv_bits(next_bps, next_fps, next_profile);
    enc->enc_cfg.rcParams.averageBitRate = next_bps;
    enc->enc_cfg.rcParams.maxBitRate = next_bps;
    enc->enc_cfg.rcParams.vbvBufferSize = vbv_bits;
    enc->enc_cfg.rcParams.vbvInitialDelay = vbv_bits;
    if (enc->enc_cfg.rcParams.enableMaxQP) {
        uint32_t init_qp = 19;
        uint32_t max_qp_p = 40;
        uint32_t max_qp_i = 35;
        compute_qp_bounds(
            enc->width,
            enc->height,
            next_fps,
            next_bps,
            next_profile,
            &init_qp,
            &max_qp_p,
            &max_qp_i
        );
        enc->enc_cfg.rcParams.maxQP.qpInterP = max_qp_p;
        enc->enc_cfg.rcParams.maxQP.qpInterB = max_qp_p;
        enc->enc_cfg.rcParams.maxQP.qpIntra = max_qp_i;
    }
    enc->init_params.frameRateNum = next_fps;
    enc->init_params.frameRateDen = 1;
    enc->init_params.encodeConfig = &enc->enc_cfg;

    NV_ENC_RECONFIGURE_PARAMS reconf;
    memset(&reconf, 0, sizeof(reconf));
    reconf.version = NV_ENC_RECONFIGURE_PARAMS_VER;
    reconf.reInitEncodeParams = enc->init_params;
    reconf.reInitEncodeParams.encodeConfig = &enc->enc_cfg;
    reconf.resetEncoder = 0;
    reconf.forceIDR = 0;

    nvenc_lock_d3d(enc->d3d_mt);
    NVENCSTATUS st = enc->api.nvEncReconfigureEncoder(enc->session, &reconf);
    if (st != NV_ENC_SUCCESS && next_fps != enc->fps) {
        /* Some older NVIDIA drivers reject live frameRateNum change alongside bitrate change;
           retry bitrate-only reconfigure while keeping the session's original frameRateNum. */
        enc->init_params.frameRateNum = prev_init.frameRateNum;
        reconf.reInitEncodeParams = enc->init_params;
        reconf.reInitEncodeParams.encodeConfig = &enc->enc_cfg;
        st = enc->api.nvEncReconfigureEncoder(enc->session, &reconf);
        if (st == NV_ENC_SUCCESS) {
            next_fps = enc->fps;
        }
    }
    nvenc_unlock_d3d(enc->d3d_mt);

    if (st != NV_ENC_SUCCESS) {
        enc->enc_cfg = prev_cfg;
        enc->init_params = prev_init;
        enc->init_params.encodeConfig = &enc->enc_cfg;
        set_nvenc_err(enc, err_buf, err_cap, "nvEncReconfigureEncoder failed", st);
        return (st == NV_ENC_ERR_DEVICE_NOT_EXIST || nvenc_check_device_lost(enc->d3d_dev))
            ? NVENC_BRIDGE_ERR_DEVICE_LOST
            : NVENC_BRIDGE_ERR_RUNTIME;
    }

    enc->bitrate_bps = next_bps;
    enc->fps = next_fps;
    enc->rc_profile = next_profile;
    return NVENC_BRIDGE_OK;
}

int nvenc_enc_reconfigure_bitrate(
    NvencEncoder *enc,
    uint32_t      bitrate_bps,
    uint32_t      fps,
    char         *err_buf,
    size_t        err_cap
) {
    if (!enc || !enc->session || !enc->api.nvEncReconfigureEncoder) {
        set_nvenc_err(enc, err_buf, err_cap, "invalid NVENC encoder state for reconfigure", NV_ENC_SUCCESS);
        return NVENC_BRIDGE_ERR_RUNTIME;
    }
    if (!enc->dyn_bitrate_supported) {
        set_nvenc_err(enc, err_buf, err_cap, "NVENC GPU does not support dynamic bitrate reconfigure", NV_ENC_SUCCESS);
        return NVENC_BRIDGE_ERR_RUNTIME;
    }

    uint32_t next_bps = bitrate_bps >= 250000 ? bitrate_bps : 250000;
    uint32_t next_fps = fps > 0 ? fps : enc->fps;
    return nvenc_apply_live_rc(enc, next_bps, next_fps, enc->rc_profile, err_buf, err_cap);
}

int nvenc_enc_set_rc_profile(
    NvencEncoder *enc,
    int32_t       rc_profile,
    char         *err_buf,
    size_t        err_cap
) {
    if (!enc || !enc->session) {
        set_nvenc_err(enc, err_buf, err_cap, "invalid NVENC encoder state for rc profile", NV_ENC_SUCCESS);
        return NVENC_BRIDGE_ERR_RUNTIME;
    }
    int32_t clamped = (rc_profile == NVENC_RC_PROFILE_SMOOTH || rc_profile == NVENC_RC_PROFILE_SHARP)
        ? rc_profile
        : NVENC_RC_PROFILE_AUTO;
    if (clamped == enc->rc_profile) {
        return NVENC_BRIDGE_OK;
    }
    if (!enc->dyn_bitrate_supported || !enc->api.nvEncReconfigureEncoder) {
        enc->rc_profile = clamped;
        return NVENC_BRIDGE_OK;
    }
    return nvenc_apply_live_rc(enc, enc->bitrate_bps, enc->fps, clamped, err_buf, err_cap);
}

void nvenc_enc_packet_free(NvencEncPacket *pkt) {
    if (!pkt) {
        return;
    }
    if (pkt->data) {
        free(pkt->data);
    }
    memset(pkt, 0, sizeof(*pkt));
}

int nvenc_enc_is_zero_copy(const NvencEncoder *enc) {
    if (!enc) {
        return 0;
    }
    return enc->zero_copy_disabled ? 0 : 1;
}

int nvenc_enc_supports_dynamic_rate(const NvencEncoder *enc) {
    if (!enc) {
        return 0;
    }
    return enc->dyn_bitrate_supported ? 1 : 0;
}

void nvenc_enc_destroy(NvencEncoder *enc) {
    if (!enc) {
        return;
    }
    nvenc_lock_d3d(enc->d3d_mt);

    release_reg_cache(enc);

    if (enc->bitstream_buf && enc->session && enc->api.nvEncDestroyBitstreamBuffer) {
        (void)enc->api.nvEncDestroyBitstreamBuffer(enc->session, enc->bitstream_buf);
        enc->bitstream_buf = NULL;
    }
    if (enc->session && enc->api.nvEncDestroyEncoder) {
        (void)enc->api.nvEncDestroyEncoder(enc->session);
        enc->session = NULL;
    }

    nvenc_unlock_d3d(enc->d3d_mt);

    if (enc->d3d_mt) {
        ID3D10Multithread_Release(enc->d3d_mt);
        enc->d3d_mt = NULL;
    }
    if (enc->d3d_ctx) {
        ID3D11DeviceContext_Release(enc->d3d_ctx);
        enc->d3d_ctx = NULL;
    }
    if (enc->d3d_dev) {
        ID3D11Device_Release(enc->d3d_dev);
        enc->d3d_dev = NULL;
    }
    if (enc->dll) {
        FreeLibrary(enc->dll);
        enc->dll = NULL;
    }
    free(enc);
}

#else /* !_WIN32 */

int nvenc_enc_create(
    const NvencEncConfig *cfg,
    NvencEncoder        **out_enc,
    uint32_t             *out_driver_api_version,
    char                 *err_buf,
    size_t                err_cap
) {
    (void)cfg;
    if (out_enc) {
        *out_enc = NULL;
    }
    if (out_driver_api_version) {
        *out_driver_api_version = 0;
    }
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native NVENC is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return NVENC_BRIDGE_ERR_INIT;
}

int nvenc_enc_encode_d3d11(
    NvencEncoder   *enc,
    void           *d3d11_texture,
    int64_t         pts_us,
    int32_t         force_idr,
    NvencEncPacket *out_pkt,
    char           *err_buf,
    size_t          err_cap
) {
    (void)enc;
    (void)d3d11_texture;
    (void)pts_us;
    (void)force_idr;
    if (out_pkt) {
        memset(out_pkt, 0, sizeof(*out_pkt));
    }
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native NVENC is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return NVENC_BRIDGE_ERR_RUNTIME;
}

int nvenc_enc_reconfigure_bitrate(
    NvencEncoder *enc,
    uint32_t      bitrate_bps,
    uint32_t      fps,
    char         *err_buf,
    size_t        err_cap
) {
    (void)enc;
    (void)bitrate_bps;
    (void)fps;
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native NVENC is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return NVENC_BRIDGE_ERR_RUNTIME;
}

int nvenc_enc_set_rc_profile(
    NvencEncoder *enc,
    int32_t       rc_profile,
    char         *err_buf,
    size_t        err_cap
) {
    (void)enc;
    (void)rc_profile;
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native NVENC is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return NVENC_BRIDGE_ERR_RUNTIME;
}

void nvenc_enc_packet_free(NvencEncPacket *pkt) {
    if (pkt) {
        memset(pkt, 0, sizeof(*pkt));
    }
}

int nvenc_enc_is_zero_copy(const NvencEncoder *enc) {
    (void)enc;
    return 0;
}

int nvenc_enc_supports_dynamic_rate(const NvencEncoder *enc) {
    (void)enc;
    return 0;
}

void nvenc_enc_destroy(NvencEncoder *enc) {
    (void)enc;
}

#endif /* _WIN32 */

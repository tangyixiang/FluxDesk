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

#ifdef _MSC_VER
#pragma warning(push, 0)
#elif defined(__clang__)
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wignored-qualifiers"
#pragma clang diagnostic ignored "-Wunused-parameter"
#endif

#include <AMF/core/Version.h>
#include <AMF/core/Result.h>
#include <AMF/core/Variant.h>
#include <AMF/core/Factory.h>
#include <AMF/core/Context.h>
#include <AMF/core/Surface.h>
#include <AMF/core/Buffer.h>
#include <AMF/components/Component.h>
#include <AMF/components/ColorSpace.h>
#include <AMF/components/VideoEncoderHEVC.h>
#include <AMF/components/VideoEncoderVCE.h>

#ifdef _MSC_VER
#pragma warning(pop)
#elif defined(__clang__)
#pragma clang diagnostic pop
#endif

#include "amf_bridge.h"

#ifdef _WIN32

/* {9B7E4E00-342C-4106-A19F-4F2704F689F0} */
static const GUID FLUXDESK_AMF_IID_ID3D10Multithread = {
    0x9b7e4e00, 0x342c, 0x4106, { 0xa1, 0x9f, 0x4f, 0x27, 0x04, 0xf6, 0x89, 0xf0 }
};

#define AMF_FALLBACK_POOL_SIZE 4

struct AmfEncoder {
    int32_t              codec;
    uint32_t             width;
    uint32_t             height;
    uint32_t             fps;
    uint32_t             bitrate_bps;
    int32_t              is_p010;
    AMF_SURFACE_FORMAT   surface_fmt;
    uint64_t             runtime_version;
    uint32_t             in_flight;
    int32_t              zero_copy_disabled;
    AMFSurface          *fallback_pool[AMF_FALLBACK_POOL_SIZE];
    uint32_t             fallback_pool_idx;
    char                 color_diag[256];

    HMODULE              dll;
    AMFFactory          *factory;
    AMFContext          *ctx;
    AMFComponent        *encoder;
    ID3D11Device        *d3d_dev;
    ID3D11DeviceContext *d3d_ctx;
    ID3D10Multithread   *d3d_mt;
};

static void set_amf_err(char *buf, size_t cap, const char *msg, AMF_RESULT res) {
    if (!buf || cap == 0) {
        return;
    }
    if (res != AMF_OK) {
        snprintf(buf, cap, "%s (AMF_RESULT=%d)", msg ? msg : "AMF error", (int)res);
    } else {
        snprintf(buf, cap, "%s", msg ? msg : "AMF error");
    }
    buf[cap - 1] = '\0';
}

static int amf_check_device_lost(ID3D11Device *dev) {
    if (!dev) {
        return 0;
    }
    return ID3D11Device_GetDeviceRemovedReason(dev) != S_OK;
}

static void amf_lock_d3d(ID3D10Multithread *mt) {
    if (mt) {
        ID3D10Multithread_Enter(mt);
    }
}

static void amf_unlock_d3d(ID3D10Multithread *mt) {
    if (mt) {
        ID3D10Multithread_Leave(mt);
    }
}

static AMF_RESULT comp_set_int64(AMFComponent *comp, const wchar_t *name, amf_int64 val) {
    AMFVariantStruct v;
    AMFVariantInit(&v);
    AMFVariantAssignInt64(&v, val);
    return comp->pVtbl->SetProperty(comp, name, v);
}

static AMF_RESULT comp_set_bool(AMFComponent *comp, const wchar_t *name, amf_bool val) {
    AMFVariantStruct v;
    AMFVariantInit(&v);
    AMFVariantAssignBool(&v, val);
    return comp->pVtbl->SetProperty(comp, name, v);
}

static AMF_RESULT comp_set_size(AMFComponent *comp, const wchar_t *name, amf_int32 w, amf_int32 h) {
    AMFSize sz = { w, h };
    AMFVariantStruct v;
    AMFVariantInit(&v);
    AMFVariantAssignSize(&v, &sz);
    return comp->pVtbl->SetProperty(comp, name, v);
}

static AMF_RESULT comp_set_rate(AMFComponent *comp, const wchar_t *name, amf_uint32 num, amf_uint32 den) {
    AMFRate r = { num, den };
    AMFVariantStruct v;
    AMFVariantInit(&v);
    AMFVariantAssignRate(&v, &r);
    return comp->pVtbl->SetProperty(comp, name, v);
}

static AMF_RESULT surf_set_int64(AMFSurface *surf, const wchar_t *name, amf_int64 val) {
    AMFVariantStruct v;
    AMFVariantInit(&v);
    AMFVariantAssignInt64(&v, val);
    return surf->pVtbl->SetProperty(surf, name, v);
}

static AMF_RESULT surf_set_bool(AMFSurface *surf, const wchar_t *name, amf_bool val) {
    AMFVariantStruct v;
    AMFVariantInit(&v);
    AMFVariantAssignBool(&v, val);
    return surf->pVtbl->SetProperty(surf, name, v);
}

static int64_t compute_peak_bps(uint32_t target_bps) {
    return ((int64_t)target_bps * 135) / 100;
}

static int64_t compute_vbv_bits(uint32_t target_bps) {
    /* 250 ms VBV headroom prevents mid-motion 4K IDRs and desktop scroll bursts from
       hitting HRD starvation while our application-layer MediaPacer shapes wire bursts. */
    int64_t vbv = (int64_t)target_bps / 4;
    if (vbv < 4194304) {
        vbv = 4194304;
    }
    if (vbv > 80000000) {
        vbv = 80000000;
    }
    return vbv;
}

static int64_t compute_max_au_bits(uint32_t target_bps) {
    /* Cap single access unit (IDR/keyframe) to ~100 ms of target bitrate so individual 4K
       keyframes stay crisp (~175-250 KB on WAN) instead of bursting 320+ KB into shallow
       home router queues, while scaling smoothly up to 600 KB on high-bitrate LAN links. */
    int64_t au_bits = ((int64_t)target_bps * 10) / 100;
    if (au_bits < 1400000) {
        au_bits = 1400000;
    }
    if (au_bits > 4800000) {
        au_bits = 4800000;
    }
    return au_bits;
}

static AMF_RESULT configure_hevc_component(
    AMFComponent       *comp,
    const AmfEncConfig *cfg,
    int                 variant,
    char               *color_diag,
    size_t              color_diag_cap
) {
    uint32_t fps = cfg->fps > 0 ? cfg->fps : 60;
    uint32_t target_bps = cfg->bitrate_bps >= 250000 ? cfg->bitrate_bps : 250000;
    int64_t peak_bps = compute_peak_bps(target_bps);
    int64_t vbv_bits = compute_vbv_bits(target_bps);
    int64_t max_au_bits = compute_max_au_bits(target_bps);
    double px_per_sec = (double)cfg->width * (double)cfg->height * (double)fps;
    int high_throughput = (px_per_sec >= 240000000.0);

    /* USAGE must be set FIRST because AMF resets dependent defaults when usage changes.
       Use LOW_LATENCY + PEAK_CONSTRAINED_VBR as primary profile: on Polaris/RDNA it avoids
       ULTRA_LOW_LATENCY + LCVBR's strict 1-frame AU cap (~33KB starvation at 4K) and cuts
       per-frame silicon encode time from ~25-29ms to ~21-22ms. */
    amf_int64 usage = (variant == 0)
        ? AMF_VIDEO_ENCODER_HEVC_USAGE_LOW_LATENCY
        : AMF_VIDEO_ENCODER_HEVC_USAGE_ULTRA_LOW_LATENCY;
    AMF_RESULT res = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_USAGE, usage);
    if (res != AMF_OK && variant == 0) {
        res = comp_set_int64(
            comp,
            AMF_VIDEO_ENCODER_HEVC_USAGE,
            AMF_VIDEO_ENCODER_HEVC_USAGE_ULTRA_LOW_LATENCY
        );
    }
    if (res != AMF_OK) {
        return res;
    }

    res = comp_set_size(comp, AMF_VIDEO_ENCODER_HEVC_FRAMESIZE, (amf_int32)cfg->width, (amf_int32)cfg->height);
    if (res != AMF_OK) {
        return res;
    }

    comp_set_int64(
        comp,
        AMF_VIDEO_ENCODER_HEVC_PROFILE,
        cfg->is_p010 ? AMF_VIDEO_ENCODER_HEVC_PROFILE_MAIN_10 : AMF_VIDEO_ENCODER_HEVC_PROFILE_MAIN
    );
    comp_set_int64(
        comp,
        AMF_VIDEO_ENCODER_HEVC_COLOR_BIT_DEPTH,
        cfg->is_p010 ? AMF_COLOR_BIT_DEPTH_10 : AMF_COLOR_BIT_DEPTH_8
    );

    amf_int64 quality = (variant == 0 && !high_throughput)
        ? AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_BALANCED
        : AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_SPEED;
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET, quality);

    AMF_RESULT rc_res = AMF_FAIL;
    if (variant == 0) {
        rc_res = comp_set_int64(
            comp,
            AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD,
            AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_PEAK_CONSTRAINED_VBR
        );
    }
    if (rc_res != AMF_OK) {
        comp_set_int64(
            comp,
            AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD,
            AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_CBR
        );
    }

    /* Low-latency GOP, single reference, inline VPS/SPS/PPS on IDR, no pre-analysis lookahead. */
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_MAX_NUM_REFRAMES, 1);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_GOP_SIZE, 36000);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_NUM_GOPS_PER_IDR, 1);
    comp_set_int64(
        comp,
        AMF_VIDEO_ENCODER_HEVC_HEADER_INSERTION_MODE,
        AMF_VIDEO_ENCODER_HEVC_HEADER_INSERTION_MODE_IDR_ALIGNED
    );
    comp_set_bool(comp, AMF_VIDEO_ENCODER_HEVC_DE_BLOCKING_FILTER_DISABLE, 0);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_SLICES_PER_FRAME, 1);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_HEVC_LOWLATENCY_MODE, 1);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_HEVC_ENABLE_VBAQ, 0);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_HEVC_PREENCODE_ENABLE, 0);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_HEVC_PRE_ANALYSIS_ENABLE, 0);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_INPUT_QUEUE_SIZE, 4);

    /* Explicit VUI color tagging matching D3D11Preprocessor BT.709 Limited / BT.2020 PQ output.
       AMF_VIDEO_ENCODER_HEVC_NOMINAL_RANGE is natively bool (amf_int64 only for legacy drivers);
       also set newer Input/OutputFullRangeColor properties best-effort and record all results. */
    AMF_RESULT res_nom = comp_set_bool(comp, AMF_VIDEO_ENCODER_HEVC_NOMINAL_RANGE, 0);
    if (res_nom != AMF_OK) {
        res_nom = comp_set_int64(
            comp,
            AMF_VIDEO_ENCODER_HEVC_NOMINAL_RANGE,
            AMF_VIDEO_ENCODER_HEVC_NOMINAL_RANGE_STUDIO
        );
    }
    AMF_RESULT res_in_fr = comp_set_bool(comp, L"HevcInputFullRangeColor", 0);
    AMF_RESULT res_out_fr = comp_set_bool(comp, L"HevcOutputFullRangeColor", 0);
    AMF_RESULT res_in_prof, res_out_prof, res_in_pri, res_out_pri, res_in_trc, res_out_trc;
    if (cfg->is_p010) {
        res_in_prof = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_INPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_2020);
        res_out_prof = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_2020);
        res_in_pri = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_INPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT2020);
        res_out_pri = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT2020);
        res_in_trc = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_INPUT_TRANSFER_CHARACTERISTIC, AMF_COLOR_TRANSFER_CHARACTERISTIC_SMPTE2084);
        res_out_trc = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_OUTPUT_TRANSFER_CHARACTERISTIC, AMF_COLOR_TRANSFER_CHARACTERISTIC_SMPTE2084);
    } else {
        res_in_prof = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_INPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_709);
        res_out_prof = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_709);
        res_in_pri = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_INPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT709);
        res_out_pri = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT709);
        res_in_trc = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_INPUT_TRANSFER_CHARACTERISTIC, AMF_COLOR_TRANSFER_CHARACTERISTIC_BT709);
        res_out_trc = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_OUTPUT_TRANSFER_CHARACTERISTIC, AMF_COLOR_TRANSFER_CHARACTERISTIC_BT709);
    }

    /* Rate control & timing properties. Lower MIN_QP to 12 so desktop text and saturated
       chroma stay sharp on high-bitrate links, and enable HRD enforcement with generous
       250ms VBV / 100ms MaxAU headroom so Polaris VCE does not overshoot 2x past target. */
    comp_set_rate(comp, AMF_VIDEO_ENCODER_HEVC_FRAMERATE, fps, 1);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_PEAK_BITRATE, (amf_int64)peak_bps);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_TARGET_BITRATE, (amf_int64)target_bps);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_VBV_BUFFER_SIZE, (amf_int64)vbv_bits);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_MAX_AU_SIZE, (amf_int64)max_au_bits);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_INITIAL_VBV_BUFFER_FULLNESS, 64);
    AMF_RESULT res_min_qp = comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_MIN_QP_I, 12);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_MAX_QP_I, 34);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_MIN_QP_P, 12);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_MAX_QP_P, 36);
    AMF_RESULT res_hrd = comp_set_bool(comp, AMF_VIDEO_ENCODER_HEVC_ENFORCE_HRD, 1);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_HEVC_FILLER_DATA_ENABLE, 0);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_SKIP_FRAME_ENABLE, 0);
    /* Non-blocking QueryOutput enables 1-frame overlapped pipelining between VCE and capture/CSC. */
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEVC_QUERY_TIMEOUT, 0);
    if (color_diag && color_diag_cap > 0) {
        snprintf(
            color_diag,
            color_diag_cap,
            "var=%d nom=%d in_fr=%d out_fr=%d prof=%d/%d pri=%d/%d trc=%d/%d min_qp=%d hrd=%d",
            variant,
            (int)res_nom,
            (int)res_in_fr,
            (int)res_out_fr,
            (int)res_in_prof,
            (int)res_out_prof,
            (int)res_in_pri,
            (int)res_out_pri,
            (int)res_in_trc,
            (int)res_out_trc,
            (int)res_min_qp,
            (int)res_hrd
        );
        color_diag[color_diag_cap - 1] = '\0';
    }
    return AMF_OK;
}

static AMF_RESULT configure_h264_component(
    AMFComponent       *comp,
    const AmfEncConfig *cfg,
    int                 variant,
    char               *color_diag,
    size_t              color_diag_cap
) {
    uint32_t fps = cfg->fps > 0 ? cfg->fps : 60;
    uint32_t target_bps = cfg->bitrate_bps >= 250000 ? cfg->bitrate_bps : 250000;
    int64_t peak_bps = compute_peak_bps(target_bps);
    int64_t vbv_bits = compute_vbv_bits(target_bps);
    int64_t max_au_bits = compute_max_au_bits(target_bps);
    double px_per_sec = (double)cfg->width * (double)cfg->height * (double)fps;
    int high_throughput = (px_per_sec >= 240000000.0);

    amf_int64 usage = (variant == 0)
        ? AMF_VIDEO_ENCODER_USAGE_LOW_LATENCY
        : AMF_VIDEO_ENCODER_USAGE_ULTRA_LOW_LATENCY;
    AMF_RESULT res = comp_set_int64(comp, AMF_VIDEO_ENCODER_USAGE, usage);
    if (res != AMF_OK && variant == 0) {
        res = comp_set_int64(comp, AMF_VIDEO_ENCODER_USAGE, AMF_VIDEO_ENCODER_USAGE_ULTRA_LOW_LATENCY);
    }
    if (res != AMF_OK) {
        return res;
    }

    res = comp_set_size(comp, AMF_VIDEO_ENCODER_FRAMESIZE, (amf_int32)cfg->width, (amf_int32)cfg->height);
    if (res != AMF_OK) {
        return res;
    }

    comp_set_int64(comp, AMF_VIDEO_ENCODER_PROFILE, AMF_VIDEO_ENCODER_PROFILE_HIGH);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_SCANTYPE, AMF_VIDEO_ENCODER_SCANTYPE_PROGRESSIVE);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_B_PIC_PATTERN, 0);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_MAX_CONSECUTIVE_BPICTURES, 0);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_MAX_NUM_REFRAMES, 1);

    amf_int64 quality = (variant == 0 && !high_throughput)
        ? AMF_VIDEO_ENCODER_QUALITY_PRESET_BALANCED
        : AMF_VIDEO_ENCODER_QUALITY_PRESET_SPEED;
    comp_set_int64(comp, AMF_VIDEO_ENCODER_QUALITY_PRESET, quality);

    AMF_RESULT rc_res = AMF_FAIL;
    if (variant == 0) {
        rc_res = comp_set_int64(
            comp,
            AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD,
            AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_PEAK_CONSTRAINED_VBR
        );
    }
    if (rc_res != AMF_OK) {
        comp_set_int64(
            comp,
            AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD,
            AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_CBR
        );
    }

    comp_set_int64(comp, AMF_VIDEO_ENCODER_IDR_PERIOD, 36000);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_HEADER_INSERTION_SPACING, 0);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_DE_BLOCKING_FILTER, 1);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_SLICES_PER_FRAME, 1);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_LOWLATENCY_MODE, 1);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_ENABLE_VBAQ, 0);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_PREENCODE_ENABLE, AMF_VIDEO_ENCODER_PREENCODE_DISABLED);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_PRE_ANALYSIS_ENABLE, 0);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_INPUT_QUEUE_SIZE, 4);

    AMF_RESULT res_fr = comp_set_bool(comp, AMF_VIDEO_ENCODER_FULL_RANGE_COLOR, 0);
    AMF_RESULT res_in_prof = comp_set_int64(comp, AMF_VIDEO_ENCODER_INPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_709);
    AMF_RESULT res_out_prof = comp_set_int64(comp, AMF_VIDEO_ENCODER_OUTPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_709);
    AMF_RESULT res_in_pri = comp_set_int64(comp, AMF_VIDEO_ENCODER_INPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT709);
    AMF_RESULT res_out_pri = comp_set_int64(comp, AMF_VIDEO_ENCODER_OUTPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT709);
    AMF_RESULT res_in_trc = comp_set_int64(comp, AMF_VIDEO_ENCODER_INPUT_TRANSFER_CHARACTERISTIC, AMF_COLOR_TRANSFER_CHARACTERISTIC_BT709);
    AMF_RESULT res_out_trc = comp_set_int64(comp, AMF_VIDEO_ENCODER_OUTPUT_TRANSFER_CHARACTERISTIC, AMF_COLOR_TRANSFER_CHARACTERISTIC_BT709);

    comp_set_rate(comp, AMF_VIDEO_ENCODER_FRAMERATE, fps, 1);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_PEAK_BITRATE, (amf_int64)peak_bps);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_TARGET_BITRATE, (amf_int64)target_bps);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_VBV_BUFFER_SIZE, (amf_int64)vbv_bits);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_MAX_AU_SIZE, (amf_int64)max_au_bits);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_INITIAL_VBV_BUFFER_FULLNESS, 64);
    AMF_RESULT res_min_qp = comp_set_int64(comp, AMF_VIDEO_ENCODER_MIN_QP, 12);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_MAX_QP, 36);
    AMF_RESULT res_hrd = comp_set_bool(comp, AMF_VIDEO_ENCODER_ENFORCE_HRD, 1);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_FILLER_DATA_ENABLE, 0);
    comp_set_bool(comp, AMF_VIDEO_ENCODER_RATE_CONTROL_SKIP_FRAME_ENABLE, 0);
    comp_set_int64(comp, AMF_VIDEO_ENCODER_QUERY_TIMEOUT, 0);
    if (color_diag && color_diag_cap > 0) {
        snprintf(
            color_diag,
            color_diag_cap,
            "var=%d fr=%d prof=%d/%d pri=%d/%d trc=%d/%d min_qp=%d hrd=%d",
            variant,
            (int)res_fr,
            (int)res_in_prof,
            (int)res_out_prof,
            (int)res_in_pri,
            (int)res_out_pri,
            (int)res_in_trc,
            (int)res_out_trc,
            (int)res_min_qp,
            (int)res_hrd
        );
        color_diag[color_diag_cap - 1] = '\0';
    }
    return AMF_OK;
}

static int query_one_output(
    AmfEncoder   *enc,
    AmfEncPacket *out_pkt,
    char         *err_buf,
    size_t        err_cap
) {
    AMFData *data = NULL;
    AMF_RESULT res = enc->encoder->pVtbl->QueryOutput(enc->encoder, &data);
    if (res == AMF_REPEAT || res == AMF_EOF || (res == AMF_OK && data == NULL)) {
        return AMF_BRIDGE_NEED_MORE_INPUT;
    }
    if (res != AMF_OK) {
        if (amf_check_device_lost(enc->d3d_dev)) {
            set_amf_err(err_buf, err_cap, "D3D11 device lost during AMF QueryOutput", res);
            return AMF_BRIDGE_ERR_DEVICE_LOST;
        }
        set_amf_err(err_buf, err_cap, "AMF QueryOutput failed", res);
        return AMF_BRIDGE_ERR_RUNTIME;
    }

    if (enc->in_flight > 0) {
        enc->in_flight--;
    }

    AMFBuffer *buf = NULL;
    AMFGuid buf_iid = IID_AMFBuffer();
    res = data->pVtbl->QueryInterface(data, &buf_iid, (void **)&buf);
    data->pVtbl->Release(data);
    if (res != AMF_OK || !buf) {
        set_amf_err(err_buf, err_cap, "AMF output QueryInterface(AMFBuffer) failed", res);
        return AMF_BRIDGE_ERR_RUNTIME;
    }

    AMFVariantStruct type_var;
    AMFVariantInit(&type_var);
    int is_key = 0;
    if (enc->codec == AMF_BRIDGE_CODEC_HEVC) {
        if (buf->pVtbl->GetProperty(buf, AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE, &type_var) == AMF_OK
            && type_var.type == AMF_VARIANT_INT64) {
            amf_int64 dt = AMFVariantInt64(&type_var);
            is_key = (dt == AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE_IDR) ? 1 : 0;
        }
    } else {
        if (buf->pVtbl->GetProperty(buf, AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE, &type_var) == AMF_OK
            && type_var.type == AMF_VARIANT_INT64) {
            amf_int64 dt = AMFVariantInt64(&type_var);
            is_key = (dt == AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_IDR) ? 1 : 0;
        }
    }
    AMFVariantClear(&type_var);

    out_pkt->data = (uint8_t *)buf->pVtbl->GetNative(buf);
    out_pkt->size = (size_t)buf->pVtbl->GetSize(buf);
    out_pkt->pts_us = (int64_t)(buf->pVtbl->GetPts(buf) / 10);
    out_pkt->is_keyframe = is_key;
    out_pkt->_amf_buf = buf;
    return AMF_BRIDGE_OK;
}

static int query_one_output_with_wait(
    AmfEncoder   *enc,
    AmfEncPacket *out_pkt,
    uint32_t      max_wait_ms,
    char         *err_buf,
    size_t        err_cap
) {
    uint32_t waited = 0;
    for (;;) {
        int rc = query_one_output(enc, out_pkt, err_buf, err_cap);
        if (rc != AMF_BRIDGE_NEED_MORE_INPUT || waited >= max_wait_ms) {
            return rc;
        }
        Sleep(1);
        waited++;
    }
}

static AMF_RESULT wrap_or_copy_dx11_surface(
    AmfEncoder  *enc,
    void        *d3d11_texture,
    AMFSurface **out_surface
) {
    *out_surface = NULL;

    /* Flush pending D3D11 compute shader commands (non-blocking) before VCE reads the texture. */
    amf_lock_d3d(enc->d3d_mt);
    ID3D11DeviceContext_Flush(enc->d3d_ctx);
    amf_unlock_d3d(enc->d3d_mt);

    if (!enc->zero_copy_disabled) {
        AMF_RESULT res = enc->ctx->pVtbl->CreateSurfaceFromDX11Native(
            enc->ctx,
            d3d11_texture,
            out_surface,
            NULL
        );
        if (res == AMF_OK && *out_surface != NULL) {
            return AMF_OK;
        }
        /* Fall back to a reusable AMF DX11 surface ring if a driver rejects UAV-bound textures. */
        enc->zero_copy_disabled = 1;
    }

    uint32_t slot = enc->fallback_pool_idx % AMF_FALLBACK_POOL_SIZE;
    enc->fallback_pool_idx++;
    AMFSurface *surf = enc->fallback_pool[slot];
    if (!surf) {
        AMF_RESULT res = enc->ctx->pVtbl->AllocSurface(
            enc->ctx,
            AMF_MEMORY_DX11,
            enc->surface_fmt,
            (amf_int32)enc->width,
            (amf_int32)enc->height,
            &surf
        );
        if (res != AMF_OK || !surf) {
            return res != AMF_OK ? res : AMF_FAIL;
        }
        enc->fallback_pool[slot] = surf;
    }

    AMFPlane *plane0 = surf->pVtbl->GetPlaneAt(surf, 0);
    ID3D11Texture2D *dst_tex = plane0 ? (ID3D11Texture2D *)plane0->pVtbl->GetNative(plane0) : NULL;
    if (!dst_tex) {
        return AMF_DIRECTX_FAILED;
    }
    amf_lock_d3d(enc->d3d_mt);
    ID3D11DeviceContext_CopySubresourceRegion(
        enc->d3d_ctx,
        (ID3D11Resource *)dst_tex,
        0,
        0, 0, 0,
        (ID3D11Resource *)d3d11_texture,
        0,
        NULL
    );
    ID3D11DeviceContext_Flush(enc->d3d_ctx);
    amf_unlock_d3d(enc->d3d_mt);

    /* Acquire extra ref so caller always uniformly releases `*out_surface` after SubmitInput. */
    surf->pVtbl->Acquire(surf);
    *out_surface = surf;
    return AMF_OK;
}

int amf_enc_create(
    const AmfEncConfig *cfg,
    AmfEncoder        **out_enc,
    uint64_t           *out_runtime_version,
    char               *err_buf,
    size_t              err_cap
) {
    if (!cfg || !out_enc || !cfg->d3d11_device) {
        set_amf_err(err_buf, err_cap, "invalid arguments to amf_enc_create", AMF_OK);
        return AMF_BRIDGE_ERR_INIT;
    }
    *out_enc = NULL;
    if (out_runtime_version) {
        *out_runtime_version = 0;
    }
    if (cfg->codec != AMF_BRIDGE_CODEC_HEVC && cfg->codec != AMF_BRIDGE_CODEC_H264) {
        set_amf_err(err_buf, err_cap, "native AMF only supports H.264 and HEVC", AMF_OK);
        return AMF_BRIDGE_ERR_INIT;
    }
    if (cfg->is_p010 && cfg->codec != AMF_BRIDGE_CODEC_HEVC) {
        set_amf_err(err_buf, err_cap, "P010 HDR requires HEVC on AMF", AMF_OK);
        return AMF_BRIDGE_ERR_INIT;
    }

    AmfEncoder *enc = (AmfEncoder *)calloc(1, sizeof(AmfEncoder));
    if (!enc) {
        set_amf_err(err_buf, err_cap, "out of memory allocating AmfEncoder", AMF_OK);
        return AMF_BRIDGE_ERR_INIT;
    }
    enc->codec = cfg->codec;
    enc->width = cfg->width;
    enc->height = cfg->height;
    enc->fps = cfg->fps > 0 ? cfg->fps : 60;
    enc->bitrate_bps = cfg->bitrate_bps >= 250000 ? cfg->bitrate_bps : 250000;
    enc->is_p010 = cfg->is_p010;
    enc->surface_fmt = cfg->is_p010 ? AMF_SURFACE_P010 : AMF_SURFACE_NV12;
    {
        char copy_env[8] = { 0 };
        if (GetEnvironmentVariableA("FLUXDESK_AMF_COPY_INPUT", copy_env, (DWORD)sizeof(copy_env)) > 0
            && copy_env[0] == '1') {
            enc->zero_copy_disabled = 1;
        }
    }

#if defined(_M_AMD64) || defined(__x86_64__)
    const wchar_t *amf_dll_name = L"amfrt64.dll";
#else
    const wchar_t *amf_dll_name = AMF_DLL_NAME;
#endif
    enc->dll = LoadLibraryW(amf_dll_name);
    if (!enc->dll) {
        set_amf_err(err_buf, err_cap, "LoadLibraryW(amfrt64.dll) failed", AMF_OK);
        amf_enc_destroy(enc);
        return AMF_BRIDGE_ERR_INIT;
    }

    AMFQueryVersion_Fn query_fn = (AMFQueryVersion_Fn)GetProcAddress(enc->dll, AMF_QUERY_VERSION_FUNCTION_NAME);
    AMFInit_Fn init_fn = (AMFInit_Fn)GetProcAddress(enc->dll, AMF_INIT_FUNCTION_NAME);
    if (!query_fn || !init_fn) {
        set_amf_err(err_buf, err_cap, "amfrt64.dll missing AMFQueryVersion/AMFInit exports", AMF_OK);
        amf_enc_destroy(enc);
        return AMF_BRIDGE_ERR_INIT;
    }

    amf_uint64 runtime_ver = 0;
    AMF_RESULT res = query_fn(&runtime_ver);
    if (res != AMF_OK || runtime_ver < AMF_MAKE_FULL_VERSION(1, 4, 9, 0)) {
        set_amf_err(err_buf, err_cap, "AMF runtime version too old or query failed", res);
        amf_enc_destroy(enc);
        return AMF_BRIDGE_ERR_INIT;
    }
    enc->runtime_version = (uint64_t)runtime_ver;
    if (out_runtime_version) {
        *out_runtime_version = enc->runtime_version;
    }

    /* Clamp requested API version to runtime version so Polaris legacy Adrenalin drivers work. */
    amf_uint64 init_ver = (runtime_ver < AMF_FULL_VERSION) ? runtime_ver : AMF_FULL_VERSION;
    res = init_fn(init_ver, &enc->factory);
    if (res != AMF_OK || !enc->factory) {
        set_amf_err(err_buf, err_cap, "AMFInit failed", res);
        amf_enc_destroy(enc);
        return AMF_BRIDGE_ERR_INIT;
    }

    ID3D11Device *d3d_dev = (ID3D11Device *)cfg->d3d11_device;
    ID3D11Device_AddRef(d3d_dev);
    enc->d3d_dev = d3d_dev;
    ID3D11Device_GetImmediateContext(d3d_dev, &enc->d3d_ctx);
    if (!enc->d3d_ctx) {
        set_amf_err(err_buf, err_cap, "ID3D11Device::GetImmediateContext returned null", AMF_OK);
        amf_enc_destroy(enc);
        return AMF_BRIDGE_ERR_INIT;
    }
    HRESULT hr = ID3D11Device_QueryInterface(
        d3d_dev,
        &FLUXDESK_AMF_IID_ID3D10Multithread,
        (void **)&enc->d3d_mt
    );
    if (SUCCEEDED(hr) && enc->d3d_mt) {
        ID3D10Multithread_SetMultithreadProtected(enc->d3d_mt, TRUE);
    } else {
        enc->d3d_mt = NULL;
    }

    res = enc->factory->pVtbl->CreateContext(enc->factory, &enc->ctx);
    if (res != AMF_OK || !enc->ctx) {
        set_amf_err(err_buf, err_cap, "AMFFactory::CreateContext failed", res);
        amf_enc_destroy(enc);
        return AMF_BRIDGE_ERR_INIT;
    }

    res = enc->ctx->pVtbl->InitDX11(enc->ctx, d3d_dev, AMF_DX11_1);
    if (res != AMF_OK) {
        res = enc->ctx->pVtbl->InitDX11(enc->ctx, d3d_dev, AMF_DX11_0);
    }
    if (res != AMF_OK) {
        set_amf_err(err_buf, err_cap, "AMFContext::InitDX11 failed", res);
        amf_enc_destroy(enc);
        return AMF_BRIDGE_ERR_INIT;
    }

    const wchar_t *comp_id = (cfg->codec == AMF_BRIDGE_CODEC_HEVC)
        ? AMFVideoEncoder_HEVC
        : AMFVideoEncoderVCE_AVC;

    AMF_RESULT last_res = AMF_FAIL;
    for (int attempt = 0; attempt < 2; ++attempt) {
        if (enc->encoder) {
            enc->encoder->pVtbl->Terminate(enc->encoder);
            enc->encoder->pVtbl->Release(enc->encoder);
            enc->encoder = NULL;
        }
        res = enc->factory->pVtbl->CreateComponent(enc->factory, enc->ctx, comp_id, &enc->encoder);
        if (res != AMF_OK || !enc->encoder) {
            last_res = res;
            break;
        }
        res = (cfg->codec == AMF_BRIDGE_CODEC_HEVC)
            ? configure_hevc_component(enc->encoder, cfg, attempt, enc->color_diag, sizeof(enc->color_diag))
            : configure_h264_component(enc->encoder, cfg, attempt, enc->color_diag, sizeof(enc->color_diag));
        if (res != AMF_OK) {
            last_res = res;
            continue;
        }
        res = enc->encoder->pVtbl->Init(
            enc->encoder,
            enc->surface_fmt,
            (amf_int32)cfg->width,
            (amf_int32)cfg->height
        );
        if (res == AMF_OK) {
            *out_enc = enc;
            return AMF_BRIDGE_OK;
        }
        last_res = res;
        if (res == AMF_INVALID_RESOLUTION || res == AMF_SURFACE_FORMAT_NOT_SUPPORTED) {
            break;
        }
    }

    int status = (last_res == AMF_INVALID_RESOLUTION)
        ? AMF_BRIDGE_ERR_UNSUPPORTED_RES
        : AMF_BRIDGE_ERR_INIT;
    set_amf_err(err_buf, err_cap, "AMF encoder component init failed", last_res);
    amf_enc_destroy(enc);
    return status;
}

int amf_enc_encode_d3d11(
    AmfEncoder   *enc,
    void         *d3d11_texture,
    int64_t       pts_us,
    int32_t       force_idr,
    AmfEncPacket *out_pkt,
    char         *err_buf,
    size_t        err_cap
) {
    if (!enc || !enc->encoder || !d3d11_texture || !out_pkt) {
        set_amf_err(err_buf, err_cap, "invalid arguments to amf_enc_encode_d3d11", AMF_OK);
        return AMF_BRIDGE_ERR_RUNTIME;
    }
    memset(out_pkt, 0, sizeof(*out_pkt));

    AMFSurface *surface = NULL;
    AMF_RESULT res = wrap_or_copy_dx11_surface(enc, d3d11_texture, &surface);
    if (res != AMF_OK || !surface) {
        if (amf_check_device_lost(enc->d3d_dev)) {
            set_amf_err(err_buf, err_cap, "D3D11 device lost preparing AMF surface", res);
            return AMF_BRIDGE_ERR_DEVICE_LOST;
        }
        set_amf_err(err_buf, err_cap, "AMF DX11 surface creation failed", res);
        return AMF_BRIDGE_ERR_RUNTIME;
    }

    /* AMF timestamps use 100 ns ticks (AMF_SECOND = 10_000_000). */
    surface->pVtbl->SetPts(surface, (amf_pts)(pts_us * 10));
    surface->pVtbl->SetDuration(surface, (amf_pts)(AMF_SECOND / (enc->fps > 0 ? enc->fps : 60)));
    surface->pVtbl->SetFrameType(surface, AMF_FRAME_PROGRESSIVE);
    if (force_idr) {
        if (enc->codec == AMF_BRIDGE_CODEC_HEVC) {
            surf_set_int64(
                surface,
                AMF_VIDEO_ENCODER_HEVC_FORCE_PICTURE_TYPE,
                AMF_VIDEO_ENCODER_HEVC_PICTURE_TYPE_IDR
            );
            surf_set_bool(surface, AMF_VIDEO_ENCODER_HEVC_INSERT_HEADER, 1);
        } else {
            surf_set_int64(
                surface,
                AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE,
                AMF_VIDEO_ENCODER_PICTURE_TYPE_IDR
            );
            surf_set_bool(surface, AMF_VIDEO_ENCODER_INSERT_SPS, 1);
            surf_set_bool(surface, AMF_VIDEO_ENCODER_INSERT_PPS, 1);
        }
    }

    int have_pkt = 0;
    for (int retry = 0; retry < 4; ++retry) {
        res = enc->encoder->pVtbl->SubmitInput(enc->encoder, (AMFData *)surface);
        if (res == AMF_OK) {
            enc->in_flight++;
            break;
        }
        if (res == AMF_INPUT_FULL) {
            if (!have_pkt) {
                int qrc = query_one_output(enc, out_pkt, err_buf, err_cap);
                if (qrc == AMF_BRIDGE_OK) {
                    have_pkt = 1;
                    continue;
                }
                if (qrc != AMF_BRIDGE_NEED_MORE_INPUT) {
                    surface->pVtbl->Release(surface);
                    return qrc;
                }
            }
            Sleep(1);
            continue;
        }
        break;
    }
    surface->pVtbl->Release(surface);

    if (res != AMF_OK) {
        if (have_pkt) {
            amf_enc_packet_free(out_pkt);
        }
        if (amf_check_device_lost(enc->d3d_dev)) {
            set_amf_err(err_buf, err_cap, "D3D11 device lost during AMF SubmitInput", res);
            return AMF_BRIDGE_ERR_DEVICE_LOST;
        }
        set_amf_err(err_buf, err_cap, "AMF SubmitInput failed", res);
        return AMF_BRIDGE_ERR_RUNTIME;
    }

    if (have_pkt) {
        return AMF_BRIDGE_OK;
    }
    /* Keep at most 1 frame overlapped in flight on VCE silicon: when in_flight == 1, return
       immediately if VCE is still busy so next capture/CSC overlaps hardware encoding; when
       in_flight >= 2, wait for the oldest frame to complete so latency stays bounded to <= 1 frame. */
    uint32_t wait_ms = (enc->in_flight >= 2) ? 45 : 0;
    return query_one_output_with_wait(enc, out_pkt, wait_ms, err_buf, err_cap);
}

int amf_enc_reconfigure_bitrate(
    AmfEncoder *enc,
    uint32_t    bitrate_bps,
    uint32_t    fps,
    char       *err_buf,
    size_t      err_cap
) {
    if (!enc || !enc->encoder) {
        set_amf_err(err_buf, err_cap, "invalid AmfEncoder handle", AMF_OK);
        return AMF_BRIDGE_ERR_RUNTIME;
    }
    uint32_t target_bps = bitrate_bps >= 250000 ? bitrate_bps : 250000;
    int64_t peak_bps = compute_peak_bps(target_bps);
    int64_t vbv_bits = compute_vbv_bits(target_bps);
    int64_t max_au_bits = compute_max_au_bits(target_bps);
    int raising = (target_bps > enc->bitrate_bps);

    /* Always preserve TARGET_BITRATE <= PEAK_BITRATE across dynamic updates:
       raise PEAK before TARGET when ramping up; lower TARGET before PEAK when backing off. */
    AMF_RESULT res;
    if (enc->codec == AMF_BRIDGE_CODEC_HEVC) {
        if (raising) {
            (void)comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_HEVC_PEAK_BITRATE, (amf_int64)peak_bps);
            res = comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_HEVC_TARGET_BITRATE, (amf_int64)target_bps);
        } else {
            res = comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_HEVC_TARGET_BITRATE, (amf_int64)target_bps);
            if (res == AMF_OK) {
                (void)comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_HEVC_PEAK_BITRATE, (amf_int64)peak_bps);
            }
        }
        if (res != AMF_OK) {
            set_amf_err(err_buf, err_cap, "AMF HEVC dynamic TARGET_BITRATE failed", res);
            return AMF_BRIDGE_ERR_RUNTIME;
        }
        /* VBV_BUFFER_SIZE / MAX_AU_SIZE are static on some HEVC drivers; apply best-effort. */
        (void)comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_HEVC_VBV_BUFFER_SIZE, (amf_int64)vbv_bits);
        (void)comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_HEVC_MAX_AU_SIZE, (amf_int64)max_au_bits);
        if (fps > 0 && fps != enc->fps) {
            if (comp_set_rate(enc->encoder, AMF_VIDEO_ENCODER_HEVC_FRAMERATE, fps, 1) == AMF_OK) {
                enc->fps = fps;
            }
        }
    } else {
        if (raising) {
            (void)comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_PEAK_BITRATE, (amf_int64)peak_bps);
            res = comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_TARGET_BITRATE, (amf_int64)target_bps);
        } else {
            res = comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_TARGET_BITRATE, (amf_int64)target_bps);
            if (res == AMF_OK) {
                (void)comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_PEAK_BITRATE, (amf_int64)peak_bps);
            }
        }
        if (res != AMF_OK) {
            set_amf_err(err_buf, err_cap, "AMF H264 dynamic TARGET_BITRATE failed", res);
            return AMF_BRIDGE_ERR_RUNTIME;
        }
        (void)comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_VBV_BUFFER_SIZE, (amf_int64)vbv_bits);
        (void)comp_set_int64(enc->encoder, AMF_VIDEO_ENCODER_MAX_AU_SIZE, (amf_int64)max_au_bits);
        if (fps > 0 && fps != enc->fps) {
            if (comp_set_rate(enc->encoder, AMF_VIDEO_ENCODER_FRAMERATE, fps, 1) == AMF_OK) {
                enc->fps = fps;
            }
        }
    }

    enc->bitrate_bps = target_bps;
    return AMF_BRIDGE_OK;
}

int amf_enc_drain(
    AmfEncoder   *enc,
    AmfEncPacket *out_pkt,
    char         *err_buf,
    size_t        err_cap
) {
    if (!enc || !enc->encoder || !out_pkt) {
        set_amf_err(err_buf, err_cap, "invalid arguments to amf_enc_drain", AMF_OK);
        return AMF_BRIDGE_ERR_RUNTIME;
    }
    memset(out_pkt, 0, sizeof(*out_pkt));
    /* Avoid polling when no submitted frame is pending inside AMF. */
    if (enc->in_flight == 0) {
        return AMF_BRIDGE_NEED_MORE_INPUT;
    }
    return query_one_output_with_wait(enc, out_pkt, 6, err_buf, err_cap);
}

int amf_enc_is_zero_copy(const AmfEncoder *enc) {
    if (!enc) {
        return 0;
    }
    return enc->zero_copy_disabled == 0 ? 1 : 0;
}

const char *amf_enc_color_diag(const AmfEncoder *enc) {
    if (!enc) {
        return "";
    }
    return enc->color_diag;
}

void amf_enc_packet_free(AmfEncPacket *pkt) {
    if (!pkt) {
        return;
    }
    if (pkt->_amf_buf) {
        AMFBuffer *buf = (AMFBuffer *)pkt->_amf_buf;
        buf->pVtbl->Release(buf);
    }
    memset(pkt, 0, sizeof(*pkt));
}

void amf_enc_destroy(AmfEncoder *enc) {
    if (!enc) {
        return;
    }
    if (enc->encoder) {
        enc->encoder->pVtbl->Terminate(enc->encoder);
        enc->encoder->pVtbl->Release(enc->encoder);
        enc->encoder = NULL;
    }
    for (int i = 0; i < AMF_FALLBACK_POOL_SIZE; ++i) {
        if (enc->fallback_pool[i]) {
            enc->fallback_pool[i]->pVtbl->Release(enc->fallback_pool[i]);
            enc->fallback_pool[i] = NULL;
        }
    }
    if (enc->ctx) {
        enc->ctx->pVtbl->Terminate(enc->ctx);
        enc->ctx->pVtbl->Release(enc->ctx);
        enc->ctx = NULL;
    }
    enc->factory = NULL;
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

#else

int amf_enc_create(
    const AmfEncConfig *cfg,
    AmfEncoder        **out_enc,
    uint64_t           *out_runtime_version,
    char               *err_buf,
    size_t              err_cap
) {
    (void)cfg;
    if (out_enc) *out_enc = NULL;
    if (out_runtime_version) *out_runtime_version = 0;
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native AMF bridge is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return AMF_BRIDGE_ERR_INIT;
}

int amf_enc_encode_d3d11(
    AmfEncoder   *enc,
    void         *d3d11_texture,
    int64_t       pts_us,
    int32_t       force_idr,
    AmfEncPacket *out_pkt,
    char         *err_buf,
    size_t        err_cap
) {
    (void)enc; (void)d3d11_texture; (void)pts_us; (void)force_idr;
    if (out_pkt) memset(out_pkt, 0, sizeof(*out_pkt));
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native AMF bridge is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return AMF_BRIDGE_ERR_RUNTIME;
}

int amf_enc_reconfigure_bitrate(
    AmfEncoder *enc,
    uint32_t    bitrate_bps,
    uint32_t    fps,
    char       *err_buf,
    size_t      err_cap
) {
    (void)enc; (void)bitrate_bps; (void)fps;
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native AMF bridge is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return AMF_BRIDGE_ERR_RUNTIME;
}

int amf_enc_drain(
    AmfEncoder   *enc,
    AmfEncPacket *out_pkt,
    char         *err_buf,
    size_t        err_cap
) {
    (void)enc;
    if (out_pkt) memset(out_pkt, 0, sizeof(*out_pkt));
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native AMF bridge is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return AMF_BRIDGE_ERR_RUNTIME;
}

void amf_enc_packet_free(AmfEncPacket *pkt) {
    if (pkt) memset(pkt, 0, sizeof(*pkt));
}

int amf_enc_is_zero_copy(const AmfEncoder *enc) {
    (void)enc;
    return 0;
}

const char *amf_enc_color_diag(const AmfEncoder *enc) {
    (void)enc;
    return "";
}

void amf_enc_destroy(AmfEncoder *enc) {
    (void)enc;
}

#endif /* _WIN32 */

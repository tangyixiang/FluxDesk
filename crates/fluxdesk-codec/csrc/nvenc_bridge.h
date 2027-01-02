#ifndef FLUXDESK_NVENC_BRIDGE_H
#define FLUXDESK_NVENC_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    NVENC_BRIDGE_CODEC_H264 = 1,
    NVENC_BRIDGE_CODEC_HEVC = 2,
};

enum {
    NVENC_RC_PROFILE_AUTO   = 0,
    NVENC_RC_PROFILE_SMOOTH = 1,
    NVENC_RC_PROFILE_SHARP  = 2,
};

/* Mirrors FF_STATUS_* and AMF_BRIDGE_* so status mapping stays uniform. */
enum {
    NVENC_BRIDGE_OK                  = 0,
    NVENC_BRIDGE_NEED_MORE_INPUT     = 1,
    NVENC_BRIDGE_ERR_INIT            = -1,
    NVENC_BRIDGE_ERR_UNSUPPORTED_RES = -2,
    NVENC_BRIDGE_ERR_DEVICE_LOST     = -3,
    NVENC_BRIDGE_ERR_RUNTIME         = -4,
};

typedef struct NvencEncoder NvencEncoder;

typedef struct NvencEncConfig {
    int32_t  codec;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t bitrate_bps;
    int32_t  is_p010;
    int32_t  is_yuv444;
    void    *d3d11_device; /* ID3D11Device* (must stay alive until nvenc_enc_destroy) */
} NvencEncConfig;

typedef struct NvencEncPacket {
    uint8_t *data;
    size_t   size;
    int64_t  pts_us;
    int32_t  is_keyframe;
} NvencEncPacket;

int nvenc_enc_create(
    const NvencEncConfig *cfg,
    NvencEncoder        **out_enc,
    uint32_t             *out_driver_api_version,
    char                 *err_buf,
    size_t                err_cap
);

int nvenc_enc_encode_d3d11(
    NvencEncoder   *enc,
    void           *d3d11_texture,
    int64_t         pts_us,
    int32_t         force_idr,
    NvencEncPacket *out_pkt,
    char           *err_buf,
    size_t          err_cap
);

int nvenc_enc_reconfigure_bitrate(
    NvencEncoder *enc,
    uint32_t      bitrate_bps,
    uint32_t      fps,
    char         *err_buf,
    size_t        err_cap
);

int nvenc_enc_set_rc_profile(
    NvencEncoder *enc,
    int32_t       rc_profile,
    char         *err_buf,
    size_t        err_cap
);

void nvenc_enc_packet_free(NvencEncPacket *pkt);
int  nvenc_enc_is_zero_copy(const NvencEncoder *enc);
int  nvenc_enc_supports_dynamic_rate(const NvencEncoder *enc);
void nvenc_enc_destroy(NvencEncoder *enc);

#ifdef __cplusplus
}
#endif

#endif /* FLUXDESK_NVENC_BRIDGE_H */

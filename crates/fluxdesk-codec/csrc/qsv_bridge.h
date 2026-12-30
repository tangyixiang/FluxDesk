#ifndef FLUXDESK_QSV_BRIDGE_H
#define FLUXDESK_QSV_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    QSV_BRIDGE_CODEC_H264 = 1,
    QSV_BRIDGE_CODEC_HEVC = 2,
};

/* Mirrors FF_STATUS_*, AMF_BRIDGE_*, and NVENC_BRIDGE_* for uniform error mapping. */
enum {
    QSV_BRIDGE_OK                  = 0,
    QSV_BRIDGE_NEED_MORE_INPUT     = 1,
    QSV_BRIDGE_ERR_INIT            = -1,
    QSV_BRIDGE_ERR_UNSUPPORTED_RES = -2,
    QSV_BRIDGE_ERR_DEVICE_LOST     = -3,
    QSV_BRIDGE_ERR_RUNTIME         = -4,
};

typedef struct QsvEncoder QsvEncoder;

typedef struct QsvEncConfig {
    int32_t  codec;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t bitrate_bps;
    int32_t  is_p010;
    void    *d3d11_device; /* ID3D11Device* (must stay alive until qsv_enc_destroy) */
} QsvEncConfig;

typedef struct QsvEncInfo {
    uint16_t api_major;
    uint16_t api_minor;
    int32_t  low_power;
    int32_t  used_vpl_dispatcher;
    int32_t  dyn_rate_supported;
} QsvEncInfo;

typedef struct QsvEncPacket {
    uint8_t *data;
    size_t   size;
    int64_t  pts_us;
    int32_t  is_keyframe;
} QsvEncPacket;

int qsv_enc_create(
    const QsvEncConfig *cfg,
    QsvEncoder        **out_enc,
    QsvEncInfo         *out_info,
    char               *err_buf,
    size_t              err_cap
);

int qsv_enc_encode_d3d11(
    QsvEncoder   *enc,
    void         *d3d11_texture,
    int64_t       pts_us,
    int32_t       force_idr,
    QsvEncPacket *out_pkt,
    char         *err_buf,
    size_t        err_cap
);

int qsv_enc_reconfigure_bitrate(
    QsvEncoder *enc,
    uint32_t    bitrate_bps,
    uint32_t    fps,
    char       *err_buf,
    size_t      err_cap
);

void qsv_enc_packet_free(QsvEncPacket *pkt);
int  qsv_enc_is_zero_copy(const QsvEncoder *enc);
int  qsv_enc_supports_dynamic_rate(const QsvEncoder *enc);
void qsv_enc_destroy(QsvEncoder *enc);

#ifdef __cplusplus
}
#endif

#endif /* FLUXDESK_QSV_BRIDGE_H */

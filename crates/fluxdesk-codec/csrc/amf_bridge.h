#ifndef FLUXDESK_AMF_BRIDGE_H
#define FLUXDESK_AMF_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    AMF_BRIDGE_CODEC_H264 = 1,
    AMF_BRIDGE_CODEC_HEVC = 2,
};

/* Mirrors FF_STATUS_* in ff_bridge.h so status mapping stays uniform. */
enum {
    AMF_BRIDGE_OK                  = 0,
    AMF_BRIDGE_NEED_MORE_INPUT     = 1,
    AMF_BRIDGE_ERR_INIT            = -1,
    AMF_BRIDGE_ERR_UNSUPPORTED_RES = -2,
    AMF_BRIDGE_ERR_DEVICE_LOST     = -3,
    AMF_BRIDGE_ERR_RUNTIME         = -4,
};

typedef struct AmfEncoder AmfEncoder;

typedef struct AmfEncConfig {
    int32_t  codec;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t bitrate_bps;
    int32_t  is_p010;
    void    *d3d11_device; /* ID3D11Device* (must stay alive until amf_enc_destroy) */
} AmfEncConfig;

typedef struct AmfEncPacket {
    uint8_t *data;
    size_t   size;
    int64_t  pts_us;
    int32_t  is_keyframe;
    void    *_amf_buf; /* internal AMFBuffer* released by amf_enc_packet_free */
} AmfEncPacket;

int amf_enc_create(
    const AmfEncConfig *cfg,
    AmfEncoder        **out_enc,
    uint64_t           *out_runtime_version,
    char               *err_buf,
    size_t              err_cap
);

int amf_enc_encode_d3d11(
    AmfEncoder   *enc,
    void         *d3d11_texture,
    int64_t       pts_us,
    int32_t       force_idr,
    AmfEncPacket *out_pkt,
    char         *err_buf,
    size_t        err_cap
);

int amf_enc_reconfigure_bitrate(
    AmfEncoder *enc,
    uint32_t    bitrate_bps,
    uint32_t    fps,
    char       *err_buf,
    size_t      err_cap
);

int amf_enc_drain(
    AmfEncoder   *enc,
    AmfEncPacket *out_pkt,
    char         *err_buf,
    size_t        err_cap
);

void amf_enc_packet_free(AmfEncPacket *pkt);
int  amf_enc_is_zero_copy(const AmfEncoder *enc);
const char *amf_enc_color_diag(const AmfEncoder *enc);
void amf_enc_destroy(AmfEncoder *enc);

#ifdef __cplusplus
}
#endif

#endif /* FLUXDESK_AMF_BRIDGE_H */

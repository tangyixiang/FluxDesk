#ifndef FLUXDESK_FF_BRIDGE_H
#define FLUXDESK_FF_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    FF_CODEC_H264 = 1,
    FF_CODEC_HEVC = 2,
    FF_CODEC_VP9  = 3,
};

enum {
    FF_BACKEND_NVENC    = 1,
    FF_BACKEND_AMF      = 2,
    FF_BACKEND_QSV      = 3,
    FF_BACKEND_OPENH264 = 4,
    FF_BACKEND_VPX      = 5,
    FF_BACKEND_D3D11VA  = 6,
    FF_BACKEND_SW       = 7,
    FF_BACKEND_MF       = 8,
};

enum {
    FF_STATUS_OK                  = 0,
    FF_STATUS_NEED_MORE_INPUT     = 1,
    FF_STATUS_ERR_INIT            = -1,
    FF_STATUS_ERR_UNSUPPORTED_RES = -2,
    FF_STATUS_ERR_DEVICE_LOST     = -3,
    FF_STATUS_ERR_RUNTIME         = -4,
};

typedef struct FfEncoder FfEncoder;
typedef struct FfDecoder FfDecoder;

typedef struct FfEncConfig {
    int32_t  codec;
    int32_t  backend;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t bitrate_bps;
    int32_t  is_p010;
    int32_t  is_yuv444;
    void    *d3d11_device; /* ID3D11Device* for HW backends; NULL for SW/MF */
} FfEncConfig;

typedef struct FfEncPacket {
    uint8_t *data;
    size_t   size;
    int64_t  pts_us;
    int32_t  is_keyframe;
    void    *_avpkt; /* internal AVPacket* released by ff_enc_packet_free */
} FfEncPacket;

typedef struct FfDecConfig {
    int32_t  codec;
    int32_t  backend;
    uint32_t width;
    uint32_t height;
    void    *d3d11_device; /* ID3D11Device* for D3D11VA; NULL for SW */
} FfDecConfig;

typedef struct FfDecFrame {
    int32_t        is_d3d11;
    int32_t        is_yuv444;
    void          *d3d11_texture;     /* ID3D11Texture2D* when is_d3d11 != 0 */
    uint32_t       array_slice;
    void          *keepalive_avframe; /* AVFrame* freed via ff_frame_unref */
    const uint8_t *y_plane;           /* CPU NV12/YUV444P Y plane (valid until next decode/destroy) */
    const uint8_t *uv_plane;          /* CPU NV12 UV plane (valid until next decode/destroy) */
    const uint8_t *u_plane;           /* CPU YUV444P U plane when is_yuv444 != 0 */
    const uint8_t *v_plane;           /* CPU YUV444P V plane when is_yuv444 != 0 */
    uint32_t       y_stride;
    uint32_t       uv_stride;
    uint32_t       u_stride;
    uint32_t       v_stride;
    uint32_t       width;
    uint32_t       height;
    int64_t        pts_us;
    int32_t        is_full_range;
    int32_t        color_range;
    int32_t        ctx_color_range;
    int32_t        colorspace;
    int32_t        color_primaries;
    int32_t        color_trc;
    int32_t        av_pix_fmt;
} FfDecFrame;

int ff_enc_create(
    const FfEncConfig *cfg,
    FfEncoder        **out_enc,
    char              *err_buf,
    size_t             err_cap
);

int ff_enc_encode_d3d11(
    FfEncoder   *enc,
    void        *d3d11_texture,
    uint32_t     subresource,
    int64_t      pts_us,
    int32_t      force_idr,
    FfEncPacket *out_pkt,
    char        *err_buf,
    size_t       err_cap
);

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
);

int ff_enc_reconfigure_bitrate(
    FfEncoder *enc,
    uint32_t   bitrate_bps,
    uint32_t   fps,
    char      *err_buf,
    size_t     err_cap
);

int ff_enc_drain(
    FfEncoder   *enc,
    FfEncPacket *out_pkt,
    char        *err_buf,
    size_t       err_cap
);

void ff_enc_packet_free(FfEncPacket *pkt);
void ff_enc_destroy(FfEncoder *enc);

int ff_dec_create(
    const FfDecConfig *cfg,
    FfDecoder        **out_dec,
    char              *err_buf,
    size_t             err_cap
);

int ff_dec_decode(
    FfDecoder     *dec,
    const uint8_t *data,
    size_t         size,
    int64_t        pts_us,
    FfDecFrame    *out_frame,
    char          *err_buf,
    size_t         err_cap
);

void ff_dec_flush(FfDecoder *dec);
void ff_dec_destroy(FfDecoder *dec);

void ff_frame_unref(void *avframe_ptr);
void ff_strerror(int errnum, char *buf, size_t cap);

#ifdef __cplusplus
}
#endif

#endif /* FLUXDESK_FF_BRIDGE_H */

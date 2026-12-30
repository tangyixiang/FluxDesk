#ifdef _WIN32
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <winreg.h>
#include <d3d11.h>
#include <d3d10.h>
#include <dxgi.h>
#endif

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32

#define MFX_DEPRECATED_OFF

#ifdef _MSC_VER
#pragma warning(push, 0)
#elif defined(__clang__)
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunused-variable"
#pragma clang diagnostic ignored "-Wunused-parameter"
#pragma clang diagnostic ignored "-Wpedantic"
#endif

#include <oneVPL/mfxvideo.h>
#include <oneVPL/mfxdispatcher.h>

#ifdef _MSC_VER
#pragma warning(pop)
#elif defined(__clang__)
#pragma clang diagnostic pop
#endif

#endif /* _WIN32 */

#include "qsv_bridge.h"

#ifdef _WIN32

/* {9B7E4E00-342C-4106-A19F-4F2704F689F0} */
static const GUID FLUXDESK_QSV_IID_ID3D10Multithread = {
    0x9b7e4e00, 0x342c, 0x4106, { 0xa1, 0x9f, 0x4f, 0x27, 0x04, 0xf6, 0x89, 0xf0 }
};

/* {54EC77FA-1377-44E6-8C32-88FD5F44C84C} */
static const GUID FLUXDESK_QSV_IID_IDXGIDevice = {
    0x54ec77fa, 0x1377, 0x44e6, { 0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c }
};

#define INTEL_PCI_VENDOR_ID 0x8086u
#define QSV_BRC_MULTIPLIER_DEFAULT 4u
#define QSV_MIN_BITSTREAM_BYTES (1024u * 1024u)
#define QSV_MAX_BITSTREAM_BYTES (32u * 1024u * 1024u)
#define QSV_MAX_EXT_BUFFERS 6

typedef mfxLoader (MFX_CDECL *PFN_MFXLoad)(void);
typedef void      (MFX_CDECL *PFN_MFXUnload)(mfxLoader loader);
typedef mfxConfig (MFX_CDECL *PFN_MFXCreateConfig)(mfxLoader loader);
typedef mfxStatus (MFX_CDECL *PFN_MFXSetConfigFilterProperty)(mfxConfig config, const mfxU8 *name, mfxVariant value);
typedef mfxStatus (MFX_CDECL *PFN_MFXEnumImplementations)(mfxLoader loader, mfxU32 i, mfxImplCapsDeliveryFormat format, mfxHDL *idesc);
typedef mfxStatus (MFX_CDECL *PFN_MFXCreateSession)(mfxLoader loader, mfxU32 i, mfxSession *session);
typedef mfxStatus (MFX_CDECL *PFN_MFXDispReleaseImplDescription)(mfxLoader loader, mfxHDL hdl);
typedef mfxStatus (MFX_CDECL *PFN_MFXInitialize)(mfxInitializationParam par, mfxSession *session);
typedef mfxStatus (MFX_CDECL *PFN_MFXInitEx)(mfxInitParam par, mfxSession *session);
typedef mfxStatus (MFX_CDECL *PFN_MFXClose)(mfxSession session);
typedef mfxStatus (MFX_CDECL *PFN_MFXQueryIMPL)(mfxSession session, mfxIMPL *impl);
typedef mfxStatus (MFX_CDECL *PFN_MFXQueryVersion)(mfxSession session, mfxVersion *version);
typedef mfxStatus (MFX_CDECL *PFN_MFXVideoCORE_SetFrameAllocator)(mfxSession session, mfxFrameAllocator *allocator);
typedef mfxStatus (MFX_CDECL *PFN_MFXVideoCORE_SetHandle)(mfxSession session, mfxHandleType type, mfxHDL hdl);
typedef mfxStatus (MFX_CDECL *PFN_MFXVideoCORE_SyncOperation)(mfxSession session, mfxSyncPoint syncp, mfxU32 wait);
typedef mfxStatus (MFX_CDECL *PFN_MFXVideoENCODE_Query)(mfxSession session, mfxVideoParam *in, mfxVideoParam *out);
typedef mfxStatus (MFX_CDECL *PFN_MFXVideoENCODE_QueryIOSurf)(mfxSession session, mfxVideoParam *par, mfxFrameAllocRequest *request);
typedef mfxStatus (MFX_CDECL *PFN_MFXVideoENCODE_Init)(mfxSession session, mfxVideoParam *par);
typedef mfxStatus (MFX_CDECL *PFN_MFXVideoENCODE_Reset)(mfxSession session, mfxVideoParam *par);
typedef mfxStatus (MFX_CDECL *PFN_MFXVideoENCODE_Close)(mfxSession session);
typedef mfxStatus (MFX_CDECL *PFN_MFXVideoENCODE_GetVideoParam)(mfxSession session, mfxVideoParam *par);
typedef mfxStatus (MFX_CDECL *PFN_MFXVideoENCODE_EncodeFrameAsync)(mfxSession session, mfxEncodeCtrl *ctrl, mfxFrameSurface1 *surface, mfxBitstream *bs, mfxSyncPoint *syncp);

typedef struct QsvApi {
    /* oneVPL 2.x dispatcher symbols (optional if direct runtime DLL loaded) */
    PFN_MFXLoad                        MFXLoad;
    PFN_MFXUnload                      MFXUnload;
    PFN_MFXCreateConfig                MFXCreateConfig;
    PFN_MFXSetConfigFilterProperty     MFXSetConfigFilterProperty;
    PFN_MFXEnumImplementations         MFXEnumImplementations;
    PFN_MFXCreateSession               MFXCreateSession;
    PFN_MFXDispReleaseImplDescription  MFXDispReleaseImplDescription;
    /* Direct runtime creation symbols */
    PFN_MFXInitialize                  MFXInitialize;
    PFN_MFXInitEx                      MFXInitEx;
    /* Core & Encode symbols (required) */
    PFN_MFXClose                       MFXClose;
    PFN_MFXQueryIMPL                   MFXQueryIMPL;
    PFN_MFXQueryVersion                MFXQueryVersion;
    PFN_MFXVideoCORE_SetFrameAllocator MFXVideoCORE_SetFrameAllocator;
    PFN_MFXVideoCORE_SetHandle         MFXVideoCORE_SetHandle;
    PFN_MFXVideoCORE_SyncOperation     MFXVideoCORE_SyncOperation;
    PFN_MFXVideoENCODE_Query           MFXVideoENCODE_Query;
    PFN_MFXVideoENCODE_QueryIOSurf     MFXVideoENCODE_QueryIOSurf;
    PFN_MFXVideoENCODE_Init            MFXVideoENCODE_Init;
    PFN_MFXVideoENCODE_Reset           MFXVideoENCODE_Reset;
    PFN_MFXVideoENCODE_Close           MFXVideoENCODE_Close;
    PFN_MFXVideoENCODE_GetVideoParam   MFXVideoENCODE_GetVideoParam;
    PFN_MFXVideoENCODE_EncodeFrameAsync MFXVideoENCODE_EncodeFrameAsync;
} QsvApi;

typedef struct QsvMid {
    ID3D11Texture2D *tex;
    ID3D11Buffer    *buf;
    UINT             subresource;
} QsvMid;

typedef struct QsvAllocBlock {
    mfxMemId             *mids;
    QsvMid               *entries;
    mfxU16                count;
    struct QsvAllocBlock *next;
} QsvAllocBlock;

typedef struct QsvD3D11Allocator {
    mfxFrameAllocator  mfx_alloc;
    ID3D11Device      *d3d_dev;
    ID3D11DeviceContext *d3d_ctx;
    ID3D10Multithread *d3d_mt;
    QsvAllocBlock     *blocks;
} QsvD3D11Allocator;

struct QsvEncoder {
    int32_t              codec;
    uint32_t             width;
    uint32_t             height;
    uint32_t             aligned_w;
    uint32_t             aligned_h;
    uint32_t             fps;
    uint32_t             bitrate_bps;
    int32_t              is_p010;
    int32_t              variant;
    int32_t              use_co2;
    int32_t              low_power;
    int32_t              used_vpl_dispatcher;
    int32_t              dyn_bitrate_supported;
    int32_t              encoder_inited;
    uint16_t             brc_multiplier;
    uint32_t             frame_idx;
    DXGI_FORMAT          expected_dxgi_fmt;
    mfxVersion           api_version;

    HMODULE              dll;
    QsvApi               api;
    mfxLoader            loader;
    mfxSession           session;

    ID3D11Device        *d3d_dev;
    ID3D11DeviceContext *d3d_ctx;
    ID3D10Multithread   *d3d_mt;
    QsvD3D11Allocator    allocator;

    mfxVideoParam            video_param;
    mfxExtCodingOption       ext_co;
    mfxExtCodingOption2      ext_co2;
    mfxExtVideoSignalInfo    ext_vsi;
    mfxExtBuffer            *ext_bufs[QSV_MAX_EXT_BUFFERS];

    mfxFrameAllocResponse    input_resp;
    mfxFrameSurface1        *input_surfaces;
    uint16_t                 num_input_surfaces;
    uint16_t                 next_surface_idx;

    /* 32-byte aligned bitstream staging buffer for MFXVideoENCODE_EncodeFrameAsync. */
    uint8_t                 *bs_raw;
    mfxBitstream             bs;

    /* Cached Annex-B VPS/SPS/PPS headers for IDR self-containment fallback. */
    uint8_t                 *cached_hdr;
    size_t                   cached_hdr_len;
};

static uint32_t qsv_align16(uint32_t v) {
    return (v + 15u) & ~15u;
}

static const char *mfx_status_name(mfxStatus st) {
    switch (st) {
    case MFX_ERR_NONE: return "MFX_ERR_NONE";
    case MFX_ERR_UNKNOWN: return "MFX_ERR_UNKNOWN";
    case MFX_ERR_NULL_PTR: return "MFX_ERR_NULL_PTR";
    case MFX_ERR_UNSUPPORTED: return "MFX_ERR_UNSUPPORTED";
    case MFX_ERR_MEMORY_ALLOC: return "MFX_ERR_MEMORY_ALLOC";
    case MFX_ERR_NOT_ENOUGH_BUFFER: return "MFX_ERR_NOT_ENOUGH_BUFFER";
    case MFX_ERR_INVALID_HANDLE: return "MFX_ERR_INVALID_HANDLE";
    case MFX_ERR_LOCK_MEMORY: return "MFX_ERR_LOCK_MEMORY";
    case MFX_ERR_NOT_INITIALIZED: return "MFX_ERR_NOT_INITIALIZED";
    case MFX_ERR_NOT_FOUND: return "MFX_ERR_NOT_FOUND";
    case MFX_ERR_MORE_DATA: return "MFX_ERR_MORE_DATA";
    case MFX_ERR_MORE_SURFACE: return "MFX_ERR_MORE_SURFACE";
    case MFX_ERR_ABORTED: return "MFX_ERR_ABORTED";
    case MFX_ERR_DEVICE_LOST: return "MFX_ERR_DEVICE_LOST";
    case MFX_ERR_INCOMPATIBLE_VIDEO_PARAM: return "MFX_ERR_INCOMPATIBLE_VIDEO_PARAM";
    case MFX_ERR_INVALID_VIDEO_PARAM: return "MFX_ERR_INVALID_VIDEO_PARAM";
    case MFX_ERR_UNDEFINED_BEHAVIOR: return "MFX_ERR_UNDEFINED_BEHAVIOR";
    case MFX_ERR_DEVICE_FAILED: return "MFX_ERR_DEVICE_FAILED";
    case MFX_ERR_GPU_HANG: return "MFX_ERR_GPU_HANG";
    case MFX_WRN_IN_EXECUTION: return "MFX_WRN_IN_EXECUTION";
    case MFX_WRN_DEVICE_BUSY: return "MFX_WRN_DEVICE_BUSY";
    case MFX_WRN_VIDEO_PARAM_CHANGED: return "MFX_WRN_VIDEO_PARAM_CHANGED";
    case MFX_WRN_PARTIAL_ACCELERATION: return "MFX_WRN_PARTIAL_ACCELERATION";
    case MFX_WRN_INCOMPATIBLE_VIDEO_PARAM: return "MFX_WRN_INCOMPATIBLE_VIDEO_PARAM";
    default: return "MFX_STATUS";
    }
}

static void set_qsv_err(char *buf, size_t cap, const char *msg, mfxStatus st) {
    if (!buf || cap == 0) {
        return;
    }
    if (st != MFX_ERR_NONE) {
        snprintf(
            buf,
            cap,
            "%s (%s=%d)",
            msg ? msg : "QSV error",
            mfx_status_name(st),
            (int)st
        );
    } else {
        snprintf(buf, cap, "%s", msg ? msg : "QSV error");
    }
    buf[cap - 1] = '\0';
}

static int qsv_check_device_lost(ID3D11Device *dev) {
    if (!dev) {
        return 0;
    }
    return ID3D11Device_GetDeviceRemovedReason(dev) != S_OK;
}

static void qsv_lock_d3d(ID3D10Multithread *mt) {
    if (mt) {
        ID3D10Multithread_Enter(mt);
    }
}

static void qsv_unlock_d3d(ID3D10Multithread *mt) {
    if (mt) {
        ID3D10Multithread_Leave(mt);
    }
}

static uint16_t qsv_scale_brc_u16(uint32_t value, uint16_t mult) {
    uint32_t m = mult > 0 ? (uint32_t)mult : 1u;
    uint32_t scaled = (value + m - 1u) / m;
    if (scaled < 1u) {
        scaled = 1u;
    }
    if (scaled > 65535u) {
        scaled = 65535u;
    }
    return (uint16_t)scaled;
}

static uint32_t qsv_compute_max_frame_bytes(uint32_t target_bps) {
    /* ~100ms of target bitrate (matches native AMF AU cap), preventing 4K keyframe bursts from
       overflowing shallow router queues while keeping text and motion crisp. */
    uint64_t bytes = ((uint64_t)target_bps / 8u) / 10u;
    if (bytes < 175u * 1024u) {
        bytes = 175u * 1024u;
    }
    if (bytes > 600u * 1024u) {
        bytes = 600u * 1024u;
    }
    return (uint32_t)bytes;
}

/* Allocates a 32-byte aligned buffer for mfxBitstream::Data without platform-specific helpers. */
static int qsv_realloc_bitstream(QsvEncoder *enc, uint32_t new_max_len) {
    if (new_max_len < QSV_MIN_BITSTREAM_BYTES) {
        new_max_len = QSV_MIN_BITSTREAM_BYTES;
    }
    if (new_max_len > QSV_MAX_BITSTREAM_BYTES) {
        return 0;
    }
    uint8_t *raw = (uint8_t *)malloc((size_t)new_max_len + 64u);
    if (!raw) {
        return 0;
    }
    uintptr_t aligned_addr = ((uintptr_t)raw + 31u) & ~(uintptr_t)31u;
    uint8_t *aligned_ptr = (uint8_t *)aligned_addr;

    if (enc->bs.Data && enc->bs.DataLength > 0) {
        uint32_t copy_len = enc->bs.DataLength;
        if (copy_len > new_max_len) {
            copy_len = new_max_len;
        }
        memcpy(aligned_ptr, enc->bs.Data + enc->bs.DataOffset, copy_len);
        enc->bs.DataOffset = 0;
        enc->bs.DataLength = copy_len;
    } else {
        enc->bs.DataOffset = 0;
        enc->bs.DataLength = 0;
    }

    free(enc->bs_raw);
    enc->bs_raw = raw;
    enc->bs.Data = aligned_ptr;
    enc->bs.MaxLength = new_max_len;
    return 1;
}

/* ---------- Custom D3D11 mfxFrameAllocator ---------- */

static DXGI_FORMAT qsv_fourcc_to_dxgi(mfxU32 fourcc) {
    switch (fourcc) {
    case MFX_FOURCC_NV12:       return DXGI_FORMAT_NV12;
    case MFX_FOURCC_P010:       return DXGI_FORMAT_P010;
    case MFX_FOURCC_P8_TEXTURE: return DXGI_FORMAT_P8;
    case MFX_FOURCC_RGB4:       return DXGI_FORMAT_B8G8R8A8_UNORM;
    default:                    return DXGI_FORMAT_UNKNOWN;
    }
}

static HRESULT qsv_create_surface_texture(
    ID3D11Device     *dev,
    UINT              width,
    UINT              height,
    DXGI_FORMAT       fmt,
    mfxU16            mem_type,
    ID3D11Texture2D **out_tex
) {
    D3D11_TEXTURE2D_DESC desc;
    memset(&desc, 0, sizeof(desc));
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = fmt;
    desc.SampleDesc.Count = 1;
    desc.SampleDesc.Quality = 0;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.CPUAccessFlags = 0;
    desc.MiscFlags = 0;

    if (fmt == DXGI_FORMAT_P8) {
        desc.BindFlags = 0;
        return ID3D11Device_CreateTexture2D(dev, &desc, NULL, out_tex);
    }

    UINT candidates[4];
    int n_cand = 0;
    if (mem_type & MFX_MEMTYPE_VIDEO_MEMORY_DECODER_TARGET) {
        candidates[n_cand++] = D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE;
        candidates[n_cand++] = D3D11_BIND_DECODER;
        candidates[n_cand++] = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        candidates[n_cand++] = 0;
    } else {
        candidates[n_cand++] = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        candidates[n_cand++] = D3D11_BIND_RENDER_TARGET;
        candidates[n_cand++] = D3D11_BIND_DECODER;
        candidates[n_cand++] = 0;
    }

    HRESULT hr = E_FAIL;
    for (int i = 0; i < n_cand; ++i) {
        desc.BindFlags = candidates[i];
        hr = ID3D11Device_CreateTexture2D(dev, &desc, NULL, out_tex);
        if (SUCCEEDED(hr) && *out_tex) {
            return hr;
        }
    }
    return hr;
}

static void qsv_release_block(QsvD3D11Allocator *alloc, QsvAllocBlock *blk) {
    if (!blk) {
        return;
    }
    if (blk->entries) {
        qsv_lock_d3d(alloc ? alloc->d3d_mt : NULL);
        for (mfxU16 i = 0; i < blk->count; ++i) {
            if (blk->entries[i].tex) {
                ID3D11Texture2D_Release(blk->entries[i].tex);
                blk->entries[i].tex = NULL;
            }
            if (blk->entries[i].buf) {
                ID3D11Buffer_Release(blk->entries[i].buf);
                blk->entries[i].buf = NULL;
            }
        }
        qsv_unlock_d3d(alloc ? alloc->d3d_mt : NULL);
        free(blk->entries);
    }
    free(blk->mids);
    free(blk);
}

static mfxStatus MFX_CDECL qsv_alloc_alloc(
    mfxHDL                 pthis,
    mfxFrameAllocRequest  *request,
    mfxFrameAllocResponse *response
) {
    QsvD3D11Allocator *alloc = (QsvD3D11Allocator *)pthis;
    if (!alloc || !alloc->d3d_dev || !request || !response) {
        return MFX_ERR_NULL_PTR;
    }
    memset(response, 0, sizeof(*response));

    if ((request->Type & MFX_MEMTYPE_SYSTEM_MEMORY) &&
        !(request->Type & (MFX_MEMTYPE_VIDEO_MEMORY_DECODER_TARGET |
                           MFX_MEMTYPE_VIDEO_MEMORY_PROCESSOR_TARGET |
                           MFX_MEMTYPE_VIDEO_MEMORY_ENCODER_TARGET))) {
        return MFX_ERR_UNSUPPORTED;
    }

    mfxU16 count = request->NumFrameSuggested > 0 ? request->NumFrameSuggested : request->NumFrameMin;
    if (count == 0) {
        count = 1;
    }

    QsvAllocBlock *blk = (QsvAllocBlock *)calloc(1, sizeof(QsvAllocBlock));
    if (!blk) {
        return MFX_ERR_MEMORY_ALLOC;
    }
    blk->mids = (mfxMemId *)calloc(count, sizeof(mfxMemId));
    blk->entries = (QsvMid *)calloc(count, sizeof(QsvMid));
    blk->count = count;
    if (!blk->mids || !blk->entries) {
        qsv_release_block(alloc, blk);
        return MFX_ERR_MEMORY_ALLOC;
    }

    qsv_lock_d3d(alloc->d3d_mt);
    HRESULT hr = S_OK;

    if (request->Info.FourCC == MFX_FOURCC_P8) {
        UINT byte_width = (UINT)request->Info.Width * (UINT)request->Info.Height;
        if (byte_width == 0 && request->Info.BufferSize > 0 && request->Info.BufferSize <= 0xFFFFFFFFu) {
            byte_width = (UINT)request->Info.BufferSize;
        }
        if (byte_width == 0) {
            byte_width = 4096u;
        }

        D3D11_BUFFER_DESC bdesc;
        memset(&bdesc, 0, sizeof(bdesc));
        bdesc.ByteWidth = byte_width;
        bdesc.Usage = D3D11_USAGE_STAGING;
        bdesc.BindFlags = 0;
        bdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;

        for (mfxU16 i = 0; i < count; ++i) {
            ID3D11Buffer *buf = NULL;
            hr = ID3D11Device_CreateBuffer(alloc->d3d_dev, &bdesc, NULL, &buf);
            if (FAILED(hr) || !buf) {
                D3D11_BUFFER_DESC fb = bdesc;
                fb.Usage = D3D11_USAGE_DEFAULT;
                fb.BindFlags = D3D11_BIND_SHADER_RESOURCE;
                fb.CPUAccessFlags = 0;
                hr = ID3D11Device_CreateBuffer(alloc->d3d_dev, &fb, NULL, &buf);
            }
            if (FAILED(hr) || !buf) {
                break;
            }
            blk->entries[i].buf = buf;
            blk->entries[i].subresource = 0;
            blk->mids[i] = (mfxMemId)&blk->entries[i];
        }
    } else {
        DXGI_FORMAT fmt = qsv_fourcc_to_dxgi(request->Info.FourCC);
        if (fmt == DXGI_FORMAT_UNKNOWN) {
            qsv_unlock_d3d(alloc->d3d_mt);
            qsv_release_block(alloc, blk);
            return MFX_ERR_UNSUPPORTED;
        }

        UINT w = request->Info.Width > 0 ? (UINT)request->Info.Width : 16u;
        UINT h = request->Info.Height > 0 ? (UINT)request->Info.Height : 16u;
        for (mfxU16 i = 0; i < count; ++i) {
            ID3D11Texture2D *tex = NULL;
            hr = qsv_create_surface_texture(alloc->d3d_dev, w, h, fmt, request->Type, &tex);
            if (FAILED(hr) || !tex) {
                break;
            }
            blk->entries[i].tex = tex;
            blk->entries[i].subresource = 0;
            blk->mids[i] = (mfxMemId)&blk->entries[i];
        }
    }

    qsv_unlock_d3d(alloc->d3d_mt);

    if (FAILED(hr)) {
        qsv_release_block(alloc, blk);
        return MFX_ERR_MEMORY_ALLOC;
    }

    blk->next = alloc->blocks;
    alloc->blocks = blk;

    response->AllocId = request->AllocId;
    response->mids = blk->mids;
    response->NumFrameActual = count;
    return MFX_ERR_NONE;
}

static mfxStatus MFX_CDECL qsv_alloc_lock(
    mfxHDL        pthis,
    mfxMemId      mid,
    mfxFrameData *ptr
) {
    QsvD3D11Allocator *alloc = (QsvD3D11Allocator *)pthis;
    QsvMid *m = (QsvMid *)mid;
    if (!alloc || !alloc->d3d_ctx || !m || !ptr) {
        return MFX_ERR_NULL_PTR;
    }
    /* Only internal MFX_FOURCC_P8 staging buffers support CPU mapping; video textures stay GPU-only. */
    if (!m->buf) {
        return MFX_ERR_UNSUPPORTED;
    }
    D3D11_MAPPED_SUBRESOURCE mapped;
    memset(&mapped, 0, sizeof(mapped));
    qsv_lock_d3d(alloc->d3d_mt);
    HRESULT hr = ID3D11DeviceContext_Map(
        alloc->d3d_ctx,
        (ID3D11Resource *)m->buf,
        0,
        D3D11_MAP_READ,
        0,
        &mapped
    );
    qsv_unlock_d3d(alloc->d3d_mt);
    if (FAILED(hr)) {
        return MFX_ERR_LOCK_MEMORY;
    }
    ptr->Y = (mfxU8 *)mapped.pData;
    ptr->PitchHigh = (mfxU16)(mapped.RowPitch >> 16);
    ptr->PitchLow = (mfxU16)(mapped.RowPitch & 0xFFFFu);
    return MFX_ERR_NONE;
}

static mfxStatus MFX_CDECL qsv_alloc_unlock(
    mfxHDL        pthis,
    mfxMemId      mid,
    mfxFrameData *ptr
) {
    QsvD3D11Allocator *alloc = (QsvD3D11Allocator *)pthis;
    QsvMid *m = (QsvMid *)mid;
    if (!alloc || !alloc->d3d_ctx || !m) {
        return MFX_ERR_NULL_PTR;
    }
    if (!m->buf) {
        return MFX_ERR_UNSUPPORTED;
    }
    qsv_lock_d3d(alloc->d3d_mt);
    ID3D11DeviceContext_Unmap(alloc->d3d_ctx, (ID3D11Resource *)m->buf, 0);
    qsv_unlock_d3d(alloc->d3d_mt);
    if (ptr) {
        ptr->Y = NULL;
        ptr->UV = NULL;
        ptr->PitchHigh = 0;
        ptr->PitchLow = 0;
    }
    return MFX_ERR_NONE;
}

static mfxStatus MFX_CDECL qsv_alloc_get_hdl(
    mfxHDL   pthis,
    mfxMemId mid,
    mfxHDL  *handle
) {
    (void)pthis;
    QsvMid *m = (QsvMid *)mid;
    if (!m || !handle) {
        return MFX_ERR_NULL_PTR;
    }
    mfxHDLPair *pair = (mfxHDLPair *)handle;
    pair->first = m->tex ? (mfxHDL)m->tex : (mfxHDL)m->buf;
    pair->second = (mfxHDL)(uintptr_t)m->subresource;
    return MFX_ERR_NONE;
}

static mfxStatus MFX_CDECL qsv_alloc_free(
    mfxHDL                 pthis,
    mfxFrameAllocResponse *response
) {
    QsvD3D11Allocator *alloc = (QsvD3D11Allocator *)pthis;
    if (!alloc || !response) {
        return MFX_ERR_NULL_PTR;
    }
    if (!response->mids) {
        response->NumFrameActual = 0;
        return MFX_ERR_NONE;
    }

    QsvAllocBlock **pp = &alloc->blocks;
    while (*pp) {
        if ((*pp)->mids == response->mids) {
            QsvAllocBlock *target = *pp;
            *pp = target->next;
            qsv_release_block(alloc, target);
            response->mids = NULL;
            response->NumFrameActual = 0;
            return MFX_ERR_NONE;
        }
        pp = &(*pp)->next;
    }

    response->mids = NULL;
    response->NumFrameActual = 0;
    return MFX_ERR_NONE;
}

static void qsv_allocator_cleanup(QsvD3D11Allocator *alloc) {
    if (!alloc) {
        return;
    }
    while (alloc->blocks) {
        QsvAllocBlock *blk = alloc->blocks;
        alloc->blocks = blk->next;
        qsv_release_block(alloc, blk);
    }
}

/* ---------- Runtime DLL Loader (Tier 1: libvpl/vpl dispatcher, Tier 2: direct driver DLL) ---------- */

static int qsv_resolve_core_symbols(HMODULE dll, QsvApi *api) {
    memset(api, 0, sizeof(*api));

    api->MFXLoad = (PFN_MFXLoad)GetProcAddress(dll, "MFXLoad");
    api->MFXUnload = (PFN_MFXUnload)GetProcAddress(dll, "MFXUnload");
    api->MFXCreateConfig = (PFN_MFXCreateConfig)GetProcAddress(dll, "MFXCreateConfig");
    api->MFXSetConfigFilterProperty =
        (PFN_MFXSetConfigFilterProperty)GetProcAddress(dll, "MFXSetConfigFilterProperty");
    api->MFXEnumImplementations =
        (PFN_MFXEnumImplementations)GetProcAddress(dll, "MFXEnumImplementations");
    api->MFXCreateSession = (PFN_MFXCreateSession)GetProcAddress(dll, "MFXCreateSession");
    api->MFXDispReleaseImplDescription =
        (PFN_MFXDispReleaseImplDescription)GetProcAddress(dll, "MFXDispReleaseImplDescription");

    api->MFXInitialize = (PFN_MFXInitialize)GetProcAddress(dll, "MFXInitialize");
    api->MFXInitEx = (PFN_MFXInitEx)GetProcAddress(dll, "MFXInitEx");

    api->MFXClose = (PFN_MFXClose)GetProcAddress(dll, "MFXClose");
    api->MFXQueryIMPL = (PFN_MFXQueryIMPL)GetProcAddress(dll, "MFXQueryIMPL");
    api->MFXQueryVersion = (PFN_MFXQueryVersion)GetProcAddress(dll, "MFXQueryVersion");
    api->MFXVideoCORE_SetFrameAllocator =
        (PFN_MFXVideoCORE_SetFrameAllocator)GetProcAddress(dll, "MFXVideoCORE_SetFrameAllocator");
    api->MFXVideoCORE_SetHandle =
        (PFN_MFXVideoCORE_SetHandle)GetProcAddress(dll, "MFXVideoCORE_SetHandle");
    api->MFXVideoCORE_SyncOperation =
        (PFN_MFXVideoCORE_SyncOperation)GetProcAddress(dll, "MFXVideoCORE_SyncOperation");
    api->MFXVideoENCODE_Query =
        (PFN_MFXVideoENCODE_Query)GetProcAddress(dll, "MFXVideoENCODE_Query");
    api->MFXVideoENCODE_QueryIOSurf =
        (PFN_MFXVideoENCODE_QueryIOSurf)GetProcAddress(dll, "MFXVideoENCODE_QueryIOSurf");
    api->MFXVideoENCODE_Init =
        (PFN_MFXVideoENCODE_Init)GetProcAddress(dll, "MFXVideoENCODE_Init");
    api->MFXVideoENCODE_Reset =
        (PFN_MFXVideoENCODE_Reset)GetProcAddress(dll, "MFXVideoENCODE_Reset");
    api->MFXVideoENCODE_Close =
        (PFN_MFXVideoENCODE_Close)GetProcAddress(dll, "MFXVideoENCODE_Close");
    api->MFXVideoENCODE_GetVideoParam =
        (PFN_MFXVideoENCODE_GetVideoParam)GetProcAddress(dll, "MFXVideoENCODE_GetVideoParam");
    api->MFXVideoENCODE_EncodeFrameAsync =
        (PFN_MFXVideoENCODE_EncodeFrameAsync)GetProcAddress(dll, "MFXVideoENCODE_EncodeFrameAsync");

    int has_core =
        api->MFXClose &&
        api->MFXQueryIMPL &&
        api->MFXQueryVersion &&
        api->MFXVideoCORE_SetFrameAllocator &&
        api->MFXVideoCORE_SetHandle &&
        api->MFXVideoCORE_SyncOperation &&
        api->MFXVideoENCODE_Query &&
        api->MFXVideoENCODE_QueryIOSurf &&
        api->MFXVideoENCODE_Init &&
        api->MFXVideoENCODE_Reset &&
        api->MFXVideoENCODE_Close &&
        api->MFXVideoENCODE_GetVideoParam &&
        api->MFXVideoENCODE_EncodeFrameAsync;

    int has_dispatcher =
        api->MFXLoad &&
        api->MFXUnload &&
        api->MFXCreateConfig &&
        api->MFXSetConfigFilterProperty &&
        api->MFXEnumImplementations &&
        api->MFXCreateSession &&
        api->MFXDispReleaseImplDescription;

    return has_core && (has_dispatcher || api->MFXInitialize || api->MFXInitEx);
}

static int qsv_load_from_registry(HMODULE *out_dll, QsvApi *out_api) {
    HKEY root = NULL;
    if (RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            L"SOFTWARE\\Intel\\MediaSDK\\Dispatch",
            0,
            KEY_READ,
            &root) != ERROR_SUCCESS) {
        return 0;
    }

    int loaded = 0;
    for (DWORD idx = 0; idx < 32 && !loaded; ++idx) {
        wchar_t subname[128];
        DWORD sublen = (DWORD)(sizeof(subname) / sizeof(subname[0]));
        if (RegEnumKeyExW(root, idx, subname, &sublen, NULL, NULL, NULL, NULL) != ERROR_SUCCESS) {
            break;
        }
        HKEY sub = NULL;
        if (RegOpenKeyExW(root, subname, 0, KEY_READ, &sub) != ERROR_SUCCESS) {
            continue;
        }
        wchar_t dll_path[MAX_PATH];
        DWORD path_bytes = (DWORD)sizeof(dll_path);
        DWORD reg_type = 0;
        if (RegQueryValueExW(sub, L"Path", NULL, &reg_type, (LPBYTE)dll_path, &path_bytes) == ERROR_SUCCESS &&
            (reg_type == REG_SZ || reg_type == REG_EXPAND_SZ) &&
            path_bytes >= sizeof(wchar_t)) {
            dll_path[MAX_PATH - 1] = L'\0';
            HMODULE mod = LoadLibraryW(dll_path);
            if (mod) {
                if (qsv_resolve_core_symbols(mod, out_api)) {
                    *out_dll = mod;
                    loaded = 1;
                } else {
                    FreeLibrary(mod);
                }
            }
        }
        RegCloseKey(sub);
    }

    RegCloseKey(root);
    return loaded;
}

static int qsv_load_runtime(HMODULE *out_dll, QsvApi *out_api, int *out_is_dispatcher) {
    static const wchar_t *kDispatcherNames[] = {
        L"libvpl.dll",
        L"vpl.dll",
        L"libvpl-2.dll",
        L"vpl-2.dll",
    };
    for (size_t i = 0; i < sizeof(kDispatcherNames) / sizeof(kDispatcherNames[0]); ++i) {
        HMODULE mod = LoadLibraryW(kDispatcherNames[i]);
        if (mod) {
            if (qsv_resolve_core_symbols(mod, out_api)) {
                *out_dll = mod;
                *out_is_dispatcher = (out_api->MFXLoad != NULL) ? 1 : 0;
                return 1;
            }
            FreeLibrary(mod);
        }
    }

    static const wchar_t *kDirectNames[] = {
        L"libmfx64-gen.dll",
        L"libmfx-gen.dll",
        L"libmfxhw64.dll",
    };
    for (size_t i = 0; i < sizeof(kDirectNames) / sizeof(kDirectNames[0]); ++i) {
        HMODULE mod = LoadLibraryW(kDirectNames[i]);
        if (mod) {
            if (qsv_resolve_core_symbols(mod, out_api)) {
                *out_dll = mod;
                *out_is_dispatcher = 0;
                return 1;
            }
            FreeLibrary(mod);
        }
    }

    if (qsv_load_from_registry(out_dll, out_api)) {
        *out_is_dispatcher = 0;
        return 1;
    }

    return 0;
}

static int qsv_get_device_adapter_luid(ID3D11Device *dev, uint8_t out_luid[8]) {
    if (!dev || !out_luid) {
        return 0;
    }
    IDXGIDevice *dxgi_dev = NULL;
    HRESULT hr = ID3D11Device_QueryInterface(
        dev,
        &FLUXDESK_QSV_IID_IDXGIDevice,
        (void **)&dxgi_dev
    );
    if (FAILED(hr) || !dxgi_dev) {
        return 0;
    }
    IDXGIAdapter *adapter = NULL;
    hr = IDXGIDevice_GetAdapter(dxgi_dev, &adapter);
    IDXGIDevice_Release(dxgi_dev);
    if (FAILED(hr) || !adapter) {
        return 0;
    }
    DXGI_ADAPTER_DESC desc;
    memset(&desc, 0, sizeof(desc));
    hr = IDXGIAdapter_GetDesc(adapter, &desc);
    IDXGIAdapter_Release(adapter);
    if (FAILED(hr)) {
        return 0;
    }
    uint32_t lo = (uint32_t)desc.AdapterLuid.LowPart;
    int32_t hi = (int32_t)desc.AdapterLuid.HighPart;
    memcpy(out_luid, &lo, 4);
    memcpy(out_luid + 4, &hi, 4);
    return 1;
}

static int qsv_add_filter_u32(
    const QsvApi *api,
    mfxLoader     loader,
    const char   *prop_name,
    mfxU32        val
) {
    mfxConfig cfg = api->MFXCreateConfig(loader);
    if (!cfg) {
        return 0;
    }
    mfxVariant v;
    memset(&v, 0, sizeof(v));
    v.Version.Version = MFX_VARIANT_VERSION;
    v.Type = MFX_VARIANT_TYPE_U32;
    v.Data.U32 = val;
    return api->MFXSetConfigFilterProperty(cfg, (const mfxU8 *)prop_name, v) == MFX_ERR_NONE;
}

static mfxStatus qsv_open_session(QsvEncoder *enc, char *err_buf, size_t err_cap) {
    uint8_t adapter_luid[8];
    memset(adapter_luid, 0, sizeof(adapter_luid));
    int has_luid = qsv_get_device_adapter_luid(enc->d3d_dev, adapter_luid);

    if (enc->api.MFXLoad && enc->api.MFXCreateSession) {
        mfxLoader loader = enc->api.MFXLoad();
        if (loader) {
            (void)qsv_add_filter_u32(&enc->api, loader, "mfxImplDescription.Impl", MFX_IMPL_TYPE_HARDWARE);
            (void)qsv_add_filter_u32(
                &enc->api,
                loader,
                "mfxImplDescription.AccelerationMode",
                MFX_ACCEL_MODE_VIA_D3D11
            );
            (void)qsv_add_filter_u32(&enc->api, loader, "mfxImplDescription.VendorID", INTEL_PCI_VENDOR_ID);

            int matched_idx = -1;
            int first_valid_idx = -1;

            for (mfxU32 i = 0; i < 16; ++i) {
                mfxImplDescription *idesc = NULL;
                mfxStatus es = enc->api.MFXEnumImplementations(
                    loader,
                    i,
                    MFX_IMPLCAPS_IMPLDESCSTRUCTURE,
                    (mfxHDL *)&idesc
                );
                if (es == MFX_ERR_NOT_FOUND) {
                    break;
                }
                if (es != MFX_ERR_NONE || !idesc) {
                    continue;
                }
                int ok_hw = (idesc->Impl == MFX_IMPL_TYPE_HARDWARE &&
                             idesc->VendorID == INTEL_PCI_VENDOR_ID);
                enc->api.MFXDispReleaseImplDescription(loader, (mfxHDL)idesc);
                if (!ok_hw) {
                    continue;
                }
                if (first_valid_idx < 0) {
                    first_valid_idx = (int)i;
                }
                if (has_luid && matched_idx < 0) {
                    mfxExtendedDeviceId *ext_dev = NULL;
                    mfxStatus ds = enc->api.MFXEnumImplementations(
                        loader,
                        i,
                        MFX_IMPLCAPS_DEVICE_ID_EXTENDED,
                        (mfxHDL *)&ext_dev
                    );
                    if (ds == MFX_ERR_NONE && ext_dev) {
                        if (ext_dev->LUIDValid &&
                            memcmp(ext_dev->DeviceLUID, adapter_luid, 8) == 0) {
                            matched_idx = (int)i;
                        }
                        enc->api.MFXDispReleaseImplDescription(loader, (mfxHDL)ext_dev);
                    }
                }
                if (matched_idx >= 0) {
                    break;
                }
            }

            mfxU32 chosen = (mfxU32)(matched_idx >= 0 ? matched_idx : (first_valid_idx >= 0 ? first_valid_idx : 0));
            mfxSession sess = NULL;
            mfxStatus cs = enc->api.MFXCreateSession(loader, chosen, &sess);
            if (cs == MFX_ERR_NONE && sess) {
                mfxIMPL impl = MFX_IMPL_UNSUPPORTED;
                if (enc->api.MFXQueryIMPL(sess, &impl) == MFX_ERR_NONE &&
                    MFX_IMPL_BASETYPE(impl) != MFX_IMPL_SOFTWARE) {
                    enc->loader = loader;
                    enc->session = sess;
                    enc->used_vpl_dispatcher = 1;
                    return MFX_ERR_NONE;
                }
                enc->api.MFXClose(sess);
            }
            enc->api.MFXUnload(loader);
        }
    }

    if (enc->api.MFXInitialize) {
        mfxInitializationParam ip;
        memset(&ip, 0, sizeof(ip));
        ip.AccelerationMode = MFX_ACCEL_MODE_VIA_D3D11;
        mfxSession sess = NULL;
        mfxStatus st = enc->api.MFXInitialize(ip, &sess);
        if (st == MFX_ERR_NONE && sess) {
            mfxIMPL impl = MFX_IMPL_UNSUPPORTED;
            if (enc->api.MFXQueryIMPL(sess, &impl) == MFX_ERR_NONE &&
                MFX_IMPL_BASETYPE(impl) != MFX_IMPL_SOFTWARE) {
                enc->session = sess;
                enc->used_vpl_dispatcher = 0;
                return MFX_ERR_NONE;
            }
            enc->api.MFXClose(sess);
        }
    }

    if (enc->api.MFXInitEx) {
        static const mfxIMPL kImplCandidates[] = {
            MFX_IMPL_HARDWARE_ANY | MFX_IMPL_VIA_D3D11,
            MFX_IMPL_HARDWARE     | MFX_IMPL_VIA_D3D11,
            MFX_IMPL_HARDWARE2    | MFX_IMPL_VIA_D3D11,
            MFX_IMPL_HARDWARE3    | MFX_IMPL_VIA_D3D11,
            MFX_IMPL_HARDWARE4    | MFX_IMPL_VIA_D3D11,
        };
        for (size_t i = 0; i < sizeof(kImplCandidates) / sizeof(kImplCandidates[0]); ++i) {
            mfxInitParam ip;
            memset(&ip, 0, sizeof(ip));
            ip.Implementation = kImplCandidates[i];
            ip.Version.Major = 1;
            ip.Version.Minor = 0;
            mfxSession sess = NULL;
            mfxStatus st = enc->api.MFXInitEx(ip, &sess);
            if (st == MFX_ERR_NONE && sess) {
                mfxIMPL impl = MFX_IMPL_UNSUPPORTED;
                if (enc->api.MFXQueryIMPL(sess, &impl) == MFX_ERR_NONE &&
                    MFX_IMPL_BASETYPE(impl) != MFX_IMPL_SOFTWARE) {
                    enc->session = sess;
                    enc->used_vpl_dispatcher = 0;
                    return MFX_ERR_NONE;
                }
                enc->api.MFXClose(sess);
            }
        }
    }

    set_qsv_err(err_buf, err_cap, "no Intel QSV/oneVPL D3D11 hardware session available", MFX_ERR_UNSUPPORTED);
    return MFX_ERR_UNSUPPORTED;
}

/* ---------- Encoder Parameter Configuration & Header Cache ---------- */

static void qsv_build_video_param(
    const QsvEncoder      *enc,
    int                    variant,
    int                    use_co2,
    mfxVideoParam         *out_par,
    mfxExtCodingOption    *out_co,
    mfxExtCodingOption2   *out_co2,
    mfxExtVideoSignalInfo *out_vsi,
    mfxExtBuffer         **ext_bufs
) {
    memset(out_par, 0, sizeof(*out_par));
    memset(out_co, 0, sizeof(*out_co));
    memset(out_co2, 0, sizeof(*out_co2));
    memset(out_vsi, 0, sizeof(*out_vsi));

    uint32_t fps = enc->fps > 0 ? enc->fps : 60u;
    uint32_t target_bps = enc->bitrate_bps >= 250000u ? enc->bitrate_bps : 250000u;
    uint32_t target_kbps = target_bps / 1000u;
    if (target_kbps < 250u) {
        target_kbps = 250u;
    }
    if (target_kbps > 200000u) {
        target_kbps = 200000u;
    }
    int use_cbr = (variant >= 2);
    uint32_t max_kbps = use_cbr ? target_kbps : ((target_kbps * 125u) / 100u);
    if (max_kbps > 240000u) {
        max_kbps = 240000u;
    }

    /* Generous fixed VBV (~0.5s or >= 1024 KB) so live bitrate changes from 4 Mbps to 80+ Mbps
       never need BufferSizeInKB mutations during MFXVideoENCODE_Reset. */
    uint32_t vbv_kb = target_kbps / 16u;
    if (vbv_kb < 1024u) {
        vbv_kb = 1024u;
    }
    if (vbv_kb > 8192u) {
        vbv_kb = 8192u;
    }

    double px_per_sec = (double)enc->width * (double)enc->height * (double)fps;
    int high_throughput = (px_per_sec >= 240000000.0);

    out_par->IOPattern = MFX_IOPATTERN_IN_VIDEO_MEMORY;
    out_par->AsyncDepth = 1;

    out_par->mfx.CodecId = (enc->codec == QSV_BRIDGE_CODEC_HEVC) ? MFX_CODEC_HEVC : MFX_CODEC_AVC;
    if (enc->codec == QSV_BRIDGE_CODEC_HEVC) {
        out_par->mfx.CodecProfile = enc->is_p010 ? MFX_PROFILE_HEVC_MAIN10 : MFX_PROFILE_HEVC_MAIN;
    } else {
        out_par->mfx.CodecProfile = MFX_PROFILE_AVC_HIGH;
    }
    out_par->mfx.TargetUsage =
        (use_cbr || high_throughput) ? MFX_TARGETUSAGE_BEST_SPEED : MFX_TARGETUSAGE_BALANCED;

    /* Variant 0: VDEnc LowPower=ON (11th Gen+/Xe/Arc fast fixed-function path).
       Variant 1: VME LowPower=OFF (6th-10th Gen HEVC compatibility).
       Variant 2: Driver default LowPower=UNKNOWN + CBR minimal fallback. */
    if (variant == 0) {
        out_par->mfx.LowPower = MFX_CODINGOPTION_ON;
    } else if (variant == 1) {
        out_par->mfx.LowPower = MFX_CODINGOPTION_OFF;
    } else {
        out_par->mfx.LowPower = MFX_CODINGOPTION_UNKNOWN;
    }

    out_par->mfx.GopPicSize = 0xFFFF;
    out_par->mfx.GopRefDist = 1;
    out_par->mfx.GopOptFlag = MFX_GOP_CLOSED;
    /* H.264: IdrInterval=0 means every I-frame is IDR; HEVC: IdrInterval=1 means every I-frame is IDR. */
    out_par->mfx.IdrInterval = (enc->codec == QSV_BRIDGE_CODEC_HEVC) ? 1 : 0;
    out_par->mfx.NumRefFrame = 1;
    out_par->mfx.NumSlice = 1;

    out_par->mfx.RateControlMethod = use_cbr ? MFX_RATECONTROL_CBR : MFX_RATECONTROL_VBR;
    out_par->mfx.BRCParamMultiplier = QSV_BRC_MULTIPLIER_DEFAULT;
    out_par->mfx.TargetKbps = qsv_scale_brc_u16(target_kbps, QSV_BRC_MULTIPLIER_DEFAULT);
    out_par->mfx.MaxKbps = qsv_scale_brc_u16(max_kbps, QSV_BRC_MULTIPLIER_DEFAULT);
    out_par->mfx.BufferSizeInKB = qsv_scale_brc_u16(vbv_kb, QSV_BRC_MULTIPLIER_DEFAULT);
    out_par->mfx.InitialDelayInKB = (mfxU16)(out_par->mfx.BufferSizeInKB / 2u);
    if (out_par->mfx.InitialDelayInKB < 1) {
        out_par->mfx.InitialDelayInKB = 1;
    }

    out_par->mfx.FrameInfo.FourCC = enc->is_p010 ? MFX_FOURCC_P010 : MFX_FOURCC_NV12;
    out_par->mfx.FrameInfo.ChromaFormat = MFX_CHROMAFORMAT_YUV420;
    out_par->mfx.FrameInfo.BitDepthLuma = enc->is_p010 ? 10 : 8;
    out_par->mfx.FrameInfo.BitDepthChroma = enc->is_p010 ? 10 : 8;
    out_par->mfx.FrameInfo.Shift = enc->is_p010 ? 1 : 0;
    out_par->mfx.FrameInfo.PicStruct = MFX_PICSTRUCT_PROGRESSIVE;
    out_par->mfx.FrameInfo.Width = (mfxU16)enc->aligned_w;
    out_par->mfx.FrameInfo.Height = (mfxU16)enc->aligned_h;
    out_par->mfx.FrameInfo.CropX = 0;
    out_par->mfx.FrameInfo.CropY = 0;
    out_par->mfx.FrameInfo.CropW = (mfxU16)enc->width;
    out_par->mfx.FrameInfo.CropH = (mfxU16)enc->height;
    out_par->mfx.FrameInfo.FrameRateExtN = fps;
    out_par->mfx.FrameInfo.FrameRateExtD = 1;
    out_par->mfx.FrameInfo.AspectRatioW = 1;
    out_par->mfx.FrameInfo.AspectRatioH = 1;

    mfxU16 num_ext = 0;

    out_co->Header.BufferId = MFX_EXTBUFF_CODING_OPTION;
    out_co->Header.BufferSz = sizeof(*out_co);
    out_co->PicTimingSEI = MFX_CODINGOPTION_OFF;
    out_co->NalHrdConformance = MFX_CODINGOPTION_OFF;
    out_co->VuiNalHrdParameters = MFX_CODINGOPTION_OFF;
    out_co->MaxDecFrameBuffering = 1;
    out_co->AUDelimiter = MFX_CODINGOPTION_OFF;
    ext_bufs[num_ext++] = &out_co->Header;

    if (use_co2) {
        out_co2->Header.BufferId = MFX_EXTBUFF_CODING_OPTION2;
        out_co2->Header.BufferSz = sizeof(*out_co2);
        out_co2->RepeatPPS = MFX_CODINGOPTION_ON;
        if (!use_cbr) {
            out_co2->MaxFrameSize = qsv_compute_max_frame_bytes(target_bps);
        }
        ext_bufs[num_ext++] = &out_co2->Header;
    }

    out_vsi->Header.BufferId = MFX_EXTBUFF_VIDEO_SIGNAL_INFO;
    out_vsi->Header.BufferSz = sizeof(*out_vsi);
    out_vsi->VideoFormat = 5; /* Unspecified */
    out_vsi->VideoFullRange = 0; /* Limited range (16..235), matching D3D11Preprocessor & VT */
    out_vsi->ColourDescriptionPresent = 1;
    if (enc->is_p010) {
        out_vsi->ColourPrimaries = 9;         /* BT.2020 */
        out_vsi->TransferCharacteristics = 16; /* SMPTE ST 2084 PQ */
        out_vsi->MatrixCoefficients = 9;      /* BT.2020 NCL */
    } else {
        out_vsi->ColourPrimaries = 1;         /* BT.709 */
        out_vsi->TransferCharacteristics = 1; /* BT.709 */
        out_vsi->MatrixCoefficients = 1;      /* BT.709 */
    }
    ext_bufs[num_ext++] = &out_vsi->Header;

    out_par->ExtParam = ext_bufs;
    out_par->NumExtParam = num_ext;
}

static void qsv_cache_parameter_sets(QsvEncoder *enc) {
    mfxU8 vps_buf[256];
    mfxU8 sps_buf[512];
    mfxU8 pps_buf[256];
    memset(vps_buf, 0, sizeof(vps_buf));
    memset(sps_buf, 0, sizeof(sps_buf));
    memset(pps_buf, 0, sizeof(pps_buf));

    mfxExtCodingOptionSPSPPS spspps;
    memset(&spspps, 0, sizeof(spspps));
    spspps.Header.BufferId = MFX_EXTBUFF_CODING_OPTION_SPSPPS;
    spspps.Header.BufferSz = sizeof(spspps);
    spspps.SPSBuffer = sps_buf;
    spspps.SPSBufSize = (mfxU16)sizeof(sps_buf);
    spspps.PPSBuffer = pps_buf;
    spspps.PPSBufSize = (mfxU16)sizeof(pps_buf);

    mfxExtCodingOptionVPS vps;
    memset(&vps, 0, sizeof(vps));
    vps.Header.BufferId = MFX_EXTBUFF_CODING_OPTION_VPS;
    vps.Header.BufferSz = sizeof(vps);
    vps.VPSBuffer = vps_buf;
    vps.VPSBufSize = (mfxU16)sizeof(vps_buf);

    mfxExtBuffer *ext[2];
    mfxVideoParam vp;
    memset(&vp, 0, sizeof(vp));
    vp.ExtParam = ext;
    if (enc->codec == QSV_BRIDGE_CODEC_HEVC) {
        ext[0] = &vps.Header;
        ext[1] = &spspps.Header;
        vp.NumExtParam = 2;
    } else {
        ext[0] = &spspps.Header;
        vp.NumExtParam = 1;
    }

    mfxStatus st = enc->api.MFXVideoENCODE_GetVideoParam(enc->session, &vp);
    if (st < MFX_ERR_NONE && enc->codec == QSV_BRIDGE_CODEC_HEVC) {
        /* Some older drivers reject MFX_EXTBUFF_CODING_OPTION_VPS in GetVideoParam. */
        memset(&vp, 0, sizeof(vp));
        vps.VPSBufSize = 0;
        spspps.SPSBufSize = (mfxU16)sizeof(sps_buf);
        spspps.PPSBufSize = (mfxU16)sizeof(pps_buf);
        ext[0] = &spspps.Header;
        vp.ExtParam = ext;
        vp.NumExtParam = 1;
        st = enc->api.MFXVideoENCODE_GetVideoParam(enc->session, &vp);
    }
    if (st < MFX_ERR_NONE) {
        return;
    }

    size_t vps_len = (enc->codec == QSV_BRIDGE_CODEC_HEVC) ? (size_t)vps.VPSBufSize : 0;
    size_t sps_len = (size_t)spspps.SPSBufSize;
    size_t pps_len = (size_t)spspps.PPSBufSize;
    if (vps_len > sizeof(vps_buf)) vps_len = 0;
    if (sps_len > sizeof(sps_buf)) sps_len = 0;
    if (pps_len > sizeof(pps_buf)) pps_len = 0;

    size_t total = vps_len + sps_len + pps_len;
    if (total == 0) {
        return;
    }
    uint8_t *hdr = (uint8_t *)malloc(total);
    if (!hdr) {
        return;
    }
    size_t off = 0;
    if (vps_len > 0) {
        memcpy(hdr + off, vps_buf, vps_len);
        off += vps_len;
    }
    if (sps_len > 0) {
        memcpy(hdr + off, sps_buf, sps_len);
        off += sps_len;
    }
    if (pps_len > 0) {
        memcpy(hdr + off, pps_buf, pps_len);
        off += pps_len;
    }
    free(enc->cached_hdr);
    enc->cached_hdr = hdr;
    enc->cached_hdr_len = off;
}

static int qsv_bitstream_has_param_sets(int32_t codec, const uint8_t *data, size_t len) {
    size_t scan_limit = len < 256u ? len : 256u;
    for (size_t i = 0; i + 4u < scan_limit; ++i) {
        size_t nal_off = 0;
        if (data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1) {
            nal_off = i + 3u;
        } else if (data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1) {
            nal_off = i + 4u;
        } else {
            continue;
        }
        if (nal_off >= len) {
            break;
        }
        uint8_t b = data[nal_off];
        if (codec == QSV_BRIDGE_CODEC_HEVC) {
            uint8_t nal_type = (b >> 1) & 0x3Fu;
            if (nal_type == 33u) { /* HEVC SPS */
                return 1;
            }
        } else {
            uint8_t nal_type = b & 0x1Fu;
            if (nal_type == 7u) { /* H.264 SPS */
                return 1;
            }
        }
    }
    return 0;
}

/* ---------- Public C API ---------- */

int qsv_enc_create(
    const QsvEncConfig *cfg,
    QsvEncoder        **out_enc,
    QsvEncInfo         *out_info,
    char               *err_buf,
    size_t              err_cap
) {
    if (!cfg || !out_enc || !cfg->d3d11_device) {
        set_qsv_err(err_buf, err_cap, "invalid arguments to qsv_enc_create", MFX_ERR_NONE);
        return QSV_BRIDGE_ERR_INIT;
    }
    *out_enc = NULL;
    if (out_info) {
        memset(out_info, 0, sizeof(*out_info));
    }

    if (cfg->codec != QSV_BRIDGE_CODEC_H264 && cfg->codec != QSV_BRIDGE_CODEC_HEVC) {
        set_qsv_err(err_buf, err_cap, "native QSV only supports H.264 and HEVC", MFX_ERR_NONE);
        return QSV_BRIDGE_ERR_INIT;
    }
    if (cfg->is_p010 && cfg->codec != QSV_BRIDGE_CODEC_HEVC) {
        set_qsv_err(err_buf, err_cap, "P010 HDR requires HEVC codec", MFX_ERR_NONE);
        return QSV_BRIDGE_ERR_INIT;
    }
    if (cfg->width < 16 || cfg->height < 16 || cfg->width > 8192 || cfg->height > 8192) {
        set_qsv_err(err_buf, err_cap, "unsupported QSV resolution", MFX_ERR_NONE);
        return QSV_BRIDGE_ERR_UNSUPPORTED_RES;
    }

    QsvEncoder *enc = (QsvEncoder *)calloc(1, sizeof(QsvEncoder));
    if (!enc) {
        set_qsv_err(err_buf, err_cap, "out of memory", MFX_ERR_NONE);
        return QSV_BRIDGE_ERR_INIT;
    }

    enc->codec = cfg->codec;
    enc->width = cfg->width;
    enc->height = cfg->height;
    enc->aligned_w = qsv_align16(cfg->width);
    enc->aligned_h = qsv_align16(cfg->height);
    enc->fps = cfg->fps > 0 ? cfg->fps : 60u;
    enc->bitrate_bps = cfg->bitrate_bps >= 250000u ? cfg->bitrate_bps : 250000u;
    enc->is_p010 = cfg->is_p010 ? 1 : 0;
    enc->brc_multiplier = QSV_BRC_MULTIPLIER_DEFAULT;
    enc->expected_dxgi_fmt = enc->is_p010 ? DXGI_FORMAT_P010 : DXGI_FORMAT_NV12;
    enc->dyn_bitrate_supported = 1;

    enc->d3d_dev = (ID3D11Device *)cfg->d3d11_device;
    ID3D11Device_AddRef(enc->d3d_dev);
    ID3D11Device_GetImmediateContext(enc->d3d_dev, &enc->d3d_ctx);
    if (!enc->d3d_ctx) {
        set_qsv_err(err_buf, err_cap, "ID3D11Device::GetImmediateContext returned NULL", MFX_ERR_NONE);
        qsv_enc_destroy(enc);
        return QSV_BRIDGE_ERR_INIT;
    }

    if (SUCCEEDED(ID3D11Device_QueryInterface(
            enc->d3d_dev,
            &FLUXDESK_QSV_IID_ID3D10Multithread,
            (void **)&enc->d3d_mt)) &&
        enc->d3d_mt) {
        ID3D10Multithread_SetMultithreadProtected(enc->d3d_mt, TRUE);
    }

    int is_disp = 0;
    if (!qsv_load_runtime(&enc->dll, &enc->api, &is_disp)) {
        set_qsv_err(
            err_buf,
            err_cap,
            "failed to load Intel oneVPL/QSV runtime (libvpl.dll / vpl.dll / libmfx*.dll)",
            MFX_ERR_NONE
        );
        qsv_enc_destroy(enc);
        return QSV_BRIDGE_ERR_INIT;
    }
    enc->used_vpl_dispatcher = is_disp;

    mfxStatus st = qsv_open_session(enc, err_buf, err_cap);
    if (st != MFX_ERR_NONE) {
        qsv_enc_destroy(enc);
        return QSV_BRIDGE_ERR_INIT;
    }

    (void)enc->api.MFXQueryVersion(enc->session, &enc->api_version);

    enc->allocator.d3d_dev = enc->d3d_dev;
    enc->allocator.d3d_ctx = enc->d3d_ctx;
    enc->allocator.d3d_mt = enc->d3d_mt;
    enc->allocator.mfx_alloc.pthis = (mfxHDL)&enc->allocator;
    enc->allocator.mfx_alloc.Alloc = qsv_alloc_alloc;
    enc->allocator.mfx_alloc.Lock = qsv_alloc_lock;
    enc->allocator.mfx_alloc.Unlock = qsv_alloc_unlock;
    enc->allocator.mfx_alloc.GetHDL = qsv_alloc_get_hdl;
    enc->allocator.mfx_alloc.Free = qsv_alloc_free;

    st = enc->api.MFXVideoCORE_SetHandle(
        enc->session,
        MFX_HANDLE_D3D11_DEVICE,
        (mfxHDL)enc->d3d_dev
    );
    if (st < MFX_ERR_NONE) {
        int dev_lost = qsv_check_device_lost(enc->d3d_dev);
        set_qsv_err(err_buf, err_cap, "MFXVideoCORE_SetHandle(D3D11) failed", st);
        qsv_enc_destroy(enc);
        return dev_lost ? QSV_BRIDGE_ERR_DEVICE_LOST : QSV_BRIDGE_ERR_INIT;
    }

    st = enc->api.MFXVideoCORE_SetFrameAllocator(enc->session, &enc->allocator.mfx_alloc);
    if (st < MFX_ERR_NONE) {
        set_qsv_err(err_buf, err_cap, "MFXVideoCORE_SetFrameAllocator failed", st);
        qsv_enc_destroy(enc);
        return QSV_BRIDGE_ERR_INIT;
    }

    /* 3-variant negotiation: LowPower=ON+VBR -> LowPower=OFF+VBR -> LowPower=UNKNOWN+CBR. */
    mfxStatus last_st = MFX_ERR_UNSUPPORTED;
    mfxFrameAllocRequest io_req;
    memset(&io_req, 0, sizeof(io_req));

    for (int variant = 0; variant < 3 && !enc->encoder_inited; ++variant) {
        int max_co2_tries = (variant < 2) ? 2 : 1;
        for (int co2_try = 0; co2_try < max_co2_tries && !enc->encoder_inited; ++co2_try) {
            int use_co2 = (variant < 2 && co2_try == 0) ? 1 : 0;

            qsv_build_video_param(
                enc,
                variant,
                use_co2,
                &enc->video_param,
                &enc->ext_co,
                &enc->ext_co2,
                &enc->ext_vsi,
                enc->ext_bufs
            );

            mfxStatus qst = enc->api.MFXVideoENCODE_Query(
                enc->session,
                &enc->video_param,
                &enc->video_param
            );
            if (qst < MFX_ERR_NONE || qst == MFX_WRN_PARTIAL_ACCELERATION) {
                last_st = qst;
                continue;
            }

            memset(&io_req, 0, sizeof(io_req));
            mfxStatus iost = enc->api.MFXVideoENCODE_QueryIOSurf(
                enc->session,
                &enc->video_param,
                &io_req
            );
            if (iost < MFX_ERR_NONE || iost == MFX_WRN_PARTIAL_ACCELERATION) {
                last_st = iost;
                continue;
            }

            mfxStatus ist = enc->api.MFXVideoENCODE_Init(enc->session, &enc->video_param);
            if (ist == MFX_WRN_PARTIAL_ACCELERATION) {
                enc->api.MFXVideoENCODE_Close(enc->session);
                last_st = ist;
                continue;
            }
            if (ist < MFX_ERR_NONE) {
                last_st = ist;
                continue;
            }

            enc->encoder_inited = 1;
            enc->variant = variant;
            enc->use_co2 = use_co2;
            enc->low_power = (enc->video_param.mfx.LowPower == MFX_CODINGOPTION_ON) ? 1 : 0;
        }
    }

    if (!enc->encoder_inited) {
        int dev_lost = qsv_check_device_lost(enc->d3d_dev);
        set_qsv_err(err_buf, err_cap, "MFXVideoENCODE_Init failed across all QSV variants", last_st);
        qsv_enc_destroy(enc);
        return dev_lost ? QSV_BRIDGE_ERR_DEVICE_LOST : QSV_BRIDGE_ERR_INIT;
    }

    /* Read settled parameters (BufferSizeInKB, BRCParamMultiplier, LowPower, FrameInfo) back from driver. */
    mfxVideoParam settled;
    memset(&settled, 0, sizeof(settled));
    if (enc->api.MFXVideoENCODE_GetVideoParam(enc->session, &settled) >= MFX_ERR_NONE) {
        if (settled.mfx.TargetKbps > 0) {
            if (settled.mfx.BRCParamMultiplier > 0) {
                enc->brc_multiplier = settled.mfx.BRCParamMultiplier;
                enc->video_param.mfx.BRCParamMultiplier = settled.mfx.BRCParamMultiplier;
            } else {
                enc->brc_multiplier = 1;
                enc->video_param.mfx.BRCParamMultiplier = 0;
            }
            enc->video_param.mfx.TargetKbps = settled.mfx.TargetKbps;
        }
        if (settled.mfx.MaxKbps > 0) {
            enc->video_param.mfx.MaxKbps = settled.mfx.MaxKbps;
        }
        if (settled.mfx.BufferSizeInKB > 0) {
            enc->video_param.mfx.BufferSizeInKB = settled.mfx.BufferSizeInKB;
        }
        if (settled.mfx.InitialDelayInKB > 0) {
            enc->video_param.mfx.InitialDelayInKB = settled.mfx.InitialDelayInKB;
        }
        if (settled.mfx.FrameInfo.Width >= enc->aligned_w &&
            settled.mfx.FrameInfo.Height >= enc->aligned_h) {
            enc->video_param.mfx.FrameInfo.Width = settled.mfx.FrameInfo.Width;
            enc->video_param.mfx.FrameInfo.Height = settled.mfx.FrameInfo.Height;
            enc->aligned_w = settled.mfx.FrameInfo.Width;
            enc->aligned_h = settled.mfx.FrameInfo.Height;
        }
        if (settled.mfx.LowPower != MFX_CODINGOPTION_UNKNOWN) {
            enc->low_power = (settled.mfx.LowPower == MFX_CODINGOPTION_ON) ? 1 : 0;
            enc->video_param.mfx.LowPower = settled.mfx.LowPower;
        }
    }

    qsv_cache_parameter_sets(enc);

    /* Allocate D3D11 input surface ring on the shared Intel ID3D11Device. */
    uint16_t num_in = io_req.NumFrameSuggested > io_req.NumFrameMin
        ? io_req.NumFrameSuggested
        : io_req.NumFrameMin;
    num_in = (uint16_t)(num_in + 2u);
    if (num_in < 4u) {
        num_in = 4u;
    }
    if (num_in > 16u) {
        num_in = 16u;
    }

    mfxFrameAllocRequest pool_req;
    memset(&pool_req, 0, sizeof(pool_req));
    pool_req.Info = enc->video_param.mfx.FrameInfo;
    pool_req.Type = (mfxU16)(io_req.Type | MFX_MEMTYPE_EXTERNAL_FRAME | MFX_MEMTYPE_FROM_ENCODE);
    if (!(pool_req.Type & (MFX_MEMTYPE_VIDEO_MEMORY_DECODER_TARGET |
                           MFX_MEMTYPE_VIDEO_MEMORY_PROCESSOR_TARGET |
                           MFX_MEMTYPE_VIDEO_MEMORY_ENCODER_TARGET))) {
        pool_req.Type |= MFX_MEMTYPE_VIDEO_MEMORY_PROCESSOR_TARGET;
    }
    pool_req.NumFrameMin = num_in;
    pool_req.NumFrameSuggested = num_in;

    st = qsv_alloc_alloc(&enc->allocator, &pool_req, &enc->input_resp);
    if (st != MFX_ERR_NONE || enc->input_resp.NumFrameActual == 0) {
        int dev_lost = qsv_check_device_lost(enc->d3d_dev);
        set_qsv_err(err_buf, err_cap, "failed to allocate QSV D3D11 input surface pool", st);
        qsv_enc_destroy(enc);
        return dev_lost ? QSV_BRIDGE_ERR_DEVICE_LOST : QSV_BRIDGE_ERR_INIT;
    }

    enc->num_input_surfaces = enc->input_resp.NumFrameActual;
    enc->input_surfaces = (mfxFrameSurface1 *)calloc(enc->num_input_surfaces, sizeof(mfxFrameSurface1));
    if (!enc->input_surfaces) {
        set_qsv_err(err_buf, err_cap, "out of memory allocating input surfaces", MFX_ERR_NONE);
        qsv_enc_destroy(enc);
        return QSV_BRIDGE_ERR_INIT;
    }
    for (uint16_t i = 0; i < enc->num_input_surfaces; ++i) {
        enc->input_surfaces[i].Info = enc->video_param.mfx.FrameInfo;
        enc->input_surfaces[i].Data.MemId = enc->input_resp.mids[i];
        enc->input_surfaces[i].Data.MemType = pool_req.Type;
    }

    uint32_t bs_size = (uint32_t)enc->video_param.mfx.BufferSizeInKB *
        (uint32_t)(enc->brc_multiplier > 0 ? enc->brc_multiplier : 1u) * 1024u;
    if (bs_size < QSV_MIN_BITSTREAM_BYTES) {
        bs_size = QSV_MIN_BITSTREAM_BYTES;
    }
    if (bs_size > 4u * 1024u * 1024u) {
        bs_size = 4u * 1024u * 1024u;
    }
    if (!qsv_realloc_bitstream(enc, bs_size)) {
        set_qsv_err(err_buf, err_cap, "out of memory allocating QSV bitstream buffer", MFX_ERR_NONE);
        qsv_enc_destroy(enc);
        return QSV_BRIDGE_ERR_INIT;
    }

    if (out_info) {
        out_info->api_major = enc->api_version.Major;
        out_info->api_minor = enc->api_version.Minor;
        out_info->low_power = enc->low_power;
        out_info->used_vpl_dispatcher = enc->used_vpl_dispatcher;
        out_info->dyn_rate_supported = enc->dyn_bitrate_supported;
    }

    *out_enc = enc;
    return QSV_BRIDGE_OK;
}

static mfxFrameSurface1 *qsv_acquire_free_surface(QsvEncoder *enc, ID3D11Texture2D **out_tex) {
    for (uint16_t step = 0; step < enc->num_input_surfaces; ++step) {
        uint16_t idx = (uint16_t)((enc->next_surface_idx + step) % enc->num_input_surfaces);
        mfxFrameSurface1 *s = &enc->input_surfaces[idx];
        if (s->Data.Locked == 0) {
            QsvMid *m = (QsvMid *)s->Data.MemId;
            if (m && m->tex) {
                enc->next_surface_idx = (uint16_t)((idx + 1u) % enc->num_input_surfaces);
                *out_tex = m->tex;
                return s;
            }
        }
    }
    return NULL;
}

int qsv_enc_encode_d3d11(
    QsvEncoder   *enc,
    void         *d3d11_texture,
    int64_t       pts_us,
    int32_t       force_idr,
    QsvEncPacket *out_pkt,
    char         *err_buf,
    size_t        err_cap
) {
    if (!enc || !enc->session || !d3d11_texture || !out_pkt) {
        set_qsv_err(err_buf, err_cap, "invalid arguments to qsv_enc_encode_d3d11", MFX_ERR_NONE);
        return QSV_BRIDGE_ERR_RUNTIME;
    }
    memset(out_pkt, 0, sizeof(*out_pkt));

    if (qsv_check_device_lost(enc->d3d_dev)) {
        set_qsv_err(err_buf, err_cap, "D3D11 device lost before QSV encode", MFX_ERR_DEVICE_LOST);
        return QSV_BRIDGE_ERR_DEVICE_LOST;
    }

    ID3D11Texture2D *src_tex = (ID3D11Texture2D *)d3d11_texture;
    D3D11_TEXTURE2D_DESC src_desc;
    memset(&src_desc, 0, sizeof(src_desc));
    ID3D11Texture2D_GetDesc(src_tex, &src_desc);
    if (src_desc.Format != enc->expected_dxgi_fmt) {
        set_qsv_err(err_buf, err_cap, "unexpected input D3D11 texture DXGI_FORMAT for QSV", MFX_ERR_NONE);
        return QSV_BRIDGE_ERR_RUNTIME;
    }

    ID3D11Texture2D *dst_tex = NULL;
    mfxFrameSurface1 *surf = qsv_acquire_free_surface(enc, &dst_tex);
    if (!surf || !dst_tex) {
        set_qsv_err(err_buf, err_cap, "all QSV D3D11 input surfaces are currently locked", MFX_ERR_MORE_SURFACE);
        return QSV_BRIDGE_ERR_RUNTIME;
    }

    UINT copy_w = src_desc.Width < enc->width ? src_desc.Width : enc->width;
    UINT copy_h = src_desc.Height < enc->height ? src_desc.Height : enc->height;
    /* NV12 / P010 CopySubresourceRegion requires 2-pixel aligned coordinates. */
    copy_w &= ~1u;
    copy_h &= ~1u;
    if (copy_w < 2u || copy_h < 2u) {
        set_qsv_err(err_buf, err_cap, "input D3D11 texture dimensions too small", MFX_ERR_NONE);
        return QSV_BRIDGE_ERR_RUNTIME;
    }

    D3D11_BOX box;
    box.left = 0;
    box.top = 0;
    box.front = 0;
    box.right = copy_w;
    box.bottom = copy_h;
    box.back = 1;

    qsv_lock_d3d(enc->d3d_mt);
    ID3D11DeviceContext_CopySubresourceRegion(
        enc->d3d_ctx,
        (ID3D11Resource *)dst_tex,
        0,
        0,
        0,
        0,
        (ID3D11Resource *)src_tex,
        0,
        &box
    );
    qsv_unlock_d3d(enc->d3d_mt);

    surf->Data.TimeStamp = (pts_us >= 0) ? (mfxU64)(((uint64_t)pts_us * 9u) / 100u) : 0;

    mfxEncodeCtrl ctrl;
    memset(&ctrl, 0, sizeof(ctrl));
    if (force_idr) {
        ctrl.FrameType = (mfxU16)(MFX_FRAMETYPE_I | MFX_FRAMETYPE_REF | MFX_FRAMETYPE_IDR);
    }

    enc->bs.DataOffset = 0;
    enc->bs.DataLength = 0;

    mfxSyncPoint syncp = NULL;
    mfxStatus st = MFX_ERR_NONE;
    int busy_retries = 0;

    for (;;) {
        st = enc->api.MFXVideoENCODE_EncodeFrameAsync(
            enc->session,
            force_idr ? &ctrl : NULL,
            surf,
            &enc->bs,
            &syncp
        );
        if (st == MFX_WRN_DEVICE_BUSY) {
            if (++busy_retries > 100) {
                set_qsv_err(err_buf, err_cap, "QSV hardware busy timeout", st);
                return QSV_BRIDGE_ERR_RUNTIME;
            }
            Sleep(1);
            continue;
        }
        if (st == MFX_ERR_NOT_ENOUGH_BUFFER) {
            uint32_t next_len = enc->bs.MaxLength * 2u;
            if (!qsv_realloc_bitstream(enc, next_len)) {
                set_qsv_err(err_buf, err_cap, "QSV bitstream buffer growth failed", st);
                return QSV_BRIDGE_ERR_RUNTIME;
            }
            enc->bs.DataOffset = 0;
            enc->bs.DataLength = 0;
            continue;
        }
        break;
    }

    if (st == MFX_ERR_MORE_DATA) {
        return QSV_BRIDGE_NEED_MORE_INPUT;
    }
    if (st == MFX_ERR_DEVICE_LOST || st == MFX_ERR_GPU_HANG || qsv_check_device_lost(enc->d3d_dev)) {
        set_qsv_err(err_buf, err_cap, "QSV device lost during EncodeFrameAsync", st);
        return QSV_BRIDGE_ERR_DEVICE_LOST;
    }
    if (st < MFX_ERR_NONE) {
        set_qsv_err(err_buf, err_cap, "MFXVideoENCODE_EncodeFrameAsync failed", st);
        return QSV_BRIDGE_ERR_RUNTIME;
    }
    if (!syncp) {
        return QSV_BRIDGE_NEED_MORE_INPUT;
    }

    for (int wait_step = 0; wait_step < 4; ++wait_step) {
        st = enc->api.MFXVideoCORE_SyncOperation(enc->session, syncp, 500);
        if (st != MFX_WRN_IN_EXECUTION) {
            break;
        }
    }
    if (st == MFX_ERR_DEVICE_LOST || st == MFX_ERR_GPU_HANG || qsv_check_device_lost(enc->d3d_dev)) {
        set_qsv_err(err_buf, err_cap, "QSV device lost during SyncOperation", st);
        return QSV_BRIDGE_ERR_DEVICE_LOST;
    }
    if (st < MFX_ERR_NONE || st == MFX_WRN_IN_EXECUTION) {
        set_qsv_err(err_buf, err_cap, "MFXVideoCORE_SyncOperation failed", st);
        return QSV_BRIDGE_ERR_RUNTIME;
    }

    if (enc->bs.DataLength == 0) {
        return QSV_BRIDGE_NEED_MORE_INPUT;
    }

    const uint8_t *bs_ptr = enc->bs.Data + enc->bs.DataOffset;
    size_t bs_len = (size_t)enc->bs.DataLength;
    int is_keyframe = ((enc->bs.FrameType & MFX_FRAMETYPE_IDR) != 0) ||
                      (((enc->bs.FrameType & MFX_FRAMETYPE_I) != 0) &&
                       (force_idr != 0 || enc->frame_idx == 0));

    int prepend_hdr = (is_keyframe &&
                       enc->cached_hdr &&
                       enc->cached_hdr_len > 0 &&
                       !qsv_bitstream_has_param_sets(enc->codec, bs_ptr, bs_len));

    size_t total_len = bs_len + (prepend_hdr ? enc->cached_hdr_len : 0u);
    uint8_t *pkt_buf = (uint8_t *)malloc(total_len);
    if (!pkt_buf) {
        enc->bs.DataOffset = 0;
        enc->bs.DataLength = 0;
        set_qsv_err(err_buf, err_cap, "out of memory copying QSV bitstream", MFX_ERR_NONE);
        return QSV_BRIDGE_ERR_RUNTIME;
    }

    size_t dst_off = 0;
    if (prepend_hdr) {
        memcpy(pkt_buf, enc->cached_hdr, enc->cached_hdr_len);
        dst_off = enc->cached_hdr_len;
    }
    memcpy(pkt_buf + dst_off, bs_ptr, bs_len);

    enc->bs.DataOffset = 0;
    enc->bs.DataLength = 0;
    enc->frame_idx++;

    out_pkt->data = pkt_buf;
    out_pkt->size = total_len;
    out_pkt->pts_us = pts_us;
    out_pkt->is_keyframe = is_keyframe ? 1 : 0;
    return QSV_BRIDGE_OK;
}

static mfxStatus qsv_try_reset(
    QsvEncoder         *enc,
    mfxVideoParam      *par,
    mfxExtCodingOption2 *co2,
    int                 with_reset_opt
) {
    mfxExtEncoderResetOption reset_opt;
    memset(&reset_opt, 0, sizeof(reset_opt));
    reset_opt.Header.BufferId = MFX_EXTBUFF_ENCODER_RESET_OPTION;
    reset_opt.Header.BufferSz = sizeof(reset_opt);
    reset_opt.StartNewSequence = MFX_CODINGOPTION_OFF;

    mfxExtBuffer *ext[QSV_MAX_EXT_BUFFERS];
    mfxU16 n = 0;
    ext[n++] = &enc->ext_co.Header;
    if (enc->use_co2 && co2) {
        ext[n++] = &co2->Header;
    }
    ext[n++] = &enc->ext_vsi.Header;
    if (with_reset_opt) {
        ext[n++] = &reset_opt.Header;
    }
    par->ExtParam = ext;
    par->NumExtParam = n;

    mfxStatus st = enc->api.MFXVideoENCODE_Reset(enc->session, par);
    return st;
}

int qsv_enc_reconfigure_bitrate(
    QsvEncoder *enc,
    uint32_t    bitrate_bps,
    uint32_t    fps,
    char       *err_buf,
    size_t      err_cap
) {
    if (!enc || !enc->session || !enc->encoder_inited) {
        set_qsv_err(err_buf, err_cap, "invalid QSV encoder handle", MFX_ERR_NONE);
        return QSV_BRIDGE_ERR_RUNTIME;
    }
    if (!enc->dyn_bitrate_supported) {
        set_qsv_err(err_buf, err_cap, "QSV driver does not support in-place dynamic bitrate reset", MFX_ERR_UNSUPPORTED);
        return QSV_BRIDGE_ERR_RUNTIME;
    }

    uint32_t target_bps = bitrate_bps >= 250000u ? bitrate_bps : 250000u;
    uint32_t target_kbps = target_bps / 1000u;
    if (target_kbps < 250u) {
        target_kbps = 250u;
    }
    if (target_kbps > 200000u) {
        target_kbps = 200000u;
    }
    int is_cbr = (enc->video_param.mfx.RateControlMethod == MFX_RATECONTROL_CBR);
    uint32_t max_kbps = is_cbr ? target_kbps : ((target_kbps * 125u) / 100u);
    if (max_kbps > 240000u) {
        max_kbps = 240000u;
    }

    uint16_t mult = enc->brc_multiplier > 0 ? enc->brc_multiplier : 1u;
    uint16_t scaled_target = qsv_scale_brc_u16(target_kbps, mult);
    uint16_t scaled_max = qsv_scale_brc_u16(max_kbps, mult);

    mfxVideoParam trial = enc->video_param;
    mfxExtCodingOption2 trial_co2 = enc->ext_co2;

    trial.mfx.TargetKbps = scaled_target;
    trial.mfx.MaxKbps = scaled_max;
    if (enc->use_co2 && !is_cbr) {
        trial_co2.MaxFrameSize = qsv_compute_max_frame_bytes(target_bps);
    }
    int changed_fps = (fps > 0 && fps != enc->fps);
    if (changed_fps) {
        trial.mfx.FrameInfo.FrameRateExtN = fps;
        trial.mfx.FrameInfo.FrameRateExtD = 1;
    }

    /* Step 1: full in-place update without starting a new coded sequence (no forced IDR). */
    mfxStatus st = qsv_try_reset(enc, &trial, &trial_co2, 1);

    /* Step 2: retry TargetKbps/MaxKbps only (keep fps and MaxFrameSize unchanged) with StartNewSequence=OFF. */
    if (st < MFX_ERR_NONE) {
        trial = enc->video_param;
        trial_co2 = enc->ext_co2;
        trial.mfx.TargetKbps = scaled_target;
        trial.mfx.MaxKbps = scaled_max;
        st = qsv_try_reset(enc, &trial, &trial_co2, 1);
    }

    /* Step 3: legacy driver fallback without mfxExtEncoderResetOption (TargetKbps/MaxKbps only). */
    if (st < MFX_ERR_NONE) {
        trial = enc->video_param;
        trial_co2 = enc->ext_co2;
        trial.mfx.TargetKbps = scaled_target;
        trial.mfx.MaxKbps = scaled_max;
        st = qsv_try_reset(enc, &trial, &trial_co2, 0);
    }

    if (st < MFX_ERR_NONE) {
        if (st == MFX_ERR_DEVICE_LOST || st == MFX_ERR_GPU_HANG || qsv_check_device_lost(enc->d3d_dev)) {
            set_qsv_err(err_buf, err_cap, "QSV device lost during bitrate reset", st);
            return QSV_BRIDGE_ERR_DEVICE_LOST;
        }
        enc->dyn_bitrate_supported = 0;
        set_qsv_err(err_buf, err_cap, "MFXVideoENCODE_Reset failed", st);
        return QSV_BRIDGE_ERR_RUNTIME;
    }

    /* Commit settled state and re-point ExtParam to enc's persistent ext_bufs array. */
    enc->ext_co2 = trial_co2;
    enc->video_param = trial;
    mfxU16 n = 0;
    enc->ext_bufs[n++] = &enc->ext_co.Header;
    if (enc->use_co2) {
        enc->ext_bufs[n++] = &enc->ext_co2.Header;
    }
    enc->ext_bufs[n++] = &enc->ext_vsi.Header;
    enc->video_param.ExtParam = enc->ext_bufs;
    enc->video_param.NumExtParam = n;

    enc->bitrate_bps = target_bps;
    if (enc->video_param.mfx.FrameInfo.FrameRateExtN > 0) {
        enc->fps = enc->video_param.mfx.FrameInfo.FrameRateExtN;
    }
    return QSV_BRIDGE_OK;
}

void qsv_enc_packet_free(QsvEncPacket *pkt) {
    if (!pkt) {
        return;
    }
    free(pkt->data);
    memset(pkt, 0, sizeof(*pkt));
}

int qsv_enc_is_zero_copy(const QsvEncoder *enc) {
    return (enc && enc->encoder_inited) ? 1 : 0;
}

int qsv_enc_supports_dynamic_rate(const QsvEncoder *enc) {
    return (enc && enc->dyn_bitrate_supported) ? 1 : 0;
}

void qsv_enc_destroy(QsvEncoder *enc) {
    if (!enc) {
        return;
    }
    if (enc->session && enc->encoder_inited && enc->api.MFXVideoENCODE_Close) {
        enc->api.MFXVideoENCODE_Close(enc->session);
        enc->encoder_inited = 0;
    }
    if (enc->input_resp.mids) {
        qsv_alloc_free(&enc->allocator, &enc->input_resp);
    }
    free(enc->input_surfaces);
    enc->input_surfaces = NULL;
    enc->num_input_surfaces = 0;

    if (enc->session && enc->api.MFXClose) {
        enc->api.MFXClose(enc->session);
        enc->session = NULL;
    }
    if (enc->loader && enc->api.MFXUnload) {
        enc->api.MFXUnload(enc->loader);
        enc->loader = NULL;
    }

    qsv_allocator_cleanup(&enc->allocator);

    free(enc->bs_raw);
    enc->bs_raw = NULL;
    memset(&enc->bs, 0, sizeof(enc->bs));

    free(enc->cached_hdr);
    enc->cached_hdr = NULL;
    enc->cached_hdr_len = 0;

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

int qsv_enc_create(
    const QsvEncConfig *cfg,
    QsvEncoder        **out_enc,
    QsvEncInfo         *out_info,
    char               *err_buf,
    size_t              err_cap
) {
    (void)cfg;
    if (out_enc) {
        *out_enc = NULL;
    }
    if (out_info) {
        memset(out_info, 0, sizeof(*out_info));
    }
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native QSV encoder is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return QSV_BRIDGE_ERR_INIT;
}

int qsv_enc_encode_d3d11(
    QsvEncoder   *enc,
    void         *d3d11_texture,
    int64_t       pts_us,
    int32_t       force_idr,
    QsvEncPacket *out_pkt,
    char         *err_buf,
    size_t        err_cap
) {
    (void)enc;
    (void)d3d11_texture;
    (void)pts_us;
    (void)force_idr;
    if (out_pkt) {
        memset(out_pkt, 0, sizeof(*out_pkt));
    }
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native QSV encoder is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return QSV_BRIDGE_ERR_RUNTIME;
}

int qsv_enc_reconfigure_bitrate(
    QsvEncoder *enc,
    uint32_t    bitrate_bps,
    uint32_t    fps,
    char       *err_buf,
    size_t      err_cap
) {
    (void)enc;
    (void)bitrate_bps;
    (void)fps;
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "native QSV encoder is only supported on Windows");
        err_buf[err_cap - 1] = '\0';
    }
    return QSV_BRIDGE_ERR_RUNTIME;
}

void qsv_enc_packet_free(QsvEncPacket *pkt) {
    if (pkt) {
        memset(pkt, 0, sizeof(*pkt));
    }
}

int qsv_enc_is_zero_copy(const QsvEncoder *enc) {
    (void)enc;
    return 0;
}

int qsv_enc_supports_dynamic_rate(const QsvEncoder *enc) {
    (void)enc;
    return 0;
}

void qsv_enc_destroy(QsvEncoder *enc) {
    (void)enc;
}

#endif /* _WIN32 */

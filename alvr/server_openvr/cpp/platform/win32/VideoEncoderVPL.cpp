#include "VideoEncoderVPL.h"

#include "ALVR-common/packet_types.h"
#include "alvr_server/Logger.h"
#include "alvr_server/Settings.h"
#include "alvr_server/Utils.h"
#include "alvr_server/bindings.h"

#include <algorithm>
#include <chrono>
#include <cmath>
#include <cstring>
#include <mmsystem.h>

#ifdef _MSC_VER
#pragma comment(lib, "winmm.lib")
#endif

using Microsoft::WRL::ComPtr;

namespace {

constexpr UINT INTEL_VENDOR_ID = 0x8086;
constexpr mfxU32 SYNC_TIMEOUT_MS = 1000;
constexpr int MAX_SYNC_RETRIES = 10;
constexpr auto MAX_SYNC_ELAPSED = std::chrono::milliseconds(3000);
constexpr mfxU32 MIN_BITSTREAM_BUFFER_BYTES = 4 * 1024 * 1024;
constexpr int MAX_DEVICE_BUSY_RETRIES = 100;
// Fixed BRCParamMultiplier covers TargetKbps/MaxKbps up to 65535 * 16 = 1,048,560 Kbps (> 1 Gbps)
// without changing the multiplier at runtime during MFXVideoENCODE_Reset.
constexpr mfxU16 FIXED_BRC_PARAM_MULTIPLIER = 16;
constexpr double VBV_REBAND_LOW_RATIO = 0.5;
constexpr double VBV_REBAND_HIGH_RATIO = 1.6;
constexpr double VBV_REBAND_URGENT_HIGH_RATIO = 2.0;
constexpr auto VBV_REBAND_COOLDOWN = std::chrono::seconds(5);
constexpr int DEVICE_BUSY_YIELD_RETRIES = 2;
constexpr size_t MAX_PENDING_TIMESTAMPS = 32;

inline mfxU16 Align16(int value) { return static_cast<mfxU16>((value + 15) & ~15); }

mfxU16 ComputeQuantizedBufferSizeInKB(uint64_t bitrateBps, uint32_t framerate, mfxU16 multiplier) {
    const uint32_t safeFramerate = std::max<uint32_t>(1, framerate);
    const mfxU16 safeMultiplier = std::max<mfxU16>(1, multiplier);
    const double frameBytes = (static_cast<double>(bitrateBps) / safeFramerate) / 8.0;
    const uint64_t vbvKB
        = std::max<uint64_t>(32, static_cast<uint64_t>(std::ceil(frameBytes * 1.1 / 1000.0)));
    const uint64_t scaledVbv = (vbvKB + safeMultiplier - 1) / safeMultiplier;
    return static_cast<mfxU16>(std::clamp<uint64_t>(scaledVbv, 1, 65535));
}

const char* MfxStatusToString(mfxStatus sts) {
    switch (sts) {
    case MFX_ERR_NONE:
        return "MFX_ERR_NONE";
    case MFX_ERR_UNKNOWN:
        return "MFX_ERR_UNKNOWN";
    case MFX_ERR_NULL_PTR:
        return "MFX_ERR_NULL_PTR";
    case MFX_ERR_UNSUPPORTED:
        return "MFX_ERR_UNSUPPORTED";
    case MFX_ERR_MEMORY_ALLOC:
        return "MFX_ERR_MEMORY_ALLOC";
    case MFX_ERR_NOT_ENOUGH_BUFFER:
        return "MFX_ERR_NOT_ENOUGH_BUFFER";
    case MFX_ERR_INVALID_HANDLE:
        return "MFX_ERR_INVALID_HANDLE";
    case MFX_ERR_LOCK_MEMORY:
        return "MFX_ERR_LOCK_MEMORY";
    case MFX_ERR_NOT_INITIALIZED:
        return "MFX_ERR_NOT_INITIALIZED";
    case MFX_ERR_NOT_FOUND:
        return "MFX_ERR_NOT_FOUND";
    case MFX_ERR_MORE_DATA:
        return "MFX_ERR_MORE_DATA";
    case MFX_ERR_MORE_SURFACE:
        return "MFX_ERR_MORE_SURFACE";
    case MFX_ERR_ABORTED:
        return "MFX_ERR_ABORTED";
    case MFX_ERR_DEVICE_LOST:
        return "MFX_ERR_DEVICE_LOST";
    case MFX_ERR_INCOMPATIBLE_VIDEO_PARAM:
        return "MFX_ERR_INCOMPATIBLE_VIDEO_PARAM";
    case MFX_ERR_INVALID_VIDEO_PARAM:
        return "MFX_ERR_INVALID_VIDEO_PARAM";
    case MFX_ERR_UNDEFINED_BEHAVIOR:
        return "MFX_ERR_UNDEFINED_BEHAVIOR";
    case MFX_ERR_DEVICE_FAILED:
        return "MFX_ERR_DEVICE_FAILED";
    case MFX_WRN_IN_EXECUTION:
        return "MFX_WRN_IN_EXECUTION";
    case MFX_WRN_DEVICE_BUSY:
        return "MFX_WRN_DEVICE_BUSY";
    case MFX_WRN_VIDEO_PARAM_CHANGED:
        return "MFX_WRN_VIDEO_PARAM_CHANGED";
    case MFX_WRN_PARTIAL_ACCELERATION:
        return "MFX_WRN_PARTIAL_ACCELERATION";
    case MFX_WRN_INCOMPATIBLE_VIDEO_PARAM:
        return "MFX_WRN_INCOMPATIBLE_VIDEO_PARAM";
    default:
        return "MFX_STATUS_OTHER";
    }
}

mfxStatus AddConfigFilterU32(mfxLoader loader, const char* name, mfxU32 value) {
    mfxConfig cfg = MFXCreateConfig(loader);
    if (!cfg) {
        return MFX_ERR_MEMORY_ALLOC;
    }
    mfxVariant var = {};
    var.Type = MFX_VARIANT_TYPE_U32;
    var.Data.U32 = value;
    return MFXSetConfigFilterProperty(cfg, reinterpret_cast<const mfxU8*>(name), var);
}

struct SurfaceReleaser {
    mfxFrameSurface1* surface;
    ~SurfaceReleaser() {
        if (surface && surface->FrameInterface && surface->FrameInterface->Release) {
            surface->FrameInterface->Release(surface);
        }
    }
};

const char* ExtBufferName(mfxU32 bufferId) {
    switch (bufferId) {
    case MFX_EXTBUFF_CODING_OPTION:
        return "mfxExtCodingOption";
    case MFX_EXTBUFF_CODING_OPTION2:
        return "mfxExtCodingOption2";
    case MFX_EXTBUFF_CODING_OPTION3:
        return "mfxExtCodingOption3";
    case MFX_EXTBUFF_VIDEO_SIGNAL_INFO:
        return "mfxExtVideoSignalInfo";
    case MFX_EXTBUFF_AV1_BITSTREAM_PARAM:
        return "mfxExtAV1BitstreamParam";
    case MFX_EXTBUFF_AV1_TILE_PARAM:
        return "mfxExtAV1TileParam";
    default:
        return "mfxExtBufferUnknown";
    }
}

bool IsOptionalExtBuffer(mfxU32 bufferId) {
    // AV1 requires WriteIVFHeaders = OFF so ParseFrameNals receives raw OBUs.
    return bufferId != MFX_EXTBUFF_AV1_BITSTREAM_PARAM;
}

struct ExtBufferSet {
    mfxExtCodingOption codingOption {};
    mfxExtCodingOption2 codingOption2 {};
    mfxExtCodingOption3 codingOption3 {};
    mfxExtVideoSignalInfo videoSignalInfo {};
    mfxExtAV1BitstreamParam av1BitstreamParam {};
    mfxExtAV1TileParam av1TileParam {};

    mfxExtBuffer* GetPtr(mfxU32 bufferId) {
        switch (bufferId) {
        case MFX_EXTBUFF_CODING_OPTION:
            return &codingOption.Header;
        case MFX_EXTBUFF_CODING_OPTION2:
            return &codingOption2.Header;
        case MFX_EXTBUFF_CODING_OPTION3:
            return &codingOption3.Header;
        case MFX_EXTBUFF_VIDEO_SIGNAL_INFO:
            return &videoSignalInfo.Header;
        case MFX_EXTBUFF_AV1_BITSTREAM_PARAM:
            return &av1BitstreamParam.Header;
        case MFX_EXTBUFF_AV1_TILE_PARAM:
            return &av1TileParam.Header;
        default:
            return nullptr;
        }
    }
};

void LogAdjustedEncodeParams(
    const mfxVideoParam& req,
    const mfxVideoParam& neg,
    const ExtBufferSet& reqExt,
    const ExtBufferSet& negExt,
    const std::vector<mfxU32>& activeIds
) {
    auto logDiffU16 = [](const char* field, mfxU16 before, mfxU16 after) {
        if (before != after) {
            Warn(
                "VideoEncoderVPL: MFXVideoENCODE_Query adjusted %s: %u -> %u\n",
                field,
                static_cast<unsigned>(before),
                static_cast<unsigned>(after)
            );
        }
    };
    auto logDiffU32 = [](const char* field, mfxU32 before, mfxU32 after) {
        if (before != after) {
            Warn(
                "VideoEncoderVPL: MFXVideoENCODE_Query adjusted %s: %u -> %u\n",
                field,
                static_cast<unsigned>(before),
                static_cast<unsigned>(after)
            );
        }
    };

    logDiffU16("AsyncDepth", req.AsyncDepth, neg.AsyncDepth);
    logDiffU16("LowPower", req.mfx.LowPower, neg.mfx.LowPower);
    logDiffU16("TargetUsage", req.mfx.TargetUsage, neg.mfx.TargetUsage);
    logDiffU16("RateControlMethod", req.mfx.RateControlMethod, neg.mfx.RateControlMethod);
    logDiffU16("GopPicSize", req.mfx.GopPicSize, neg.mfx.GopPicSize);
    logDiffU16("GopRefDist", req.mfx.GopRefDist, neg.mfx.GopRefDist);
    logDiffU16("NumRefFrame", req.mfx.NumRefFrame, neg.mfx.NumRefFrame);
    logDiffU16("IdrInterval", req.mfx.IdrInterval, neg.mfx.IdrInterval);
    logDiffU16("CodecProfile", req.mfx.CodecProfile, neg.mfx.CodecProfile);
    logDiffU16("BRCParamMultiplier", req.mfx.BRCParamMultiplier, neg.mfx.BRCParamMultiplier);
    logDiffU16("TargetKbps", req.mfx.TargetKbps, neg.mfx.TargetKbps);
    logDiffU16("MaxKbps", req.mfx.MaxKbps, neg.mfx.MaxKbps);
    logDiffU16("BufferSizeInKB", req.mfx.BufferSizeInKB, neg.mfx.BufferSizeInKB);
    logDiffU16("InitialDelayInKB", req.mfx.InitialDelayInKB, neg.mfx.InitialDelayInKB);
    logDiffU16("FrameInfo.Width", req.mfx.FrameInfo.Width, neg.mfx.FrameInfo.Width);
    logDiffU16("FrameInfo.Height", req.mfx.FrameInfo.Height, neg.mfx.FrameInfo.Height);
    logDiffU32(
        "FrameInfo.FrameRateExtN", req.mfx.FrameInfo.FrameRateExtN, neg.mfx.FrameInfo.FrameRateExtN
    );
    logDiffU32(
        "FrameInfo.FrameRateExtD", req.mfx.FrameInfo.FrameRateExtD, neg.mfx.FrameInfo.FrameRateExtD
    );

    for (mfxU32 id : activeIds) {
        switch (id) {
        case MFX_EXTBUFF_CODING_OPTION:
            logDiffU16(
                "CodingOption.MaxDecFrameBuffering",
                reqExt.codingOption.MaxDecFrameBuffering,
                negExt.codingOption.MaxDecFrameBuffering
            );
            logDiffU16(
                "CodingOption.NalHrdConformance",
                reqExt.codingOption.NalHrdConformance,
                negExt.codingOption.NalHrdConformance
            );
            logDiffU16(
                "CodingOption.VuiNalHrdParameters",
                reqExt.codingOption.VuiNalHrdParameters,
                negExt.codingOption.VuiNalHrdParameters
            );
            logDiffU16(
                "CodingOption.AUDelimiter",
                reqExt.codingOption.AUDelimiter,
                negExt.codingOption.AUDelimiter
            );
            logDiffU16(
                "CodingOption.PicTimingSEI",
                reqExt.codingOption.PicTimingSEI,
                negExt.codingOption.PicTimingSEI
            );
            logDiffU16("CodingOption.CAVLC", reqExt.codingOption.CAVLC, negExt.codingOption.CAVLC);
            break;
        case MFX_EXTBUFF_CODING_OPTION2:
            logDiffU16(
                "CodingOption2.RepeatPPS",
                reqExt.codingOption2.RepeatPPS,
                negExt.codingOption2.RepeatPPS
            );
            logDiffU16(
                "CodingOption2.LookAheadDepth",
                reqExt.codingOption2.LookAheadDepth,
                negExt.codingOption2.LookAheadDepth
            );
            logDiffU16(
                "CodingOption2.BRefType",
                reqExt.codingOption2.BRefType,
                negExt.codingOption2.BRefType
            );
            logDiffU16(
                "CodingOption2.MBBRC", reqExt.codingOption2.MBBRC, negExt.codingOption2.MBBRC
            );
            logDiffU16(
                "CodingOption2.ExtBRC", reqExt.codingOption2.ExtBRC, negExt.codingOption2.ExtBRC
            );
            logDiffU16(
                "CodingOption2.SkipFrame",
                reqExt.codingOption2.SkipFrame,
                negExt.codingOption2.SkipFrame
            );
            logDiffU16(
                "CodingOption2.IntRefType",
                reqExt.codingOption2.IntRefType,
                negExt.codingOption2.IntRefType
            );
            logDiffU16(
                "CodingOption2.IntRefCycleSize",
                reqExt.codingOption2.IntRefCycleSize,
                negExt.codingOption2.IntRefCycleSize
            );
            break;
        case MFX_EXTBUFF_CODING_OPTION3:
            logDiffU16(
                "CodingOption3.ScenarioInfo",
                reqExt.codingOption3.ScenarioInfo,
                negExt.codingOption3.ScenarioInfo
            );
            logDiffU16(
                "CodingOption3.LowDelayBRC",
                reqExt.codingOption3.LowDelayBRC,
                negExt.codingOption3.LowDelayBRC
            );
            logDiffU16("CodingOption3.GPB", reqExt.codingOption3.GPB, negExt.codingOption3.GPB);
            break;
        case MFX_EXTBUFF_AV1_BITSTREAM_PARAM:
            logDiffU16(
                "AV1BitstreamParam.WriteIVFHeaders",
                reqExt.av1BitstreamParam.WriteIVFHeaders,
                negExt.av1BitstreamParam.WriteIVFHeaders
            );
            break;
        case MFX_EXTBUFF_AV1_TILE_PARAM:
            logDiffU16(
                "AV1TileParam.NumTileColumns",
                reqExt.av1TileParam.NumTileColumns,
                negExt.av1TileParam.NumTileColumns
            );
            logDiffU16(
                "AV1TileParam.NumTileRows",
                reqExt.av1TileParam.NumTileRows,
                negExt.av1TileParam.NumTileRows
            );
            break;
        case MFX_EXTBUFF_VIDEO_SIGNAL_INFO:
            logDiffU16(
                "VideoSignalInfo.VideoFullRange",
                reqExt.videoSignalInfo.VideoFullRange,
                negExt.videoSignalInfo.VideoFullRange
            );
            logDiffU16(
                "VideoSignalInfo.ColourPrimaries",
                reqExt.videoSignalInfo.ColourPrimaries,
                negExt.videoSignalInfo.ColourPrimaries
            );
            logDiffU16(
                "VideoSignalInfo.TransferCharacteristics",
                reqExt.videoSignalInfo.TransferCharacteristics,
                negExt.videoSignalInfo.TransferCharacteristics
            );
            logDiffU16(
                "VideoSignalInfo.MatrixCoefficients",
                reqExt.videoSignalInfo.MatrixCoefficients,
                negExt.videoSignalInfo.MatrixCoefficients
            );
            break;
        default:
            break;
        }
    }
}

class ScopedTimerPeriod {
public:
    explicit ScopedTimerPeriod(UINT periodMs)
        : m_periodMs(periodMs)
        , m_active(false) { }

    void Activate() {
        if (!m_active && m_periodMs > 0) {
            m_active = (timeBeginPeriod(m_periodMs) == TIMERR_NOERROR);
        }
    }

    ~ScopedTimerPeriod() {
        if (m_active) {
            timeEndPeriod(m_periodMs);
        }
    }

    ScopedTimerPeriod(const ScopedTimerPeriod&) = delete;
    ScopedTimerPeriod& operator=(const ScopedTimerPeriod&) = delete;

private:
    UINT m_periodMs;
    bool m_active;
};

UINT ResolveDstArraySlice(UINT arraySize) {
    if (arraySize <= 1) {
        return 0;
    }

    // Do not dereference opaque oneVPL 2.x Data.MemId handles; fail cleanly instead of risking UB.
    throw MakeException(
        "Unsupported D3D11 Texture2DArray encode surface (ArraySize=%u)", arraySize
    );
}

} // namespace

VideoEncoderVPL::VideoEncoderVPL(std::shared_ptr<CD3DRender> d3dRender, int width, int height)
    : m_d3dRender(std::move(d3dRender))
    , m_codec(Settings_Instance()->m_codec)
    , m_refreshRate(std::max(1, Settings_Instance()->m_refreshRate))
    , m_renderWidth(width)
    , m_renderHeight(height)
    , m_bitrateBps(30'000'000ULL)
    , m_use10bit(Settings_Instance()->m_use10bitEncoder)
    , m_enableHdr(Settings_Instance()->m_enableHdr)
    , m_useFullRange(true)
    , m_mfxCodecId(0)
    , m_forceNextIdr(false)
    , m_lastVbvRebandTime {}
    , m_hasVbvRebandTime(false)
    , m_timerResolution(1)
    , m_loader(nullptr)
    , m_session(nullptr)
    , m_encoderInitialized(false)
    , m_encodeParams {}
    , m_extCodingOption {}
    , m_extCodingOption2 {}
    , m_extCodingOption3 {}
    , m_extVideoSignalInfo {}
    , m_extAv1BitstreamParam {}
    , m_extAv1TileParam {}
    , m_extEncoderResetOption {}
    , m_bitstream {} { }

VideoEncoderVPL::~VideoEncoderVPL() { Shutdown(); }

void VideoEncoderVPL::Initialize() {
    Debug(
        "Initializing VideoEncoderVPL. Width=%d Height=%d Codec=%d 10bit=%d HDR=%d\n",
        m_renderWidth,
        m_renderHeight,
        m_codec,
        m_use10bit ? 1 : 0,
        m_enableHdr ? 1 : 0
    );

    try {
        TIMECAPS tc = {};
        m_timerResolution = (timeGetDevCaps(&tc, sizeof(tc)) == TIMERR_NOERROR && tc.wPeriodMin > 0)
            ? tc.wPeriodMin
            : 1;
        m_pendingTimestamps.clear();
        m_lastVbvRebandTime = {};
        m_hasVbvRebandTime = false;

        if (!m_d3dRender || !m_d3dRender->GetDevice() || !m_d3dRender->GetContext()) {
            throw MakeException("D3D11 device is not initialized");
        }

        // Validate codec selection first.
        switch (m_codec) {
        case ALVR_CODEC_H264:
            if (m_use10bit) {
                throw MakeException("H.264 10-bit encoding is not supported by Intel oneVPL");
            }
            m_mfxCodecId = MFX_CODEC_AVC;
            break;
        case ALVR_CODEC_HEVC:
            m_mfxCodecId = MFX_CODEC_HEVC;
            break;
        case ALVR_CODEC_AV1:
            m_mfxCodecId = MFX_CODEC_AV1;
            break;
        default:
            throw MakeException("Unsupported video codec %d", m_codec);
        }

        // Fail fast if active DXGI adapter is not Intel (VendorId == 0x8086).
        ComPtr<IDXGIDevice> dxgiDevice;
        HRESULT hr = m_d3dRender->GetDevice()->QueryInterface(IID_PPV_ARGS(&dxgiDevice));
        if (FAILED(hr)) {
            throw MakeException("Failed to query IDXGIDevice (hr=0x%08X)", hr);
        }

        ComPtr<IDXGIAdapter> dxgiAdapter;
        hr = dxgiDevice->GetAdapter(&dxgiAdapter);
        if (FAILED(hr)) {
            throw MakeException("Failed to get IDXGIAdapter (hr=0x%08X)", hr);
        }

        DXGI_ADAPTER_DESC adapterDesc = {};
        hr = dxgiAdapter->GetDesc(&adapterDesc);
        if (FAILED(hr)) {
            throw MakeException("Failed to get DXGI_ADAPTER_DESC (hr=0x%08X)", hr);
        }

        if (adapterDesc.VendorId != INTEL_VENDOR_ID) {
            throw MakeException(
                "Active DXGI adapter is not Intel (VendorId=0x%04X, DeviceId=0x%04X)",
                adapterDesc.VendorId,
                adapterDesc.DeviceId
            );
        }

        int32_t adapterIndex = -1;
        std::wstring adapterName;
        m_d3dRender->GetAdapterInfo(&adapterIndex, adapterName);

        Debug(
            "Intel DXGI adapter detected: index=%d VendorId=0x%04X DeviceId=0x%04X\n",
            adapterIndex,
            adapterDesc.VendorId,
            adapterDesc.DeviceId
        );

        CreateSession(adapterDesc, adapterIndex);

        mfxStatus sts
            = MFXVideoCORE_SetHandle(m_session, MFX_HANDLE_D3D11_DEVICE, m_d3dRender->GetDevice());
        if (sts < MFX_ERR_NONE) {
            throw MakeException(
                "MFXVideoCORE_SetHandle(MFX_HANDLE_D3D11_DEVICE) failed: %s (%d)",
                MfxStatusToString(sts),
                sts
            );
        }

        // Seed initial bitrate and framerate from the active session when available,
        // falling back to 30 Mbps / Settings refresh rate if not yet ready.
        auto initialParams = GetDynamicEncoderParams();
        if (initialParams.updated) {
            if (initialParams.bitrate_bps > 0) {
                m_bitrateBps = initialParams.bitrate_bps;
            }
            if (std::isfinite(initialParams.framerate) && initialParams.framerate >= 1.0f) {
                m_refreshRate = static_cast<int>(std::lround(initialParams.framerate));
            }
        }

        FillEncodeParams(m_bitrateBps, static_cast<uint32_t>(m_refreshRate));
        QueryAndNegotiateEncodeParams();

        sts = MFXVideoENCODE_Init(m_session, &m_encodeParams);
        if (sts < MFX_ERR_NONE) {
            throw MakeException("MFXVideoENCODE_Init failed: %s (%d)", MfxStatusToString(sts), sts);
        }
        if (sts > MFX_ERR_NONE) {
            Warn(
                "VideoEncoderVPL: MFXVideoENCODE_Init returned warning: %s (%d)\n",
                MfxStatusToString(sts),
                sts
            );
        }
        m_encoderInitialized = true;

        // Synchronize driver-adjusted parameters back into m_encodeParams so subsequent
        // MFXVideoENCODE_Reset calls never pass stale values, then size the bitstream buffer.
        SyncEncodeParams();
        EnsureBitstreamBufferCapacity();

        Info(
            "VideoEncoderVPL initialized successfully (Codec=%d, %dx%d @ %d Hz, %s, %s)\n",
            m_codec,
            m_renderWidth,
            m_renderHeight,
            m_refreshRate,
            m_use10bit ? "P010" : "NV12",
            m_enableHdr ? "HDR" : "SDR"
        );
    } catch (...) {
        Shutdown();
        throw;
    }
}

void VideoEncoderVPL::CreateSession(const DXGI_ADAPTER_DESC& adapterDesc, int32_t adapterIndex) {
    m_loader = MFXLoad();
    if (!m_loader) {
        throw MakeException("MFXLoad failed: Intel oneVPL runtime not found");
    }

    auto configureBaseFilters = [this](mfxLoader loader) {
        mfxStatus sts
            = AddConfigFilterU32(loader, "mfxImplDescription.Impl", MFX_IMPL_TYPE_HARDWARE);
        if (sts != MFX_ERR_NONE) {
            throw MakeException(
                "MFXSetConfigFilterProperty(Impl) failed: %s (%d)", MfxStatusToString(sts), sts
            );
        }
        sts = AddConfigFilterU32(
            loader, "mfxImplDescription.AccelerationMode", MFX_ACCEL_MODE_VIA_D3D11
        );
        if (sts != MFX_ERR_NONE) {
            throw MakeException(
                "MFXSetConfigFilterProperty(AccelerationMode) failed: %s (%d)",
                MfxStatusToString(sts),
                sts
            );
        }
        sts = AddConfigFilterU32(loader, "mfxImplDescription.VendorID", INTEL_VENDOR_ID);
        if (sts != MFX_ERR_NONE) {
            throw MakeException(
                "MFXSetConfigFilterProperty(VendorID) failed: %s (%d)", MfxStatusToString(sts), sts
            );
        }
        sts = AddConfigFilterU32(
            loader, "mfxImplDescription.mfxEncoderDescription.encoder.CodecID", m_mfxCodecId
        );
        if (sts != MFX_ERR_NONE) {
            throw MakeException(
                "MFXSetConfigFilterProperty(CodecID) failed: %s (%d)", MfxStatusToString(sts), sts
            );
        }
    };

    configureBaseFilters(m_loader);

    // Match the active Intel DXGI adapter by LUID or DeviceID among enumerated implementations.
    mfxU32 selectedImplIdx = 0;
    bool foundMatchingImpl = false;
    bool foundAnyImpl = false;

    for (mfxU32 idx = 0;; ++idx) {
        mfxHDL descHdl = nullptr;
        mfxStatus sts
            = MFXEnumImplementations(m_loader, idx, MFX_IMPLCAPS_IMPLDESCSTRUCTURE, &descHdl);
        if (sts == MFX_ERR_NOT_FOUND) {
            break;
        }
        if (sts != MFX_ERR_NONE || !descHdl) {
            continue;
        }

        if (!foundAnyImpl) {
            selectedImplIdx = idx;
            foundAnyImpl = true;
        }

        MFXDispReleaseImplDescription(m_loader, descHdl);

        mfxHDL extDevHdl = nullptr;
        sts = MFXEnumImplementations(m_loader, idx, MFX_IMPLCAPS_DEVICE_ID_EXTENDED, &extDevHdl);
        if (sts == MFX_ERR_NONE && extDevHdl) {
            const auto* extDev = static_cast<const mfxExtendedDeviceId*>(extDevHdl);
            bool luidMatches = extDev->LUIDValid
                && std::memcmp(extDev->DeviceLUID, &adapterDesc.AdapterLuid, sizeof(LUID)) == 0;
            bool deviceIdMatches = (extDev->VendorID == adapterDesc.VendorId)
                && (extDev->DeviceID == adapterDesc.DeviceId);

            MFXDispReleaseImplDescription(m_loader, extDevHdl);

            if (luidMatches) {
                selectedImplIdx = idx;
                foundMatchingImpl = true;
                break;
            }
            if (deviceIdMatches && !foundMatchingImpl) {
                selectedImplIdx = idx;
                foundMatchingImpl = true;
            }
        }
    }

    if (foundAnyImpl) {
        mfxStatus sts = MFXCreateSession(m_loader, selectedImplIdx, &m_session);
        if (sts == MFX_ERR_NONE && m_session) {
            return;
        }
        Debug(
            "MFXCreateSession(idx=%u) failed with %s (%d), trying DXGIAdapterIndex filter\n",
            selectedImplIdx,
            MfxStatusToString(sts),
            sts
        );
    }

    // Fallback: filter explicitly by DXGIAdapterIndex if available.
    if (adapterIndex >= 0) {
        MFXUnload(m_loader);
        m_loader = MFXLoad();
        if (!m_loader) {
            throw MakeException("MFXLoad failed on DXGIAdapterIndex retry");
        }
        configureBaseFilters(m_loader);
        AddConfigFilterU32(m_loader, "DXGIAdapterIndex", static_cast<mfxU32>(adapterIndex));
        mfxStatus sts = MFXCreateSession(m_loader, 0, &m_session);
        if (sts == MFX_ERR_NONE && m_session) {
            return;
        }
        throw MakeException(
            "MFXCreateSession failed for Intel DXGI adapter %d: %s (%d). "
            "Ensure Intel graphics driver with oneVPL GPU runtime is installed.",
            adapterIndex,
            MfxStatusToString(sts),
            sts
        );
    }

    throw MakeException(
        "No compatible Intel oneVPL D3D11 hardware implementation found for codec %d", m_codec
    );
}

void VideoEncoderVPL::InitVideoProcessor() {
    if (m_videoProcessor) {
        return;
    }

    ID3D11Device* device = m_d3dRender->GetDevice();
    ID3D11DeviceContext* context = m_d3dRender->GetContext();

    HRESULT hr = device->QueryInterface(IID_PPV_ARGS(&m_videoDevice));
    if (FAILED(hr)) {
        throw MakeException(
            "Failed to query ID3D11VideoDevice (hr=0x%08X). "
            "Ensure D3D11_CREATE_DEVICE_VIDEO_SUPPORT is enabled.",
            hr
        );
    }

    hr = context->QueryInterface(IID_PPV_ARGS(&m_videoContext));
    if (FAILED(hr)) {
        throw MakeException("Failed to query ID3D11VideoContext (hr=0x%08X)", hr);
    }

    D3D11_VIDEO_PROCESSOR_CONTENT_DESC contentDesc = {};
    contentDesc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
    contentDesc.InputFrameRate.Numerator = static_cast<UINT>(m_refreshRate);
    contentDesc.InputFrameRate.Denominator = 1;
    contentDesc.InputWidth = static_cast<UINT>(m_renderWidth);
    contentDesc.InputHeight = static_cast<UINT>(m_renderHeight);
    contentDesc.OutputFrameRate.Numerator = static_cast<UINT>(m_refreshRate);
    contentDesc.OutputFrameRate.Denominator = 1;
    contentDesc.OutputWidth = static_cast<UINT>(m_renderWidth);
    contentDesc.OutputHeight = static_cast<UINT>(m_renderHeight);
    contentDesc.Usage = D3D11_VIDEO_USAGE_OPTIMAL_SPEED;

    hr = m_videoDevice->CreateVideoProcessorEnumerator(&contentDesc, &m_videoProcessorEnumerator);
    if (FAILED(hr)) {
        throw MakeException("CreateVideoProcessorEnumerator failed (hr=0x%08X)", hr);
    }

    hr = m_videoDevice->CreateVideoProcessor(
        m_videoProcessorEnumerator.Get(), 0, &m_videoProcessor
    );
    if (FAILED(hr)) {
        throw MakeException("CreateVideoProcessor failed (hr=0x%08X)", hr);
    }

    D3D11_TEXTURE2D_DESC rgbaDesc = {};
    rgbaDesc.Width = static_cast<UINT>(m_renderWidth);
    rgbaDesc.Height = static_cast<UINT>(m_renderHeight);
    rgbaDesc.MipLevels = 1;
    rgbaDesc.ArraySize = 1;
    rgbaDesc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    rgbaDesc.SampleDesc.Count = 1;
    rgbaDesc.Usage = D3D11_USAGE_DEFAULT;
    rgbaDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;

    hr = device->CreateTexture2D(&rgbaDesc, nullptr, &m_rgbaStagingTexture);
    if (FAILED(hr)) {
        throw MakeException("Failed to create RGBA staging texture (hr=0x%08X)", hr);
    }

    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC inputViewDesc = {};
    inputViewDesc.FourCC = 0;
    inputViewDesc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
    inputViewDesc.Texture2D.MipSlice = 0;
    inputViewDesc.Texture2D.ArraySlice = 0;

    hr = m_videoDevice->CreateVideoProcessorInputView(
        m_rgbaStagingTexture.Get(), m_videoProcessorEnumerator.Get(), &inputViewDesc, &m_vpInputView
    );
    if (FAILED(hr)) {
        throw MakeException("CreateVideoProcessorInputView failed (hr=0x%08X)", hr);
    }

    D3D11_TEXTURE2D_DESC yuvDesc = {};
    yuvDesc.Width = static_cast<UINT>(m_renderWidth);
    yuvDesc.Height = static_cast<UINT>(m_renderHeight);
    yuvDesc.MipLevels = 1;
    yuvDesc.ArraySize = 1;
    yuvDesc.Format = m_use10bit ? DXGI_FORMAT_P010 : DXGI_FORMAT_NV12;
    yuvDesc.SampleDesc.Count = 1;
    yuvDesc.Usage = D3D11_USAGE_DEFAULT;
    yuvDesc.BindFlags = D3D11_BIND_RENDER_TARGET;

    hr = device->CreateTexture2D(&yuvDesc, nullptr, &m_yuvConvertTexture);
    if (FAILED(hr)) {
        throw MakeException("Failed to create YUV conversion texture (hr=0x%08X)", hr);
    }

    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC outputViewDesc = {};
    outputViewDesc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
    outputViewDesc.Texture2D.MipSlice = 0;

    hr = m_videoDevice->CreateVideoProcessorOutputView(
        m_yuvConvertTexture.Get(),
        m_videoProcessorEnumerator.Get(),
        &outputViewDesc,
        &m_vpOutputView
    );
    if (FAILED(hr)) {
        throw MakeException("CreateVideoProcessorOutputView failed (hr=0x%08X)", hr);
    }

    m_videoContext->VideoProcessorSetStreamFrameFormat(
        m_videoProcessor.Get(), 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE
    );
    m_videoContext->VideoProcessorSetStreamAutoProcessingMode(m_videoProcessor.Get(), 0, FALSE);

    ComPtr<ID3D11VideoContext1> videoContext1;
    if (SUCCEEDED(m_videoContext.As(&videoContext1))) {
        videoContext1->VideoProcessorSetStreamColorSpace1(
            m_videoProcessor.Get(), 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
        );
        videoContext1->VideoProcessorSetOutputColorSpace1(
            m_videoProcessor.Get(),
            m_useFullRange ? DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709
                           : DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
        );
    } else {
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE inputColorSpace = {};
        inputColorSpace.Usage = 0;
        inputColorSpace.RGB_Range = 0;
        inputColorSpace.YCbCr_Matrix = 1;
        inputColorSpace.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255;
        m_videoContext->VideoProcessorSetStreamColorSpace(
            m_videoProcessor.Get(), 0, &inputColorSpace
        );

        D3D11_VIDEO_PROCESSOR_COLOR_SPACE outputColorSpace = {};
        outputColorSpace.Usage = 0;
        outputColorSpace.RGB_Range = 0;
        outputColorSpace.YCbCr_Matrix = 1;
        outputColorSpace.Nominal_Range = m_useFullRange
            ? D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255
            : D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235;
        m_videoContext->VideoProcessorSetOutputColorSpace(
            m_videoProcessor.Get(), &outputColorSpace
        );
    }
}

void VideoEncoderVPL::ConfigureBitrateAndVbv(
    uint64_t bitrateBps, uint32_t framerate, bool configureVbv
) {
    const uint32_t safeFramerate = std::max<uint32_t>(1, framerate);
    const uint64_t bitrateKbps = std::max<uint64_t>(100, (bitrateBps + 500) / 1000);
    const bool isVbr = (m_encodeParams.mfx.RateControlMethod == MFX_RATECONTROL_VBR);
    const uint64_t maxBitrateKbps
        = isVbr ? std::max<uint64_t>(bitrateKbps + 1, (bitrateKbps * 3 + 1) / 2) : bitrateKbps;

    mfxU16 multiplier = FIXED_BRC_PARAM_MULTIPLIER;
    if (configureVbv) {
        m_encodeParams.mfx.BRCParamMultiplier = multiplier;
        const mfxU16 quantizedVbv
            = ComputeQuantizedBufferSizeInKB(bitrateBps, safeFramerate, multiplier);
        m_encodeParams.mfx.BufferSizeInKB = quantizedVbv;
        // Full 1.1-frame initial delay (matching NVENC) prevents startup/reconnect IDR starvation.
        m_encodeParams.mfx.InitialDelayInKB = quantizedVbv;
    } else {
        multiplier = std::max<mfxU16>(1, m_encodeParams.mfx.BRCParamMultiplier);
    }

    const mfxU16 quantizedTargetKbps = static_cast<mfxU16>(
        std::clamp<uint64_t>((bitrateKbps + multiplier / 2) / multiplier, 1, 65535)
    );
    const mfxU16 quantizedMaxKbps = isVbr
        ? static_cast<mfxU16>(std::clamp<uint64_t>(
              std::max<uint64_t>(quantizedTargetKbps, (maxBitrateKbps + multiplier / 2) / multiplier),
              1,
              65535
          ))
        : quantizedTargetKbps;
    m_encodeParams.mfx.TargetKbps = quantizedTargetKbps;
    m_encodeParams.mfx.MaxKbps = quantizedMaxKbps;
    m_encodeParams.mfx.FrameInfo.FrameRateExtN = safeFramerate;
    m_encodeParams.mfx.FrameInfo.FrameRateExtD = 1;
}

void VideoEncoderVPL::SyncExtParamPointers() {
    m_encodeParams.ExtParam = m_extBuffers.empty() ? nullptr : m_extBuffers.data();
    m_encodeParams.NumExtParam = static_cast<mfxU16>(m_extBuffers.size());
}

void VideoEncoderVPL::SyncEncodeParams() {
    const mfxU16 prevIoPattern = m_encodeParams.IOPattern;
    mfxVideoParam syncedParams = m_encodeParams;
    syncedParams.ExtParam = m_extBuffers.empty() ? nullptr : m_extBuffers.data();
    syncedParams.NumExtParam = static_cast<mfxU16>(m_extBuffers.size());

    mfxStatus sts = MFXVideoENCODE_GetVideoParam(m_session, &syncedParams);
    if (sts >= MFX_ERR_NONE) {
        m_encodeParams = syncedParams;
        if (m_encodeParams.IOPattern == 0) {
            m_encodeParams.IOPattern = prevIoPattern;
        }
        SyncExtParamPointers();
        if (sts > MFX_ERR_NONE) {
            Debug(
                "VideoEncoderVPL: MFXVideoENCODE_GetVideoParam warning: %s (%d)\n",
                MfxStatusToString(sts),
                sts
            );
        }
        return;
    }

    Debug(
        "VideoEncoderVPL: MFXVideoENCODE_GetVideoParam with ExtParam returned %s (%d); retrying "
        "without ExtParam\n",
        MfxStatusToString(sts),
        sts
    );
    mfxVideoParam baseParams = {};
    sts = MFXVideoENCODE_GetVideoParam(m_session, &baseParams);
    if (sts >= MFX_ERR_NONE) {
        m_encodeParams = baseParams;
        if (m_encodeParams.IOPattern == 0) {
            m_encodeParams.IOPattern = prevIoPattern;
        }
        SyncExtParamPointers();
    } else {
        Warn(
            "VideoEncoderVPL: MFXVideoENCODE_GetVideoParam failed: %s (%d)\n",
            MfxStatusToString(sts),
            sts
        );
    }
}

void VideoEncoderVPL::FillEncodeParams(uint64_t bitrateBps, uint32_t framerate) {
    const auto* settings = Settings_Instance();

    m_encodeParams = {};
    m_extCodingOption = {};
    m_extCodingOption2 = {};
    m_extCodingOption3 = {};
    m_extVideoSignalInfo = {};
    m_extAv1BitstreamParam = {};
    m_extAv1TileParam = {};
    m_extEncoderResetOption = {};
    m_extBuffers.clear();

    m_encodeParams.IOPattern = MFX_IOPATTERN_IN_VIDEO_MEMORY;
    m_encodeParams.AsyncDepth
        = static_cast<mfxU16>(std::clamp<uint32_t>(settings->m_intelAsyncDepth, 1, 4));

    m_encodeParams.mfx.LowPower
        = settings->m_intelLowPowerMode ? MFX_CODINGOPTION_ON : MFX_CODINGOPTION_OFF;
    m_encodeParams.mfx.CodecId = m_mfxCodecId;

    switch (settings->m_intelQualityPreset) {
    case MFX_TARGETUSAGE_BEST_QUALITY:
        m_encodeParams.mfx.TargetUsage = MFX_TARGETUSAGE_BEST_QUALITY;
        break;
    case MFX_TARGETUSAGE_BALANCED:
        m_encodeParams.mfx.TargetUsage = MFX_TARGETUSAGE_BALANCED;
        break;
    case MFX_TARGETUSAGE_BEST_SPEED:
        m_encodeParams.mfx.TargetUsage = MFX_TARGETUSAGE_BEST_SPEED;
        break;
    default:
        switch (settings->m_encoderQualityPreset) {
        case ALVR_QUALITY:
            m_encodeParams.mfx.TargetUsage = MFX_TARGETUSAGE_BEST_QUALITY;
            break;
        case ALVR_BALANCED:
            m_encodeParams.mfx.TargetUsage = MFX_TARGETUSAGE_BALANCED;
            break;
        case ALVR_SPEED:
        default:
            m_encodeParams.mfx.TargetUsage = MFX_TARGETUSAGE_BEST_SPEED;
            break;
        }
        break;
    }

    switch (settings->m_rateControlMode) {
    case ALVR_VBR:
        m_encodeParams.mfx.RateControlMethod = MFX_RATECONTROL_VBR;
        break;
    case ALVR_CBR:
    default:
        m_encodeParams.mfx.RateControlMethod = MFX_RATECONTROL_CBR;
        break;
    }

    // Low-latency VR GOP: no B-frames (GopRefDist = 1), manual IDR insertion.
    m_encodeParams.mfx.GopPicSize = 0xFFFF;
    m_encodeParams.mfx.GopRefDist = 1;
    m_encodeParams.mfx.NumRefFrame = 1;

    switch (m_codec) {
    case ALVR_CODEC_H264:
        m_encodeParams.mfx.IdrInterval = 0;
        switch (settings->m_h264Profile) {
        case ALVR_H264_PROFILE_BASELINE:
            m_encodeParams.mfx.CodecProfile = MFX_PROFILE_AVC_CONSTRAINED_BASELINE;
            break;
        case ALVR_H264_PROFILE_MAIN:
            m_encodeParams.mfx.CodecProfile = MFX_PROFILE_AVC_MAIN;
            break;
        case ALVR_H264_PROFILE_HIGH:
        default:
            m_encodeParams.mfx.CodecProfile = MFX_PROFILE_AVC_HIGH;
            break;
        }
        break;
    case ALVR_CODEC_HEVC:
        // In HEVC, IdrInterval = 1 means every I-frame is an IDR frame.
        m_encodeParams.mfx.IdrInterval = 1;
        m_encodeParams.mfx.CodecProfile
            = m_use10bit ? MFX_PROFILE_HEVC_MAIN10 : MFX_PROFILE_HEVC_MAIN;
        break;
    case ALVR_CODEC_AV1:
        m_encodeParams.mfx.IdrInterval = 0;
        m_encodeParams.mfx.CodecProfile = MFX_PROFILE_AV1_MAIN;
        break;
    }

    m_encodeParams.mfx.FrameInfo.FourCC = m_use10bit ? MFX_FOURCC_P010 : MFX_FOURCC_NV12;
    m_encodeParams.mfx.FrameInfo.ChromaFormat = MFX_CHROMAFORMAT_YUV420;
    m_encodeParams.mfx.FrameInfo.BitDepthLuma = m_use10bit ? 10 : 8;
    m_encodeParams.mfx.FrameInfo.BitDepthChroma = m_use10bit ? 10 : 8;
    m_encodeParams.mfx.FrameInfo.Shift = m_use10bit ? 1 : 0;
    m_encodeParams.mfx.FrameInfo.PicStruct = MFX_PICSTRUCT_PROGRESSIVE;
    m_encodeParams.mfx.FrameInfo.CropX = 0;
    m_encodeParams.mfx.FrameInfo.CropY = 0;
    m_encodeParams.mfx.FrameInfo.CropW = static_cast<mfxU16>(m_renderWidth);
    m_encodeParams.mfx.FrameInfo.CropH = static_cast<mfxU16>(m_renderHeight);
    m_encodeParams.mfx.FrameInfo.Width = Align16(m_renderWidth);
    m_encodeParams.mfx.FrameInfo.Height = Align16(m_renderHeight);
    m_encodeParams.mfx.FrameInfo.AspectRatioW = 1;
    m_encodeParams.mfx.FrameInfo.AspectRatioH = 1;

    ConfigureBitrateAndVbv(bitrateBps, framerate, true);

    // Extension buffers for AVC / HEVC
    if (m_codec == ALVR_CODEC_H264 || m_codec == ALVR_CODEC_HEVC) {
        const bool enableCbrFiller = (m_encodeParams.mfx.RateControlMethod == MFX_RATECONTROL_CBR)
            && settings->m_fillerData;

        m_extCodingOption.Header.BufferId = MFX_EXTBUFF_CODING_OPTION;
        m_extCodingOption.Header.BufferSz = sizeof(mfxExtCodingOption);
        m_extCodingOption.AUDelimiter = MFX_CODINGOPTION_OFF;
        m_extCodingOption.PicTimingSEI = MFX_CODINGOPTION_OFF;
        m_extCodingOption.MaxDecFrameBuffering = 1;
        m_extCodingOption.NalHrdConformance
            = enableCbrFiller ? MFX_CODINGOPTION_ON : MFX_CODINGOPTION_OFF;
        m_extCodingOption.VuiNalHrdParameters
            = enableCbrFiller ? MFX_CODINGOPTION_ON : MFX_CODINGOPTION_OFF;
        if (m_codec == ALVR_CODEC_H264) {
            m_extCodingOption.CAVLC = (settings->m_entropyCoding == ALVR_CAVLC)
                ? MFX_CODINGOPTION_ON
                : MFX_CODINGOPTION_OFF;
        }
        m_extBuffers.push_back(&m_extCodingOption.Header);

        m_extCodingOption2.Header.BufferId = MFX_EXTBUFF_CODING_OPTION2;
        m_extCodingOption2.Header.BufferSz = sizeof(mfxExtCodingOption2);
        m_extCodingOption2.RepeatPPS = MFX_CODINGOPTION_ON;
        m_extCodingOption2.LookAheadDepth = 0;
        m_extCodingOption2.BRefType = MFX_B_REF_OFF;
        m_extCodingOption2.MBBRC = MFX_CODINGOPTION_OFF;
        m_extCodingOption2.ExtBRC = MFX_CODINGOPTION_OFF;
        m_extCodingOption2.SkipFrame = MFX_SKIPFRAME_NO_SKIP;
        if (settings->m_intelEnableIntraRefresh) {
            m_extCodingOption2.IntRefType = MFX_REFRESH_VERTICAL;
            m_extCodingOption2.IntRefCycleSize = static_cast<mfxU16>(
                std::clamp<uint32_t>(settings->m_intelIntraRefreshCycleSize, 2, 120)
            );
        }
        m_extBuffers.push_back(&m_extCodingOption2.Header);
    } else if (m_codec == ALVR_CODEC_AV1) {
        // Emit raw OBU streams without IVF container framing for ParseFrameNals.
        m_extAv1BitstreamParam.Header.BufferId = MFX_EXTBUFF_AV1_BITSTREAM_PARAM;
        m_extAv1BitstreamParam.Header.BufferSz = sizeof(mfxExtAV1BitstreamParam);
        m_extAv1BitstreamParam.WriteIVFHeaders = MFX_CODINGOPTION_OFF;
        m_extBuffers.push_back(&m_extAv1BitstreamParam.Header);

        // Stereo side-by-side tiling for parallel AV1 encoding/decoding (2 columns x 1 row).
        m_extAv1TileParam.Header.BufferId = MFX_EXTBUFF_AV1_TILE_PARAM;
        m_extAv1TileParam.Header.BufferSz = sizeof(mfxExtAV1TileParam);
        m_extAv1TileParam.NumTileColumns = 2;
        m_extAv1TileParam.NumTileRows = 1;
        m_extBuffers.push_back(&m_extAv1TileParam.Header);
    }

    // Low-latency game-streaming rate control hints (optional; validated via Query).
    m_extCodingOption3.Header.BufferId = MFX_EXTBUFF_CODING_OPTION3;
    m_extCodingOption3.Header.BufferSz = sizeof(mfxExtCodingOption3);
    m_extCodingOption3.ScenarioInfo = MFX_SCENARIO_GAME_STREAMING;
    m_extCodingOption3.LowDelayBRC = MFX_CODINGOPTION_ON;
    if (m_codec == ALVR_CODEC_HEVC) {
        m_extCodingOption3.GPB = MFX_CODINGOPTION_OFF;
    }
    m_extBuffers.push_back(&m_extCodingOption3.Header);

    // VUI color metadata: BT.709 for SDR, BT.2020 for HDR.
    const VideoColorSignalInfo colorInfo
        = VideoEncoder::GetColorSignalInfo(m_enableHdr, m_useFullRange);
    m_extVideoSignalInfo.Header.BufferId = MFX_EXTBUFF_VIDEO_SIGNAL_INFO;
    m_extVideoSignalInfo.Header.BufferSz = sizeof(mfxExtVideoSignalInfo);
    m_extVideoSignalInfo.VideoFormat = colorInfo.videoFormat;
    m_extVideoSignalInfo.VideoFullRange = colorInfo.videoFullRange;
    m_extVideoSignalInfo.ColourDescriptionPresent = colorInfo.colourDescriptionPresent;
    m_extVideoSignalInfo.ColourPrimaries = colorInfo.colourPrimaries;
    m_extVideoSignalInfo.TransferCharacteristics = colorInfo.transferCharacteristics;
    m_extVideoSignalInfo.MatrixCoefficients = colorInfo.matrixCoefficients;
    m_extBuffers.push_back(&m_extVideoSignalInfo.Header);

    SyncExtParamPointers();
}

void VideoEncoderVPL::QueryAndNegotiateEncodeParams() {
    std::vector<mfxU32> configuredIds;
    configuredIds.reserve(m_extBuffers.size());
    for (mfxExtBuffer* ext : m_extBuffers) {
        if (ext) {
            configuredIds.push_back(ext->BufferId);
        }
    }

    const mfxVideoParam baseParams = m_encodeParams;
    ExtBufferSet baseExt {};
    baseExt.codingOption = m_extCodingOption;
    baseExt.codingOption2 = m_extCodingOption2;
    baseExt.codingOption3 = m_extCodingOption3;
    baseExt.videoSignalInfo = m_extVideoSignalInfo;
    baseExt.av1BitstreamParam = m_extAv1BitstreamParam;
    baseExt.av1TileParam = m_extAv1TileParam;

    auto getMemberPtr = [this](mfxU32 bufferId) -> mfxExtBuffer* {
        switch (bufferId) {
        case MFX_EXTBUFF_CODING_OPTION:
            return &m_extCodingOption.Header;
        case MFX_EXTBUFF_CODING_OPTION2:
            return &m_extCodingOption2.Header;
        case MFX_EXTBUFF_CODING_OPTION3:
            return &m_extCodingOption3.Header;
        case MFX_EXTBUFF_VIDEO_SIGNAL_INFO:
            return &m_extVideoSignalInfo.Header;
        case MFX_EXTBUFF_AV1_BITSTREAM_PARAM:
            return &m_extAv1BitstreamParam.Header;
        case MFX_EXTBUFF_AV1_TILE_PARAM:
            return &m_extAv1TileParam.Header;
        default:
            return nullptr;
        }
    };

    auto tryQuery = [&](const std::vector<mfxU32>& ids,
                        mfxVideoParam& outParams,
                        ExtBufferSet& outExt,
                        mfxStatus& outStatus) -> bool {
        mfxVideoParam inParams = baseParams;
        outParams = baseParams;
        ExtBufferSet inExt = baseExt;
        outExt = baseExt;

        std::vector<mfxExtBuffer*> inPtrs;
        std::vector<mfxExtBuffer*> outPtrs;
        inPtrs.reserve(ids.size());
        outPtrs.reserve(ids.size());
        for (mfxU32 id : ids) {
            mfxExtBuffer* inPtr = inExt.GetPtr(id);
            mfxExtBuffer* outPtr = outExt.GetPtr(id);
            if (inPtr && outPtr) {
                inPtrs.push_back(inPtr);
                outPtrs.push_back(outPtr);
            }
        }

        inParams.ExtParam = inPtrs.empty() ? nullptr : inPtrs.data();
        inParams.NumExtParam = static_cast<mfxU16>(inPtrs.size());
        outParams.ExtParam = outPtrs.empty() ? nullptr : outPtrs.data();
        outParams.NumExtParam = static_cast<mfxU16>(outPtrs.size());

        outStatus = MFXVideoENCODE_Query(m_session, &inParams, &outParams);
        return outStatus >= MFX_ERR_NONE;
    };

    auto commitResult = [&](const std::vector<mfxU32>& acceptedIds,
                            const mfxVideoParam& negotiatedParams,
                            const ExtBufferSet& negotiatedExt,
                            mfxStatus sts) {
        if (sts > MFX_ERR_NONE) {
            Warn(
                "VideoEncoderVPL: MFXVideoENCODE_Query returned warning: %s (%d)\n",
                MfxStatusToString(sts),
                sts
            );
        }
        LogAdjustedEncodeParams(baseParams, negotiatedParams, baseExt, negotiatedExt, acceptedIds);

        m_encodeParams = negotiatedParams;
        m_encodeParams.AsyncDepth = (negotiatedParams.AsyncDepth == 0)
            ? baseParams.AsyncDepth
            : static_cast<mfxU16>(std::clamp<mfxU16>(negotiatedParams.AsyncDepth, 1, 4));
        m_extCodingOption = negotiatedExt.codingOption;
        m_extCodingOption2 = negotiatedExt.codingOption2;
        m_extCodingOption3 = negotiatedExt.codingOption3;
        m_extVideoSignalInfo = negotiatedExt.videoSignalInfo;
        m_extAv1BitstreamParam = negotiatedExt.av1BitstreamParam;
        m_extAv1TileParam = negotiatedExt.av1TileParam;

        m_extBuffers.clear();
        m_extBuffers.reserve(acceptedIds.size());
        for (mfxU32 id : acceptedIds) {
            if (mfxExtBuffer* ptr = getMemberPtr(id)) {
                m_extBuffers.push_back(ptr);
            }
        }
        SyncExtParamPointers();
    };

    // Attempt 1: query with all configured extension buffers.
    mfxVideoParam negotiatedParams = {};
    ExtBufferSet negotiatedExt {};
    mfxStatus sts = MFX_ERR_NONE;
    if (tryQuery(configuredIds, negotiatedParams, negotiatedExt, sts)) {
        commitResult(configuredIds, negotiatedParams, negotiatedExt, sts);
        return;
    }

    Warn(
        "VideoEncoderVPL: MFXVideoENCODE_Query rejected full extension set: %s (%d); "
        "probing optional extensions for fallback\n",
        MfxStatusToString(sts),
        sts
    );

    // Pass 1: try dropping a single optional extension (newest/most driver-sensitive first)
    // so only the unsupported extension is removed.
    const mfxU32 dropOrder[] = {
        MFX_EXTBUFF_AV1_TILE_PARAM,    MFX_EXTBUFF_CODING_OPTION3, MFX_EXTBUFF_CODING_OPTION2,
        MFX_EXTBUFF_VIDEO_SIGNAL_INFO, MFX_EXTBUFF_CODING_OPTION,
    };

    for (mfxU32 dropId : dropOrder) {
        if (!IsOptionalExtBuffer(dropId)) {
            continue;
        }
        if (std::find(configuredIds.begin(), configuredIds.end(), dropId) == configuredIds.end()) {
            continue;
        }

        std::vector<mfxU32> candidateIds;
        candidateIds.reserve(configuredIds.size() - 1);
        for (mfxU32 id : configuredIds) {
            if (id != dropId) {
                candidateIds.push_back(id);
            }
        }

        if (tryQuery(candidateIds, negotiatedParams, negotiatedExt, sts)) {
            Warn(
                "VideoEncoderVPL: Dropped unsupported optional extension %s after "
                "MFXVideoENCODE_Query failure\n",
                ExtBufferName(dropId)
            );
            commitResult(candidateIds, negotiatedParams, negotiatedExt, sts);
            return;
        }
    }

    // Pass 2: multiple optional extensions were rejected. Start from required-only
    // extensions and greedily re-add each optional extension that passes Query.
    std::vector<mfxU32> activeIds;
    for (mfxU32 id : configuredIds) {
        if (!IsOptionalExtBuffer(id)) {
            activeIds.push_back(id);
        }
    }

    mfxVideoParam bestParams = {};
    ExtBufferSet bestExt {};
    mfxStatus bestStatus = MFX_ERR_NONE;
    if (!tryQuery(activeIds, bestParams, bestExt, bestStatus)) {
        Warn(
            "VideoEncoderVPL: MFXVideoENCODE_Query failed even without optional extensions: "
            "%s (%d); continuing with required extensions only\n",
            MfxStatusToString(bestStatus),
            bestStatus
        );
        m_extBuffers.clear();
        for (mfxU32 id : activeIds) {
            if (mfxExtBuffer* ptr = getMemberPtr(id)) {
                m_extBuffers.push_back(ptr);
            }
        }
        SyncExtParamPointers();
        return;
    }

    for (mfxU32 id : configuredIds) {
        if (!IsOptionalExtBuffer(id)) {
            continue;
        }

        std::vector<mfxU32> trialIds = activeIds;
        trialIds.push_back(id);

        mfxVideoParam trialParams = {};
        ExtBufferSet trialExt {};
        mfxStatus trialStatus = MFX_ERR_NONE;
        if (tryQuery(trialIds, trialParams, trialExt, trialStatus)) {
            activeIds = std::move(trialIds);
            bestParams = trialParams;
            bestExt = trialExt;
            bestStatus = trialStatus;
        } else {
            Warn(
                "VideoEncoderVPL: Dropped unsupported optional extension %s (%s (%d))\n",
                ExtBufferName(id),
                MfxStatusToString(trialStatus),
                trialStatus
            );
        }
    }

    commitResult(activeIds, bestParams, bestExt, bestStatus);
}

void VideoEncoderVPL::EnsureBitstreamBufferCapacity() {
    mfxU32 requiredBytes = MIN_BITSTREAM_BUFFER_BYTES;
    if (m_encodeParams.mfx.BufferSizeInKB > 0) {
        const uint64_t multiplier = std::max<uint64_t>(1, m_encodeParams.mfx.BRCParamMultiplier);
        const uint64_t vbvBytes
            = static_cast<uint64_t>(m_encodeParams.mfx.BufferSizeInKB) * multiplier * 1000ULL;
        const uint64_t scaledBytes = std::min<uint64_t>(vbvBytes * 4ULL, UINT32_MAX);
        requiredBytes = std::max<mfxU32>(requiredBytes, static_cast<mfxU32>(scaledBytes));
    }

    if (m_bitstreamBuf.size() < requiredBytes) {
        m_bitstreamBuf.resize(requiredBytes);
        m_bitstream = {};
        m_bitstream.Data = m_bitstreamBuf.data();
        m_bitstream.MaxLength = static_cast<mfxU32>(m_bitstreamBuf.size());
    }
}

void VideoEncoderVPL::UpdateBitrateAndFramerate(
    uint64_t bitrateBps, uint32_t framerate, bool insertIDR
) {
    m_bitrateBps = bitrateBps;
    const uint32_t safeFramerate = std::max<uint32_t>(1, framerate);
    m_refreshRate = static_cast<int>(safeFramerate);

    const mfxU16 prevTargetKbps = m_encodeParams.mfx.TargetKbps;
    const mfxU16 prevMaxKbps = m_encodeParams.mfx.MaxKbps;
    const mfxU16 prevBufferSizeInKB = m_encodeParams.mfx.BufferSizeInKB;
    const mfxU16 prevInitialDelayInKB = m_encodeParams.mfx.InitialDelayInKB;
    const mfxU16 prevBrcMultiplier = m_encodeParams.mfx.BRCParamMultiplier;
    const mfxU32 prevFrameRateExtN = m_encodeParams.mfx.FrameInfo.FrameRateExtN;
    const mfxU32 prevFrameRateExtD = m_encodeParams.mfx.FrameInfo.FrameRateExtD;

    const uint64_t activeMultiplier = std::max<uint64_t>(1, prevBrcMultiplier);
    const uint64_t activeVbvKB = static_cast<uint64_t>(prevBufferSizeInKB) * activeMultiplier;
    const uint64_t activeVbvBytes = activeVbvKB * 1000ULL;

    const mfxU16 desiredBufferSizeInKB
        = ComputeQuantizedBufferSizeInKB(m_bitrateBps, safeFramerate, FIXED_BRC_PARAM_MULTIPLIER);
    const uint64_t desiredVbvBytes
        = static_cast<uint64_t>(desiredBufferSizeInKB) * FIXED_BRC_PARAM_MULTIPLIER * 1000ULL;

    const double vbvRatio = (activeVbvBytes > 0)
        ? static_cast<double>(desiredVbvBytes) / static_cast<double>(activeVbvBytes)
        : 1.0;

    const auto now = std::chrono::steady_clock::now();
    const bool outsideBand
        = (vbvRatio < VBV_REBAND_LOW_RATIO) || (vbvRatio > VBV_REBAND_HIGH_RATIO);
    const bool cooldownElapsed
        = !m_hasVbvRebandTime || (now - m_lastVbvRebandTime) >= VBV_REBAND_COOLDOWN;
    const bool severeUpwardStarvation = (vbvRatio >= VBV_REBAND_URGENT_HIGH_RATIO);
    const bool shouldRebandVbv
        = outsideBand && (cooldownElapsed || severeUpwardStarvation || insertIDR);

    ConfigureBitrateAndVbv(m_bitrateBps, safeFramerate, shouldRebandVbv);

    if (m_encodeParams.mfx.TargetKbps == prevTargetKbps && m_encodeParams.mfx.MaxKbps == prevMaxKbps
        && m_encodeParams.mfx.BufferSizeInKB == prevBufferSizeInKB
        && m_encodeParams.mfx.InitialDelayInKB == prevInitialDelayInKB
        && m_encodeParams.mfx.BRCParamMultiplier == prevBrcMultiplier
        && m_encodeParams.mfx.FrameInfo.FrameRateExtN == prevFrameRateExtN
        && m_encodeParams.mfx.FrameInfo.FrameRateExtD == prevFrameRateExtD) {
        return;
    }

    m_extEncoderResetOption = {};
    m_extEncoderResetOption.Header.BufferId = MFX_EXTBUFF_ENCODER_RESET_OPTION;
    m_extEncoderResetOption.Header.BufferSz = sizeof(mfxExtEncoderResetOption);
    m_extEncoderResetOption.StartNewSequence
        = shouldRebandVbv ? MFX_CODINGOPTION_ON : MFX_CODINGOPTION_OFF;

    std::vector<mfxExtBuffer*> resetExtBuffers = m_extBuffers;
    resetExtBuffers.push_back(&m_extEncoderResetOption.Header);

    m_encodeParams.ExtParam = resetExtBuffers.data();
    m_encodeParams.NumExtParam = static_cast<mfxU16>(resetExtBuffers.size());

    mfxStatus sts = MFXVideoENCODE_Reset(m_session, &m_encodeParams);

    // Restore persistent extension buffer list without the reset-only buffer.
    SyncExtParamPointers();

    if (sts >= MFX_ERR_NONE) {
        if (sts > MFX_ERR_NONE) {
            Debug(
                "VideoEncoderVPL: MFXVideoENCODE_Reset warning: %s (%d)\n",
                MfxStatusToString(sts),
                sts
            );
        }
        if (shouldRebandVbv) {
            SyncEncodeParams();
            EnsureBitstreamBufferCapacity();
            m_lastVbvRebandTime = now;
            m_hasVbvRebandTime = true;
            const uint64_t newVbvKB = static_cast<uint64_t>(m_encodeParams.mfx.BufferSizeInKB)
                * std::max<uint64_t>(1, m_encodeParams.mfx.BRCParamMultiplier);
            Info(
                "VideoEncoderVPL: VBV re-banded via StartNewSequence (%llu KB -> %llu KB, "
                "ratio=%.2fx, bitrate=%llu kbps, fps=%u)\n",
                static_cast<unsigned long long>(activeVbvKB),
                static_cast<unsigned long long>(newVbvKB),
                vbvRatio,
                static_cast<unsigned long long>(m_bitrateBps / 1000ULL),
                safeFramerate
            );
        } else if (sts > MFX_ERR_NONE) {
            SyncEncodeParams();
        }
        return;
    }

    Warn(
        "VideoEncoderVPL: MFXVideoENCODE_Reset returned %s (%d); reinitializing encoder\n",
        MfxStatusToString(sts),
        sts
    );
    MFXVideoENCODE_Close(m_session);
    m_encoderInitialized = false;
    m_pendingTimestamps.clear();

    // Recalculate VBV on full Close+Init fallback so large bitrate swings stay properly bounded.
    ConfigureBitrateAndVbv(m_bitrateBps, safeFramerate, true);
    SyncExtParamPointers();
    sts = MFXVideoENCODE_Init(m_session, &m_encodeParams);
    if (sts < MFX_ERR_NONE) {
        Error(
            "VideoEncoderVPL: MFXVideoENCODE_Init failed after reset: %s (%d)\n",
            MfxStatusToString(sts),
            sts
        );
        return;
    }
    if (sts > MFX_ERR_NONE) {
        Warn(
            "VideoEncoderVPL: MFXVideoENCODE_Init after reset returned warning: %s (%d)\n",
            MfxStatusToString(sts),
            sts
        );
    }
    m_encoderInitialized = true;
    SyncEncodeParams();
    EnsureBitstreamBufferCapacity();
    m_forceNextIdr = true;
    m_lastVbvRebandTime = now;
    m_hasVbvRebandTime = true;

    const uint64_t newVbvKB = static_cast<uint64_t>(m_encodeParams.mfx.BufferSizeInKB)
        * std::max<uint64_t>(1, m_encodeParams.mfx.BRCParamMultiplier);
    if (shouldRebandVbv || newVbvKB != activeVbvKB) {
        Info(
            "VideoEncoderVPL: VBV re-banded via Close+Init (%llu KB -> %llu KB, ratio=%.2fx, "
            "bitrate=%llu kbps, fps=%u)\n",
            static_cast<unsigned long long>(activeVbvKB),
            static_cast<unsigned long long>(newVbvKB),
            vbvRatio,
            static_cast<unsigned long long>(m_bitrateBps / 1000ULL),
            safeFramerate
        );
    }
}

ID3D11Texture2D* VideoEncoderVPL::PrepareYuvTexture(ID3D11Texture2D* pTexture) {
    D3D11_TEXTURE2D_DESC desc = {};
    pTexture->GetDesc(&desc);
    if (desc.Format == DXGI_FORMAT_NV12 || desc.Format == DXGI_FORMAT_P010) {
        // FrameRender already outputs NV12 or P010 via RenderPipelineYUV.
        return pTexture;
    }

    if (!m_videoProcessor) {
        try {
            InitVideoProcessor();
        } catch (Exception& e) {
            Error("VideoEncoderVPL: fallback InitVideoProcessor failed: %s\n", e.what());
            return nullptr;
        }
    }

    ID3D11DeviceContext* context = m_d3dRender->GetContext();
    context->CopyResource(m_rgbaStagingTexture.Get(), pTexture);

    D3D11_VIDEO_PROCESSOR_STREAM stream = {};
    stream.Enable = TRUE;
    stream.pInputSurface = m_vpInputView.Get();

    HRESULT hr = m_videoContext->VideoProcessorBlt(
        m_videoProcessor.Get(), m_vpOutputView.Get(), 0, 1, &stream
    );
    if (FAILED(hr)) {
        Error("VideoEncoderVPL: VideoProcessorBlt failed (hr=0x%08X)\n", hr);
        return nullptr;
    }

    return m_yuvConvertTexture.Get();
}

void VideoEncoderVPL::CopyToEncoderSurface(
    ID3D11Texture2D* srcYuvTex, mfxFrameSurface1* dstSurface
) {
    mfxHDL nativeHandle = nullptr;
    mfxResourceType resourceType = MFX_RESOURCE_SYSTEM_SURFACE;
    mfxStatus sts
        = dstSurface->FrameInterface->GetNativeHandle(dstSurface, &nativeHandle, &resourceType);
    if (sts != MFX_ERR_NONE || resourceType != MFX_RESOURCE_DX11_TEXTURE || !nativeHandle) {
        throw MakeException(
            "GetNativeHandle failed (sts=%s (%d), resourceType=%d)",
            MfxStatusToString(sts),
            sts,
            static_cast<int>(resourceType)
        );
    }

    auto* dstTex = static_cast<ID3D11Texture2D*>(nativeHandle);
    D3D11_TEXTURE2D_DESC srcDesc = {};
    D3D11_TEXTURE2D_DESC dstDesc = {};
    srcYuvTex->GetDesc(&srcDesc);
    dstTex->GetDesc(&dstDesc);

    ID3D11DeviceContext* context = m_d3dRender->GetContext();
    if (srcDesc.Width == dstDesc.Width && srcDesc.Height == dstDesc.Height
        && srcDesc.Format == dstDesc.Format && srcDesc.ArraySize == 1 && dstDesc.ArraySize == 1
        && srcDesc.MipLevels == dstDesc.MipLevels) {
        context->CopyResource(dstTex, srcYuvTex);
    } else {
        const UINT arraySlice = ResolveDstArraySlice(dstDesc.ArraySize);
        const UINT dstSubresource
            = D3D11CalcSubresource(0, arraySlice, std::max<UINT>(1, dstDesc.MipLevels));
        const UINT copyWidth = std::min(srcDesc.Width, dstDesc.Width) & ~1U;
        const UINT copyHeight = std::min(srcDesc.Height, dstDesc.Height) & ~1U;
        if (copyWidth == 0 || copyHeight == 0) {
            throw MakeException(
                "Invalid YUV surface copy dimensions (src=%ux%u, dst=%ux%u)",
                srcDesc.Width,
                srcDesc.Height,
                dstDesc.Width,
                dstDesc.Height
            );
        }

        D3D11_BOX srcBox = {};
        srcBox.left = 0;
        srcBox.top = 0;
        srcBox.front = 0;
        srcBox.right = copyWidth;
        srcBox.bottom = copyHeight;
        srcBox.back = 1;
        context->CopySubresourceRegion(dstTex, dstSubresource, 0, 0, 0, srcYuvTex, 0, &srcBox);

        // Replicate the last 2 valid columns/rows into any Align16 padding border
        // (2-pixel aligned boxes are required for 4:2:0 NV12/P010 subresources).
        if (copyWidth >= 2 && copyHeight >= 2) {
            if (dstDesc.Width > copyWidth) {
                D3D11_BOX padColBox = {};
                padColBox.left = copyWidth - 2;
                padColBox.top = 0;
                padColBox.front = 0;
                padColBox.right = copyWidth;
                padColBox.bottom = copyHeight;
                padColBox.back = 1;
                for (UINT x = copyWidth; x + 2 <= dstDesc.Width; x += 2) {
                    context->CopySubresourceRegion(
                        dstTex, dstSubresource, x, 0, 0, srcYuvTex, 0, &padColBox
                    );
                }
            }

            if (dstDesc.Height > copyHeight) {
                D3D11_BOX padRowBox = {};
                padRowBox.left = 0;
                padRowBox.top = copyHeight - 2;
                padRowBox.front = 0;
                padRowBox.right = copyWidth;
                padRowBox.bottom = copyHeight;
                padRowBox.back = 1;
                for (UINT y = copyHeight; y + 2 <= dstDesc.Height; y += 2) {
                    context->CopySubresourceRegion(
                        dstTex, dstSubresource, 0, y, 0, srcYuvTex, 0, &padRowBox
                    );
                }

                if (dstDesc.Width > copyWidth) {
                    D3D11_BOX padCornerBox = {};
                    padCornerBox.left = copyWidth - 2;
                    padCornerBox.top = copyHeight - 2;
                    padCornerBox.front = 0;
                    padCornerBox.right = copyWidth;
                    padCornerBox.bottom = copyHeight;
                    padCornerBox.back = 1;
                    for (UINT y = copyHeight; y + 2 <= dstDesc.Height; y += 2) {
                        for (UINT x = copyWidth; x + 2 <= dstDesc.Width; x += 2) {
                            context->CopySubresourceRegion(
                                dstTex, dstSubresource, x, y, 0, srcYuvTex, 0, &padCornerBox
                            );
                        }
                    }
                }
            }
        }
    }

    context->Flush();
}

void VideoEncoderVPL::Transmit(
    ID3D11Texture2D* pTexture, uint64_t presentationTime, uint64_t targetTimestampNs, bool insertIDR
) {
    if (!m_encoderInitialized || !m_session || !pTexture) {
        return;
    }

    auto params = GetDynamicEncoderParams();
    if (params.updated) {
        uint32_t framerate
            = std::max<uint32_t>(1, static_cast<uint32_t>(std::lround(params.framerate)));
        UpdateBitrateAndFramerate(params.bitrate_bps, framerate, insertIDR);
        if (!m_encoderInitialized) {
            return;
        }
    }

    ID3D11Texture2D* yuvTex = PrepareYuvTexture(pTexture);
    if (!yuvTex) {
        return;
    }

    mfxFrameSurface1* encSurface = nullptr;
    mfxStatus sts = MFXMemory_GetSurfaceForEncode(m_session, &encSurface);
    if (sts != MFX_ERR_NONE || !encSurface) {
        Error(
            "VideoEncoderVPL: MFXMemory_GetSurfaceForEncode failed: %s (%d)\n",
            MfxStatusToString(sts),
            sts
        );
        return;
    }
    SurfaceReleaser releaser { encSurface };

    try {
        CopyToEncoderSurface(yuvTex, encSurface);
    } catch (Exception& e) {
        Error("VideoEncoderVPL: %s\n", e.what());
        return;
    }

    encSurface->Data.TimeStamp = presentationTime;

    if (m_pendingTimestamps.size() >= MAX_PENDING_TIMESTAMPS) {
        m_pendingTimestamps.pop_front();
    }
    m_pendingTimestamps.emplace_back(presentationTime, targetTimestampNs);

    bool forceIdr = insertIDR || m_forceNextIdr;
    m_forceNextIdr = false;

    mfxEncodeCtrl encodeCtrl = {};
    if (forceIdr) {
        Debug("VideoEncoderVPL: Inserting IDR frame.\n");
        encodeCtrl.FrameType = MFX_FRAMETYPE_I | MFX_FRAMETYPE_IDR | MFX_FRAMETYPE_REF;
    }

    m_bitstream.DataOffset = 0;
    m_bitstream.DataLength = 0;

    mfxSyncPoint syncp = nullptr;
    {
        ScopedTimerPeriod timerPeriod(m_timerResolution);
        for (int attempt = 0; attempt < MAX_DEVICE_BUSY_RETRIES; ++attempt) {
            sts = MFXVideoENCODE_EncodeFrameAsync(
                m_session, forceIdr ? &encodeCtrl : nullptr, encSurface, &m_bitstream, &syncp
            );
            if (sts == MFX_WRN_DEVICE_BUSY) {
                if (attempt < DEVICE_BUSY_YIELD_RETRIES) {
                    SwitchToThread();
                } else {
                    timerPeriod.Activate();
                    Sleep(1);
                }
                continue;
            }
            if (sts == MFX_ERR_NOT_ENOUGH_BUFFER) {
                size_t newSize = m_bitstreamBuf.size() * 2;
                Warn(
                    "VideoEncoderVPL: Bitstream buffer too small, resizing to %zu bytes\n", newSize
                );
                m_bitstreamBuf.resize(newSize);
                m_bitstream.Data = m_bitstreamBuf.data();
                m_bitstream.MaxLength = static_cast<mfxU32>(m_bitstreamBuf.size());
                m_bitstream.DataOffset = 0;
                m_bitstream.DataLength = 0;
                continue;
            }
            break;
        }
    }

    if (sts == MFX_ERR_MORE_DATA) {
        return;
    }
    if (sts == MFX_WRN_DEVICE_BUSY) {
        Warn(
            "VideoEncoderVPL: MFXVideoENCODE_EncodeFrameAsync remained busy after %d retries\n",
            MAX_DEVICE_BUSY_RETRIES
        );
        if (!m_pendingTimestamps.empty()) {
            m_pendingTimestamps.pop_back();
        }
        return;
    }
    if (sts < MFX_ERR_NONE) {
        Error(
            "VideoEncoderVPL: MFXVideoENCODE_EncodeFrameAsync failed: %s (%d)\n",
            MfxStatusToString(sts),
            sts
        );
        if (!m_pendingTimestamps.empty()) {
            m_pendingTimestamps.pop_back();
        }
        return;
    }
    if (!syncp) {
        if (!m_pendingTimestamps.empty()) {
            m_pendingTimestamps.pop_back();
        }
        return;
    }

    const auto syncStart = std::chrono::steady_clock::now();
    int syncAttempts = 0;
    do {
        sts = MFXVideoCORE_SyncOperation(m_session, syncp, SYNC_TIMEOUT_MS);
        ++syncAttempts;
    } while (sts == MFX_WRN_IN_EXECUTION && syncAttempts < MAX_SYNC_RETRIES
             && (std::chrono::steady_clock::now() - syncStart) < MAX_SYNC_ELAPSED);

    if (sts == MFX_WRN_IN_EXECUTION) {
        auto elapsedMs = std::chrono::duration_cast<std::chrono::milliseconds>(
                             std::chrono::steady_clock::now() - syncStart
        )
                             .count();
        Error(
            "VideoEncoderVPL: MFXVideoCORE_SyncOperation timed out after %d attempts (%lld ms)\n",
            syncAttempts,
            static_cast<long long>(elapsedMs)
        );
        return;
    }
    if (sts < MFX_ERR_NONE) {
        Error(
            "VideoEncoderVPL: MFXVideoCORE_SyncOperation failed: %s (%d)\n",
            MfxStatusToString(sts),
            sts
        );
        return;
    }

    if (m_bitstream.DataLength == 0) {
        return;
    }

    uint64_t outputTimestampNs = targetTimestampNs;
    if (m_bitstream.TimeStamp != static_cast<mfxU64>(MFX_TIMESTAMP_UNKNOWN)) {
        auto it = std::find_if(
            m_pendingTimestamps.begin(),
            m_pendingTimestamps.end(),
            [ts = m_bitstream.TimeStamp](const auto& entry) { return entry.first == ts; }
        );
        if (it != m_pendingTimestamps.end()) {
            outputTimestampNs = it->second;
            m_pendingTimestamps.erase(it);
        }
    }

    uint8_t* data = m_bitstream.Data + m_bitstream.DataOffset;
    int len = static_cast<int>(m_bitstream.DataLength);
    bool isIdr = forceIdr || ((m_bitstream.FrameType & MFX_FRAMETYPE_IDR) != 0)
        || (m_codec == ALVR_CODEC_AV1 && ((m_bitstream.FrameType & MFX_FRAMETYPE_I) != 0));

    ParseFrameNals(m_codec, data, len, outputTimestampNs, isIdr);
}

void VideoEncoderVPL::Shutdown() {
    if (m_session) {
        if (m_encoderInitialized) {
            MFXVideoENCODE_Close(m_session);
            m_encoderInitialized = false;
        }
        MFXClose(m_session);
        m_session = nullptr;
    }
    if (m_loader) {
        MFXUnload(m_loader);
        m_loader = nullptr;
    }

    m_vpOutputView.Reset();
    m_yuvConvertTexture.Reset();
    m_vpInputView.Reset();
    m_rgbaStagingTexture.Reset();
    m_videoProcessor.Reset();
    m_videoProcessorEnumerator.Reset();
    m_videoContext.Reset();
    m_videoDevice.Reset();

    m_bitstreamBuf.clear();
    m_bitstream = {};
    m_pendingTimestamps.clear();
    m_lastVbvRebandTime = {};
    m_hasVbvRebandTime = false;
    m_extBuffers.clear();
    SyncExtParamPointers();
}

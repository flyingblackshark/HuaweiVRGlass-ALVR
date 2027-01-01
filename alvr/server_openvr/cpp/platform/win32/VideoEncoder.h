#pragma once

#include "NvEncoderD3D11.h"
#include "shared/d3drender.h"
#include <cstdint>
#include <functional>
#include <memory>

// ITU-T H.273 / ISO/IEC 23091-4 VUI color signaling values shared across encoders
// (matches H.264/HEVC VUI, AV1 color_config, NVENC VUI, and Intel oneVPL mfxExtVideoSignalInfo).
struct VideoColorSignalInfo {
    uint16_t videoFormat; // 5 = Unspecified
    uint16_t videoFullRange; // 0 = Limited (studio), 1 = Full
    uint16_t colourDescriptionPresent; // 1 = Present
    uint16_t colourPrimaries; // 1 = BT.709 (SDR), 9 = BT.2020 (HDR)
    uint16_t transferCharacteristics; // 13 = sRGB / IEC 61966-2-1
    uint16_t matrixCoefficients; // 1 = BT.709 (SDR), 9 = BT.2020 NCL (HDR)
};

class VideoEncoder {
public:
    virtual ~VideoEncoder() = default;

    virtual void Initialize() = 0;
    virtual void Shutdown() = 0;

    virtual bool RequiresYuvInput() const { return false; }

    using DirectYuvRenderCallback
        = std::function<ID3D11Texture2D*(ID3D11Texture2D* preferredYuvTarget, bool clearCache)>;

    virtual bool SupportsDirectYuvOutput() const { return false; }

    virtual void Transmit(
        ID3D11Texture2D* pTexture,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    ) = 0;

    virtual void TransmitDirect(
        const DirectYuvRenderCallback& renderCallback,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    ) {
        ID3D11Texture2D* pTexture = renderCallback(nullptr, false);
        if (pTexture) {
            Transmit(pTexture, presentationTime, targetTimestampNs, insertIDR);
        }
    }

    static VideoColorSignalInfo GetColorSignalInfo(bool enableHdr, bool useFullRange);
};

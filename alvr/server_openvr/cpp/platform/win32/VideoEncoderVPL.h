#pragma once

#include "VideoEncoder.h"
#include <cstdint>
#include <d3d11.h>
#include <d3d11_1.h>
#include <deque>
#include <dxgi.h>
#include <memory>
#include <utility>
#include <vector>
#include <vpl/mfx.h>
#include <wrl/client.h>

// Video encoder for Intel GPUs using the oneVPL 2.x C API and D3D11.
class VideoEncoderVPL : public VideoEncoder {
public:
    VideoEncoderVPL(std::shared_ptr<CD3DRender> d3dRender, int width, int height);
    ~VideoEncoderVPL();

    void Initialize() override;
    void Shutdown() override;
    bool RequiresYuvInput() const override { return true; }
    bool SupportsDirectYuvOutput() const override { return true; }

    void Transmit(
        ID3D11Texture2D* pTexture,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    ) override;

    void TransmitDirect(
        const DirectYuvRenderCallback& renderCallback,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    ) override;

private:
    void CreateSession(const DXGI_ADAPTER_DESC& adapterDesc, int32_t adapterIndex);
    void InitVideoProcessor();
    void FillEncodeParams(uint64_t bitrateBps, uint32_t framerate);
    void QueryAndNegotiateEncodeParams();
    void SyncExtParamPointers();
    void ConfigureBitrateAndVbv(uint64_t bitrateBps, uint32_t framerate, bool configureVbv);
    void SyncEncodeParams();
    void UpdateBitrateAndFramerate(uint64_t bitrateBps, uint32_t framerate);
    ID3D11Texture2D* PrepareYuvTexture(ID3D11Texture2D* pTexture);
    void CopyToEncoderSurface(ID3D11Texture2D* srcYuvTex, mfxFrameSurface1* dstSurface);
    void EncodeAcquiredSurface(
        mfxFrameSurface1* encSurface,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    );

    std::shared_ptr<CD3DRender> m_d3dRender;

    int m_codec;
    int m_refreshRate;
    int m_renderWidth;
    int m_renderHeight;
    uint64_t m_bitrateBps;
    bool m_use10bit;
    bool m_enableHdr;
    bool m_useFullRange;
    mfxU32 m_mfxCodecId;
    bool m_forceNextIdr;
    bool m_clearExternalViewCache;
    UINT m_timerResolution;

    mfxLoader m_loader;
    mfxSession m_session;
    bool m_encoderInitialized;

    mfxVideoParam m_encodeParams;
    mfxExtCodingOption m_extCodingOption;
    mfxExtCodingOption2 m_extCodingOption2;
    mfxExtCodingOption3 m_extCodingOption3;
    mfxExtVideoSignalInfo m_extVideoSignalInfo;
    mfxExtAV1BitstreamParam m_extAv1BitstreamParam;
    mfxExtAV1TileParam m_extAv1TileParam;
    mfxExtEncoderResetOption m_extEncoderResetOption;
    std::vector<mfxExtBuffer*> m_extBuffers;

    std::vector<mfxU8> m_bitstreamBuf;
    mfxBitstream m_bitstream;
    std::deque<std::pair<mfxU64, uint64_t>> m_pendingTimestamps;

    // Fallback D3D11 Video Processor for GPU SDR RGBA -> NV12 / P010 conversion
    Microsoft::WRL::ComPtr<ID3D11VideoDevice> m_videoDevice;
    Microsoft::WRL::ComPtr<ID3D11VideoContext> m_videoContext;
    Microsoft::WRL::ComPtr<ID3D11VideoProcessorEnumerator> m_videoProcessorEnumerator;
    Microsoft::WRL::ComPtr<ID3D11VideoProcessor> m_videoProcessor;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_rgbaStagingTexture;
    Microsoft::WRL::ComPtr<ID3D11VideoProcessorInputView> m_vpInputView;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_yuvConvertTexture;
    Microsoft::WRL::ComPtr<ID3D11VideoProcessorOutputView> m_vpOutputView;
};

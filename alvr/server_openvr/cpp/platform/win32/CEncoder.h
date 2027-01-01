#pragma once
#include "shared/d3drender.h"

#include "shared/threadtools.h"

#include "FrameRender.h"
#include "VideoEncoder.h"
#include "VideoEncoderAMF.h"
#include "VideoEncoderNVENC.h"
#include "VideoEncoderVPL.h"
#include "alvr_server/Utils.h"
#include <condition_variable>
#include <d3d11.h>
#include <d3d11_1.h>
#include <map>
#include <mutex>
#include <wincodec.h>
#include <wincodecsdk.h>
#include <wrl.h>
#ifdef ALVR_GPL
#include "VideoEncoderSW.h"
#endif
#include "alvr_server/IDRScheduler.h"

using Microsoft::WRL::ComPtr;

//----------------------------------------------------------------------------
// Blocks on reading backbuffer from gpu, so WaitForPresent can return
// as soon as we know rendering made it this frame.  This step of the pipeline
// should run about 3ms per frame.
//----------------------------------------------------------------------------
class CEncoder : public CThread {
public:
    CEncoder();
    ~CEncoder();

    void Initialize(std::shared_ptr<CD3DRender> d3dRender);

    bool IsInitialized() const { return static_cast<bool>(m_videoEncoder); }

    void SetViewParams(
        vr::HmdRect2_t projLeft,
        vr::HmdMatrix34_t eyeToHeadLeft,
        vr::HmdRect2_t projRight,
        vr::HmdMatrix34_t eyeToHeadRight
    );

    bool CopyToStaging(
        ID3D11Texture2D* pTexture[][2],
        ID3D11ShaderResourceView* pSrvs[][2],
        vr::VRTextureBounds_t bounds[][2],
        vr::HmdMatrix34_t poses[],
        int layerCount,
        bool recentering,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        const std::string& message,
        const std::string& debugText
    );

    virtual void Run();

    virtual void Stop();

    void NewFrameReady();

    void WaitForEncode();

    void OnStreamStart();

    void InsertIDR();

    void CaptureFrame();

private:
    struct StagingSlot {
        uint64_t presentationTime = 0;
        uint64_t targetTimestampNs = 0;
        bool valid = false;
    };

    std::mutex m_ringMutex;
    std::condition_variable m_ringCv;
    StagingSlot m_slots[FrameRender::RING_SIZE];
    int m_encodingSlot = -1;
    int m_latestReadySlot = -1;
    int m_pendingSlot = -1;
    int m_lastWrittenSlot = static_cast<int>(FrameRender::RING_SIZE) - 1;
    bool m_bExiting = false;

    std::shared_ptr<VideoEncoder> m_videoEncoder;
    std::shared_ptr<FrameRender> m_FrameRender;

    IDRScheduler m_scheduler;
};

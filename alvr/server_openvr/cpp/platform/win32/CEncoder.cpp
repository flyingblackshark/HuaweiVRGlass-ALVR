#include "CEncoder.h"
#include "ALVR-common/packet_types.h"
#include "alvr_server/Logger.h"
#include "alvr_server/Settings.h"
#include "alvr_server/bindings.h"

namespace {
std::string GetAdapterNameUtf8(const std::shared_ptr<CD3DRender>& d3dRender) {
    if (!d3dRender) {
        return "Unknown";
    }
    int32_t adapterIndex = 0;
    std::wstring adapterNameW;
    if (!d3dRender->GetAdapterInfo(&adapterIndex, adapterNameW) || adapterNameW.empty()) {
        return "Unknown";
    }
    int sizeNeeded = WideCharToMultiByte(
        CP_UTF8, 0, adapterNameW.c_str(), (int)adapterNameW.size(), nullptr, 0, nullptr, nullptr
    );
    if (sizeNeeded <= 0) {
        return "Unknown";
    }
    std::string adapterName(sizeNeeded, '\0');
    WideCharToMultiByte(
        CP_UTF8,
        0,
        adapterNameW.c_str(),
        (int)adapterNameW.size(),
        &adapterName[0],
        sizeNeeded,
        nullptr,
        nullptr
    );
    return adapterName;
}

void ReportActiveEncoder(
    const std::shared_ptr<CD3DRender>& d3dRender,
    const char* encoderBackend,
    int codec,
    bool isSoftwareFallback
) {
    auto gpuAdapter = GetAdapterNameUtf8(d3dRender);
    ReportEncoderInfo(gpuAdapter.c_str(), encoderBackend, codec, isSoftwareFallback);
}

int EffectiveSoftwareCodec() {
    int configuredCodec = Settings_Instance()->m_codec;
    return configuredCodec == ALVR_CODEC_AV1 ? ALVR_CODEC_HEVC : configuredCodec;
}
} // namespace

CEncoder::CEncoder()
    : m_bExiting(false) { }

CEncoder::~CEncoder() {
    m_FrameRender.reset();
    if (m_videoEncoder) {
        m_videoEncoder->Shutdown();
        m_videoEncoder.reset();
    }
}

void CEncoder::Initialize(std::shared_ptr<CD3DRender> d3dRender) {
    m_FrameRender = std::make_shared<FrameRender>(d3dRender);
    m_FrameRender->Startup();
    uint32_t encoderWidth, encoderHeight;
    m_FrameRender->GetEncodingResolution(&encoderWidth, &encoderHeight);

    bool initialized = false;
    const char* selectedBackend = "Unknown";
    int selectedCodec = Settings_Instance()->m_codec;
    bool selectedSwFallback = false;

    Exception vplException;
    Exception vceException;
    Exception nvencException;
#ifdef ALVR_GPL
    Exception swException;

    if (Settings_Instance()->m_forceSwEncoding) {
        try {
            Debug("Try to use VideoEncoderSW.\n");
            m_videoEncoder
                = std::make_shared<VideoEncoderSW>(d3dRender, encoderWidth, encoderHeight);
            m_videoEncoder->Initialize();
            initialized = true;
            selectedBackend = "Software (FFmpeg)";
            selectedCodec = EffectiveSoftwareCodec();
            selectedSwFallback = true;
        } catch (Exception e) {
            swException = e;
            m_videoEncoder.reset();
        }
    }
#endif

    GpuVendor vendor = GpuVendor::Unknown;
    CD3DRender::AdapterInfo adapterInfo;
    if (!initialized && d3dRender && d3dRender->GetAdapterInfo(adapterInfo)) {
        vendor = ClassifyGpuVendor(adapterInfo.vendorId);
        Info(
            "CEncoder: Dispatching encoder for %ls (Vendor: %s 0x%04X, DeviceId: 0x%04X)\n",
            adapterInfo.description.c_str(),
            GpuVendorName(vendor),
            adapterInfo.vendorId,
            adapterInfo.deviceId
        );
    }

    if (!initialized) {
        for (Win32EncoderBackend backend : GetEncoderProbeOrder(vendor)) {
            if (initialized) {
                break;
            }
            switch (backend) {
            case Win32EncoderBackend::AMF:
                try {
                    Debug("Try to use VideoEncoderAMF.\n");
                    m_videoEncoder
                        = std::make_shared<VideoEncoderAMF>(d3dRender, encoderWidth, encoderHeight);
                    m_videoEncoder->Initialize();
                    initialized = true;
                    selectedBackend = "AMD AMF";
                    selectedCodec = Settings_Instance()->m_codec;
                    selectedSwFallback = false;
                } catch (Exception e) {
                    vceException = e;
                    m_videoEncoder.reset();
                }
                break;
            case Win32EncoderBackend::NVENC:
                try {
                    Debug("Try to use VideoEncoderNVENC.\n");
                    m_videoEncoder = std::make_shared<VideoEncoderNVENC>(
                        d3dRender, encoderWidth, encoderHeight
                    );
                    m_videoEncoder->Initialize();
                    initialized = true;
                    selectedBackend = "NVIDIA NVENC";
                    selectedCodec = Settings_Instance()->m_codec;
                    selectedSwFallback = false;
                } catch (Exception e) {
                    nvencException = e;
                    m_videoEncoder.reset();
                }
                break;
            case Win32EncoderBackend::Intel:
                try {
                    Debug("Try to use VideoEncoderVPL.\n");
                    m_videoEncoder
                        = std::make_shared<VideoEncoderVPL>(d3dRender, encoderWidth, encoderHeight);
                    m_videoEncoder->Initialize();
                    initialized = true;
                    selectedBackend = "Intel oneVPL";
                    selectedCodec = Settings_Instance()->m_codec;
                    selectedSwFallback = false;
                } catch (Exception e) {
                    vplException = e;
                    m_videoEncoder.reset();
                }
                break;
            }
        }
    }

#ifdef ALVR_GPL
    if (!initialized) {
        try {
            Debug("Try to use VideoEncoderSW.\n");
            m_videoEncoder
                = std::make_shared<VideoEncoderSW>(d3dRender, encoderWidth, encoderHeight);
            m_videoEncoder->Initialize();
            initialized = true;
            selectedBackend = "Software (FFmpeg)";
            selectedCodec = EffectiveSoftwareCodec();
            selectedSwFallback = true;
        } catch (Exception e) {
            swException = e;
            m_videoEncoder.reset();
        }
    }
    if (!initialized) {
        throw MakeException(
            "All VideoEncoder are not available. VCE: %s, NVENC: %s, VPL: %s, SW: %s",
            vceException.what(),
            nvencException.what(),
            vplException.what(),
            swException.what()
        );
    }
#else
    if (!initialized) {
        throw MakeException(
            "All VideoEncoder are not available. VCE: %s, NVENC: %s, VPL: %s",
            vceException.what(),
            nvencException.what(),
            vplException.what()
        );
    }
#endif

    if (Settings_Instance()->m_enableHdr || m_videoEncoder->RequiresYuvInput()) {
        if (!m_FrameRender->EnableYuvOutput()) {
            m_videoEncoder->Shutdown();
            m_videoEncoder.reset();
            throw MakeException("Failed to initialize YUV output pipeline.");
        }
    }

    ReportActiveEncoder(d3dRender, selectedBackend, selectedCodec, selectedSwFallback);
}

void CEncoder::SetViewParams(
    vr::HmdRect2_t projLeft,
    vr::HmdMatrix34_t eyeToHeadLeft,
    vr::HmdRect2_t projRight,
    vr::HmdMatrix34_t eyeToHeadRight
) {
    m_FrameRender->SetViewParams(projLeft, eyeToHeadLeft, projRight, eyeToHeadRight);
}

bool CEncoder::CopyToStaging(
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
) {
    if (!m_FrameRender) {
        return false;
    }
    if (!m_FrameRender->Startup()) {
        return false;
    }

    int writeSlot = 0;
    {
        std::lock_guard<std::mutex> lock(m_ringMutex);
        if (m_encodingSlot >= 0) {
            writeSlot = 1 - m_encodingSlot;
        } else {
            writeSlot = 1 - m_lastWrittenSlot;
        }
        // If overwriting an unread idle slot under backpressure, clear m_latestReadySlot so the
        // encoder thread cannot claim this slot while ComposeFrame is writing into it.
        if (m_latestReadySlot == writeSlot) {
            m_latestReadySlot = -1;
        }
    }

    bool composed = m_FrameRender->ComposeFrame(
        static_cast<uint32_t>(writeSlot),
        pTexture,
        pSrvs,
        bounds,
        poses,
        layerCount,
        recentering,
        message,
        debugText
    );

    {
        std::lock_guard<std::mutex> lock(m_ringMutex);
        if (composed) {
            m_slots[writeSlot].presentationTime = presentationTime;
            m_slots[writeSlot].targetTimestampNs = targetTimestampNs;
            m_slots[writeSlot].valid = true;
            m_pendingSlot = writeSlot;
            m_lastWrittenSlot = writeSlot;
        } else {
            m_pendingSlot = -1;
        }
    }

    return composed;
}

void CEncoder::Run() {
    Debug("CEncoder: Start thread. Id=%d\n", GetCurrentThreadId());
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_MOST_URGENT);

    while (true) {
        int slot = -1;
        uint64_t presentationTime = 0;
        uint64_t targetTimestampNs = 0;
        {
            std::unique_lock<std::mutex> lock(m_ringMutex);
            m_ringCv.wait(lock, [this]() { return m_bExiting || m_latestReadySlot >= 0; });
            if (m_bExiting) {
                break;
            }
            slot = m_latestReadySlot;
            m_latestReadySlot = -1;
            m_encodingSlot = slot;
            presentationTime = m_slots[slot].presentationTime;
            targetTimestampNs = m_slots[slot].targetTimestampNs;
        }

        if (m_videoEncoder && m_FrameRender) {
            const bool insertIDR = m_scheduler.CheckIDRInsertion();
            if (m_videoEncoder->SupportsDirectYuvOutput()) {
                m_videoEncoder->TransmitDirect(
                    [this, slot, targetTimestampNs](
                        ID3D11Texture2D* preferredYuvTarget, bool clearCache
                    ) -> ID3D11Texture2D* {
                        return m_FrameRender->PostProcessFrame(
                            static_cast<uint32_t>(slot),
                            targetTimestampNs,
                            preferredYuvTarget,
                            clearCache
                        );
                    },
                    presentationTime,
                    targetTimestampNs,
                    insertIDR
                );
            } else {
                ID3D11Texture2D* outTex = m_FrameRender->PostProcessFrame(
                    static_cast<uint32_t>(slot), targetTimestampNs, nullptr, false
                );
                if (outTex) {
                    m_videoEncoder->Transmit(
                        outTex, presentationTime, targetTimestampNs, insertIDR
                    );
                }
            }
        }

        {
            std::lock_guard<std::mutex> lock(m_ringMutex);
            m_encodingSlot = -1;
        }
        m_ringCv.notify_all();
    }
}

void CEncoder::Stop() {
    {
        std::lock_guard<std::mutex> lock(m_ringMutex);
        m_bExiting = true;
    }
    m_ringCv.notify_all();
    Join();
    m_FrameRender.reset();
}

void CEncoder::NewFrameReady() {
    bool notify = false;
    {
        std::lock_guard<std::mutex> lock(m_ringMutex);
        if (m_pendingSlot >= 0) {
            m_latestReadySlot = m_pendingSlot;
            m_pendingSlot = -1;
            notify = true;
        }
    }
    if (notify) {
        m_ringCv.notify_one();
    }
}

void CEncoder::WaitForEncode() {
    std::unique_lock<std::mutex> lock(m_ringMutex);
    m_ringCv.wait(lock, [this]() {
        return m_bExiting || (m_encodingSlot < 0 && m_latestReadySlot < 0);
    });
}

void CEncoder::OnStreamStart() {
    ResetNalParsingState();
    m_scheduler.OnStreamStart();
}

void CEncoder::InsertIDR() { m_scheduler.InsertIDR(); }

void CEncoder::CaptureFrame() { }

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
    : m_bExiting(false)
    , m_targetTimestampNs(0) {
    m_encodeFinished.Set();
}

CEncoder::~CEncoder() {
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
                    if (vendor == GpuVendor::Intel) {
                        Warn(
                            "Intel oneVPL encoder initialization failed on Intel adapter: %s\n",
                            vplException.what()
                        );
                    }
                }
                break;
            }
        }
    }

#ifdef ALVR_GPL
    if (!initialized) {
        if (vendor != GpuVendor::Intel && vplException.what()[0] != '\0') {
            Warn(
                "Falling back to software encoder; Intel oneVPL initialization failed: %s\n",
                vplException.what()
            );
        }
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
    vr::VRTextureBounds_t bounds[][2],
    vr::HmdMatrix34_t poses[],
    int layerCount,
    bool recentering,
    uint64_t presentationTime,
    uint64_t targetTimestampNs,
    const std::string& message,
    const std::string& debugText
) {
    m_presentationTime = presentationTime;
    m_targetTimestampNs = targetTimestampNs;
    m_FrameRender->Startup();

    m_FrameRender->RenderFrame(
        pTexture, bounds, poses, layerCount, recentering, targetTimestampNs, message, debugText
    );
    return true;
}

void CEncoder::Run() {
    Debug("CEncoder: Start thread. Id=%d\n", GetCurrentThreadId());
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_MOST_URGENT);

    while (!m_bExiting) {
        m_newFrameReady.Wait();
        if (m_bExiting)
            break;

        if (m_videoEncoder && m_FrameRender && m_FrameRender->GetTexture()) {
            m_videoEncoder->Transmit(
                m_FrameRender->GetTexture().Get(),
                m_presentationTime,
                m_targetTimestampNs,
                m_scheduler.CheckIDRInsertion()
            );
        }

        m_encodeFinished.Set();
    }
}

void CEncoder::Stop() {
    m_bExiting = true;
    m_newFrameReady.Set();
    Join();
    m_FrameRender.reset();
}

void CEncoder::NewFrameReady() {
    m_encodeFinished.Reset();
    m_newFrameReady.Set();
}

void CEncoder::WaitForEncode() { m_encodeFinished.Wait(); }

void CEncoder::OnStreamStart() {
    ResetNalParsingState();
    m_scheduler.OnStreamStart();
}

void CEncoder::InsertIDR() { m_scheduler.InsertIDR(); }

void CEncoder::CaptureFrame() { }

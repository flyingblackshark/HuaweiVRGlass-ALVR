#pragma once

#include <memory>
#include <stdint.h>
#include <string>
#include <unordered_map>

#include <d3d11.h>
#include <d3dcompiler.h>
#include <directxcolors.h>
#include <directxmath.h>
#include <wrl.h>

#include <cinttypes>
#include <dxgi.h>
#include <unknwn.h>
#include <windows.h>

#include "FFR.h"
#include "alvr_server/openvr_driver_wrap.h"
#include "d3d-render-utils/RenderPipelineYUV.h"
#include "shared/d3drender.h"

#define GPU_PRIORITY_VAL 7

using Microsoft::WRL::ComPtr;

template <class T> class ComQIPtr : public ComPtr<T> {

public:
    inline ComQIPtr(IUnknown* unk) {
        this->ptr_ = nullptr;
        unk->QueryInterface(__uuidof(T), (void**)this->GetAddressOf());
    }

    inline ComPtr<T>& operator=(IUnknown* unk) {
        ComPtr<T>::Clear();
        unk->QueryInterface(__uuidof(T), (void**)this->GetAddressOf());
        return *this;
    }
};

class FrameRender {
public:
    static constexpr uint32_t RING_SIZE = 2;

    FrameRender(std::shared_ptr<CD3DRender> pD3DRender);
    virtual ~FrameRender();

    bool Startup();
    bool EnableYuvOutput();
    void ClearExternalYuvViewCache();
    void SetViewParams(
        vr::HmdRect2_t projLeft,
        vr::HmdMatrix34_t eyeToHeadLeft,
        vr::HmdRect2_t projRight,
        vr::HmdMatrix34_t eyeToHeadRight
    );
    bool ComposeFrame(
        uint32_t slotIndex,
        ID3D11Texture2D* pTexture[][2],
        ID3D11ShaderResourceView* pSrvs[][2],
        vr::VRTextureBounds_t bounds[][2],
        vr::HmdMatrix34_t poses[],
        int layerCount,
        bool recentering,
        const std::string& message,
        const std::string& debugText
    );
    ID3D11Texture2D* PostProcessFrame(
        uint32_t slotIndex,
        uint64_t targetTimestampNs,
        ID3D11Texture2D* preferredYuvTarget = nullptr,
        bool clearExternalViewCache = false
    );
    bool RenderFrame(
        ID3D11Texture2D* pTexture[][2],
        vr::VRTextureBounds_t bounds[][2],
        vr::HmdMatrix34_t poses[],
        int layerCount,
        bool recentering,
        uint64_t targetTimestampNs,
        const std::string& message,
        const std::string& debugText
    );
    void GetEncodingResolution(uint32_t* width, uint32_t* height);

    ComPtr<ID3D11Texture2D> GetTexture();

private:
    struct FusedPostProcessParams {
        float offset[4];
        float yCoeff[4];
        float uCoeff[4];
        float vCoeff[4];

        uint32_t renderWidth;
        uint32_t renderHeight;
        uint32_t encodedWidth;
        uint32_t encodedHeight;

        uint32_t enableColorCorrection;
        uint32_t enableFoveatedEncoding;
        float applySrgbOetf;
        float sharpening;

        float brightness;
        float contrast;
        float saturation;
        float gamma;

        float eyeWidthRatio;
        float eyeHeightRatio;
        float centerSizeX;
        float centerSizeY;

        float centerShiftLeftX;
        float centerShiftLeftY;
        float centerShiftRightX;
        float centerShiftRightY;

        float edgeRatioX;
        float edgeRatioY;
        float _pad0;
        float _pad1;
    };
    static_assert(
        sizeof(FusedPostProcessParams) == 160, "FusedPostProcessParams must be 160 bytes"
    );

    struct ExternalYuvUavPair {
        ComPtr<ID3D11UnorderedAccessView> uavY;
        ComPtr<ID3D11UnorderedAccessView> uavUV;
    };

    struct ExternalYuvRtvPair {
        ComPtr<ID3D11RenderTargetView> rtvY;
        ComPtr<ID3D11RenderTargetView> rtvUV;
    };

    ID3D11ShaderResourceView* RenderRgbaPostProcess(uint32_t slotIndex, uint64_t targetTimestampNs);
    bool DispatchFusedYuvCompute(
        ID3D11ShaderResourceView* inputSrv,
        ID3D11UnorderedAccessView* uavY,
        ID3D11UnorderedAccessView* uavUV,
        uint64_t targetTimestampNs
    );
    bool GetOrCreateExternalYuvUavs(
        ID3D11Texture2D* targetTex,
        DXGI_FORMAT format,
        ID3D11UnorderedAccessView** outUavY,
        ID3D11UnorderedAccessView** outUavUV
    );
    bool GetOrCreateExternalYuvRtvs(
        ID3D11Texture2D* targetTex,
        DXGI_FORMAT format,
        ID3D11RenderTargetView** outRtvY,
        ID3D11RenderTargetView** outRtvUV
    );

    std::shared_ptr<CD3DRender> m_pD3DRender;
    bool m_initialized = false;
    ComPtr<ID3D11Texture2D> m_compositionTextures[RING_SIZE];
    ComPtr<ID3D11RenderTargetView> m_compositionRTVs[RING_SIZE];
    ComPtr<ID3D11ShaderResourceView> m_compositionSRVs[RING_SIZE];
    ComPtr<ID3D11Texture2D> m_pStagingTexture;

    ComPtr<ID3D11VertexShader> m_pVertexShader;
    ComPtr<ID3D11PixelShader> m_pPixelShader;

    ComPtr<ID3D11InputLayout> m_pVertexLayout;
    ComPtr<ID3D11Buffer> m_pVertexBuffer;
    ComPtr<ID3D11Buffer> m_pIndexBuffer;
    ComPtr<ID3D11Buffer> m_pFrameRenderCBuffer;

    ComPtr<ID3D11SamplerState> m_pSamplerLinear;

    ComPtr<ID3D11DepthStencilState> m_depthStencilState;

    D3D11_VIEWPORT m_viewportL, m_viewportR, m_viewport;
    D3D11_RECT m_scissorL, m_scissorR, m_scissor;

    ComPtr<ID3D11BlendState> m_pBlendStateFirst;
    ComPtr<ID3D11BlendState> m_pBlendState;

    ComPtr<ID3D11Resource> m_recenterTexture;
    ComPtr<ID3D11ShaderResourceView> m_recenterResourceView;
    ComPtr<ID3D11Resource> m_messageBGTexture;
    ComPtr<ID3D11ShaderResourceView> m_messageBGResourceView;

    vr::HmdRect2_t m_viewProj[2];
    vr::HmdMatrix34_t m_eyeToHead[2];

    struct SimpleVertex {
        DirectX::XMFLOAT4 Pos;
        DirectX::XMFLOAT2 Tex;
        uint32_t View;
    };
    // Parameter for Draw method. 2-triangles for both eyes.
    static const int VERTEX_INDEX_COUNT = 12;

    std::unique_ptr<d3d_render_utils::RenderPipeline> m_colorCorrectionPipeline;
    ComPtr<ID3D11Texture2D> m_colorCorrectedTexture;
    ComPtr<ID3D11ShaderResourceView> m_colorCorrectedSRV;
    bool enableColorCorrection = false;

    std::unique_ptr<FFR> m_ffr;
    ComPtr<ID3D11ShaderResourceView> m_ffrOutputSRV;
    bool enableFFE = false;

    ComPtr<ID3D11VertexShader> m_quadVertexShader;
    std::unique_ptr<d3d_render_utils::RenderPipelineYUV> m_yuvPipeline;
    ComPtr<ID3D11Texture2D> m_yuvTexture;
    ComPtr<ID3D11UnorderedAccessView> m_yuvUavY;
    ComPtr<ID3D11UnorderedAccessView> m_yuvUavUV;
    bool m_yuvOutputEnabled = false;
    bool m_yuvTextureHasUav = false;
    DXGI_FORMAT m_yuvFormat = DXGI_FORMAT_UNKNOWN;

    ComPtr<ID3D11ComputeShader> m_fusedYuvComputeShader;
    ComPtr<ID3D11Buffer> m_fusedParamsBuffer;
    ComPtr<ID3D11SamplerState> m_fusedSamplerLinear;
    FusedPostProcessParams m_fusedParams = {};

    std::unordered_map<ID3D11Texture2D*, ExternalYuvUavPair> m_externalYuvUavs;
    std::unordered_map<ID3D11Texture2D*, ExternalYuvRtvPair> m_externalYuvRtvs;

    static bool SetGpuPriority(ID3D11Device* device) {
        typedef enum _D3DKMT_SCHEDULINGPRIORITYCLASS {
            D3DKMT_SCHEDULINGPRIORITYCLASS_IDLE,
            D3DKMT_SCHEDULINGPRIORITYCLASS_BELOW_NORMAL,
            D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL,
            D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
            D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
            D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME
        } D3DKMT_SCHEDULINGPRIORITYCLASS;

        ComQIPtr<IDXGIDevice> dxgiDevice(device);
        if (!dxgiDevice) {
            Info("[GPU PRIO FIX] Failed to get IDXGIDevice\n");
            return false;
        }

        HMODULE gdi32 = GetModuleHandleW(L"GDI32");
        if (!gdi32) {
            Info("[GPU PRIO FIX] Failed to get GDI32\n");
            return false;
        }

        NTSTATUS(WINAPI * d3dkmt_spspc)(HANDLE, D3DKMT_SCHEDULINGPRIORITYCLASS);
        d3dkmt_spspc = (decltype(d3dkmt_spspc)
        )GetProcAddress(gdi32, "D3DKMTSetProcessSchedulingPriorityClass");
        if (!d3dkmt_spspc) {
            Info("[GPU PRIO FIX] Failed to get d3dkmt_spspc\n");
            return false;
        }

        NTSTATUS status
            = d3dkmt_spspc(GetCurrentProcess(), D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME);
        if (status
            == 0xc0000022) { // STATUS_ACCESS_DENIED, see http://deusexmachina.uk/ntstatus.html
            Info(
                "[GPU PRIO FIX] Failed to set process (%d) priority class, please run ALVR as "
                "Administrator.\n",
                GetCurrentProcess()
            );
            return false;
        } else if (status != 0) {
            Info(
                "[GPU PRIO FIX] Failed to set process (%d) priority class: %u\n",
                GetCurrentProcess(),
                status
            );
            return false;
        }

        HRESULT hr = dxgiDevice->SetGPUThreadPriority(GPU_PRIORITY_VAL);
        if (FAILED(hr)) {
            Info("[GPU PRIO FIX] SetGPUThreadPriority failed\n");
            return false;
        }

        Debug("[GPU PRIO FIX] D3D11 GPU priority setup success\n");
        return true;
    }
};

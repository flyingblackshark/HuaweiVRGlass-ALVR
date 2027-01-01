#include "FrameRender.h"
#include "alvr_server/Logger.h"
#include "alvr_server/Utils.h"
#include "alvr_server/bindings.h"

#pragma comment(lib, "d3dcompiler.lib")

extern uint64_t g_DriverTestMode;

using namespace d3d_render_utils;

#include <algorithm>
#include <cstring>

static bool CompilePixelShaderFromSource(
    ID3D11Device* device,
    const unsigned char* sourcePtr,
    unsigned int sourceLen,
    const char* sourceName,
    const char* entryPoint,
    ComPtr<ID3D11PixelShader>& outShader
) {
    ComPtr<ID3DBlob> shaderBlob;
    ComPtr<ID3DBlob> errorBlob;
    HRESULT hr = D3DCompile(
        sourcePtr,
        sourceLen,
        sourceName,
        nullptr,
        nullptr,
        entryPoint,
        "ps_5_0",
        D3DCOMPILE_ENABLE_STRICTNESS | D3DCOMPILE_OPTIMIZATION_LEVEL3,
        0,
        &shaderBlob,
        &errorBlob
    );
    if (FAILED(hr)) {
        const char* errMsg
            = errorBlob ? static_cast<const char*>(errorBlob->GetBufferPointer()) : "unknown error";
        Error(
            "D3DCompile(%s:%s) failed %p %ls: %s\n",
            sourceName,
            entryPoint,
            hr,
            GetErrorStr(hr).c_str(),
            errMsg
        );
        return false;
    }

    hr = device->CreatePixelShader(
        shaderBlob->GetBufferPointer(), shaderBlob->GetBufferSize(), nullptr, &outShader
    );
    if (FAILED(hr)) {
        Error(
            "CreatePixelShader(%s:%s) failed %p %ls\n",
            sourceName,
            entryPoint,
            hr,
            GetErrorStr(hr).c_str()
        );
        return false;
    }
    return true;
}

static bool CompileComputeShaderFromSource(
    ID3D11Device* device,
    const unsigned char* sourcePtr,
    unsigned int sourceLen,
    const char* sourceName,
    const char* entryPoint,
    ComPtr<ID3D11ComputeShader>& outShader
) {
    ComPtr<ID3DBlob> shaderBlob;
    ComPtr<ID3DBlob> errorBlob;
    HRESULT hr = D3DCompile(
        sourcePtr,
        sourceLen,
        sourceName,
        nullptr,
        nullptr,
        entryPoint,
        "cs_5_0",
        D3DCOMPILE_ENABLE_STRICTNESS | D3DCOMPILE_OPTIMIZATION_LEVEL3,
        0,
        &shaderBlob,
        &errorBlob
    );
    if (FAILED(hr)) {
        const char* errMsg
            = errorBlob ? static_cast<const char*>(errorBlob->GetBufferPointer()) : "unknown error";
        Error(
            "D3DCompile(%s:%s) failed %p %ls: %s\n",
            sourceName,
            entryPoint,
            hr,
            GetErrorStr(hr).c_str(),
            errMsg
        );
        return false;
    }

    hr = device->CreateComputeShader(
        shaderBlob->GetBufferPointer(), shaderBlob->GetBufferSize(), nullptr, &outShader
    );
    if (FAILED(hr)) {
        Error(
            "CreateComputeShader(%s:%s) failed %p %ls\n",
            sourceName,
            entryPoint,
            hr,
            GetErrorStr(hr).c_str()
        );
        return false;
    }
    return true;
}

static bool
QuadCoversEyeViewport(const DirectX::XMFLOAT4 verts[4], float eyeWidth, float eyeHeight) {
    if (eyeWidth <= 0.0f || eyeHeight <= 0.0f) {
        return false;
    }
    float minX = 1e9f;
    float maxX = -1e9f;
    float minY = 1e9f;
    float maxY = -1e9f;
    for (int k = 0; k < 4; ++k) {
        if (verts[k].w <= 0.0f) {
            return false;
        }
        float ndcX = verts[k].x / verts[k].w;
        float ndcY = verts[k].y / verts[k].w;
        minX = std::min(minX, ndcX);
        maxX = std::max(maxX, ndcX);
        minY = std::min(minY, ndcY);
        maxY = std::max(maxY, ndcY);
    }
    const float edgeX = 1.0f - (1.0f / eyeWidth);
    const float edgeY = 1.0f - (1.0f / eyeHeight);
    return minX <= -edgeX && maxX >= edgeX && minY <= -edgeY && maxY >= edgeY;
}

static const DirectX::XMFLOAT4X4 _identityMat = DirectX::XMFLOAT4X4(
    1.0f, 0.0f, 0.0f, 0.0f, 0.0f, -1.0f, 0.0f, 0.0f, 0.0f, 0.0f, 1.0f, 0.0f, 0.0f, 0.0f, 0.0f, 1.0f
);

static DirectX::XMMATRIX HmdMatrix_AsDxMat(const vr::HmdMatrix34_t& m) {
    // I think the negative Y basis is a handedness thing?
    DirectX::XMFLOAT4X4 f = DirectX::XMFLOAT4X4(
        m.m[0][0],
        m.m[1][0],
        m.m[2][0],
        0.0f,
        -m.m[0][1],
        -m.m[1][1],
        -m.m[2][1],
        0.0f,
        m.m[0][2],
        m.m[1][2],
        m.m[2][2],
        0.0f,
        m.m[0][3],
        m.m[1][3],
        m.m[2][3],
        1.0f
    );
    return DirectX::XMLoadFloat4x4(&f);
}

static DirectX::XMMATRIX HmdMatrix_AsDxMatOrientOnly(vr::HmdMatrix34_t& m) {
    // I think the negative Y basis is a handedness thing?
    DirectX::XMFLOAT4X4 f = DirectX::XMFLOAT4X4(
        m.m[0][0],
        m.m[1][0],
        m.m[2][0],
        0.0f,
        -m.m[0][1],
        -m.m[1][1],
        -m.m[2][1],
        0.0f,
        m.m[0][2],
        m.m[1][2],
        m.m[2][2],
        0.0f,
        0.0f,
        0.0f,
        0.0f,
        1.0f
    );
    return DirectX::XMLoadFloat4x4(&f);
}

static DirectX::XMMATRIX HmdMatrix_AsDxMatPosOnly(const vr::HmdMatrix34_t& m) {
    DirectX::XMFLOAT4X4 f = DirectX::XMFLOAT4X4(
        1.0f,
        0.0f,
        0.0f,
        0.0f,
        0.0f,
        1.0f,
        0.0f,
        0.0f,
        0.0f,
        0.0f,
        1.0f,
        0.0f,
        m.m[0][3],
        m.m[1][3],
        m.m[2][3],
        1.0f
    );
    return DirectX::XMLoadFloat4x4(&f);
}

FrameRender::FrameRender(std::shared_ptr<CD3DRender> pD3DRender)
    : m_pD3DRender(pD3DRender) {
    // Set safe defaults for tangents and eye-to-HMD
    HmdMatrix_SetIdentity(&m_eyeToHead[0]);
    HmdMatrix_SetIdentity(&m_eyeToHead[1]);
    m_viewProj[0] = { -1.0f, 1.0f, 1.0f, -1.0f };
    m_viewProj[1] = { -1.0f, 1.0f, 1.0f, -1.0f };

    FrameRender::SetGpuPriority(m_pD3DRender->GetDevice());
}

FrameRender::~FrameRender() { ClearExternalYuvViewCache(); }

bool FrameRender::Startup() {
    if (m_initialized) {
        return true;
    }

    CD3DRender::ScopedContextLock contextLock(m_pD3DRender.get());

    //
    // Create double-buffered composition ring textures
    // Each slot is the render target for eye composition and input to post-processing.
    //

    D3D11_TEXTURE2D_DESC compositionTextureDesc;
    ZeroMemory(&compositionTextureDesc, sizeof(compositionTextureDesc));
    compositionTextureDesc.Width = Settings_Instance()->m_renderWidth;
    compositionTextureDesc.Height = Settings_Instance()->m_renderHeight;
    compositionTextureDesc.Format = Settings_Instance()->m_enableHdr
        ? DXGI_FORMAT_R16G16B16A16_FLOAT
        : DXGI_FORMAT_R8G8B8A8_UNORM_SRGB;
    compositionTextureDesc.MipLevels = 1;
    compositionTextureDesc.ArraySize = 1;
    compositionTextureDesc.SampleDesc.Count = 1;
    compositionTextureDesc.Usage = D3D11_USAGE_DEFAULT;
    compositionTextureDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;

    HRESULT hr = S_OK;
    for (uint32_t slot = 0; slot < RING_SIZE; ++slot) {
        hr = m_pD3DRender->GetDevice()->CreateTexture2D(
            &compositionTextureDesc, NULL, &m_compositionTextures[slot]
        );
        if (FAILED(hr)) {
            Error("Failed to create composition ring texture %u!\n", slot);
            return false;
        }

        hr = m_pD3DRender->GetDevice()->CreateRenderTargetView(
            m_compositionTextures[slot].Get(), NULL, &m_compositionRTVs[slot]
        );
        if (FAILED(hr)) {
            Error("CreateRenderTargetView[%u] %p %ls\n", slot, hr, GetErrorStr(hr).c_str());
            return false;
        }

        hr = m_pD3DRender->GetDevice()->CreateShaderResourceView(
            m_compositionTextures[slot].Get(), NULL, &m_compositionSRVs[slot]
        );
        if (FAILED(hr)) {
            Error("CreateShaderResourceView[%u] %p %ls\n", slot, hr, GetErrorStr(hr).c_str());
            return false;
        }
    }

    D3D11_DEPTH_STENCIL_DESC depthStencilDesc;
    depthStencilDesc.DepthEnable = FALSE;
    depthStencilDesc.DepthWriteMask = D3D11_DEPTH_WRITE_MASK_ALL;
    depthStencilDesc.DepthFunc = D3D11_COMPARISON_ALWAYS;
    depthStencilDesc.StencilEnable = FALSE;
    depthStencilDesc.StencilReadMask = 0xFF;
    depthStencilDesc.StencilWriteMask = 0xFF;

    // Stencil operations if pixel is front-facing
    depthStencilDesc.FrontFace.StencilFailOp = D3D11_STENCIL_OP_KEEP;
    depthStencilDesc.FrontFace.StencilDepthFailOp = D3D11_STENCIL_OP_INCR;
    depthStencilDesc.FrontFace.StencilPassOp = D3D11_STENCIL_OP_KEEP;
    depthStencilDesc.FrontFace.StencilFunc = D3D11_COMPARISON_ALWAYS;

    // Stencil operations if pixel is back-facing
    depthStencilDesc.BackFace.StencilFailOp = D3D11_STENCIL_OP_KEEP;
    depthStencilDesc.BackFace.StencilDepthFailOp = D3D11_STENCIL_OP_DECR;
    depthStencilDesc.BackFace.StencilPassOp = D3D11_STENCIL_OP_KEEP;
    depthStencilDesc.BackFace.StencilFunc = D3D11_COMPARISON_ALWAYS;

    m_pD3DRender->GetDevice()->CreateDepthStencilState(&depthStencilDesc, &m_depthStencilState);

    // Left eye viewport

    m_viewportL.Width = (float)Settings_Instance()->m_renderWidth / 2.0;
    m_viewportL.Height = (float)Settings_Instance()->m_renderHeight;
    m_viewportL.MinDepth = 0.0f;
    m_viewportL.MaxDepth = 1.0f;
    m_viewportL.TopLeftX = 0;
    m_viewportL.TopLeftY = 0;

    // Right eye viewport
    m_viewportR.Width = (float)Settings_Instance()->m_renderWidth / 2.0;
    m_viewportR.Height = (float)Settings_Instance()->m_renderHeight;
    m_viewportR.MinDepth = 0.0f;
    m_viewportR.MaxDepth = 1.0f;
    m_viewportR.TopLeftX = (float)Settings_Instance()->m_renderWidth / 2.0;
    m_viewportR.TopLeftY = 0;

    // Final composition viewport
    m_viewport.Width = (float)Settings_Instance()->m_renderWidth;
    m_viewport.Height = (float)Settings_Instance()->m_renderHeight;
    m_viewport.MinDepth = 0.0f;
    m_viewport.MaxDepth = 1.0f;
    m_viewport.TopLeftX = 0;
    m_viewport.TopLeftY = 0;

    // Left eye scissor
    m_scissorL.bottom = 0.0f;
    m_scissorL.left = 0.0f;
    m_scissorL.right = (float)Settings_Instance()->m_renderWidth / 2.0f;
    m_scissorL.top = (float)Settings_Instance()->m_renderHeight;

    // Right eye scissor
    m_scissorR.bottom = 0.0f;
    m_scissorR.left = (float)Settings_Instance()->m_renderWidth / 2.0f;
    m_scissorR.right = (float)Settings_Instance()->m_renderWidth;
    m_scissorR.top = (float)Settings_Instance()->m_renderHeight;

    // Final composition scissor
    m_scissor.bottom = 0.0f;
    m_scissor.left = 0.0f;
    m_scissor.right = (float)Settings_Instance()->m_renderWidth;
    m_scissor.top = (float)Settings_Instance()->m_renderHeight;

    //
    // Compile shaders
    //

    std::vector<uint8_t> vshader(
        FRAME_RENDER_VS_CSO_PTR, FRAME_RENDER_VS_CSO_PTR + FRAME_RENDER_VS_CSO_LEN
    );
    hr = m_pD3DRender->GetDevice()->CreateVertexShader(
        (const DWORD*)&vshader[0], vshader.size(), NULL, &m_pVertexShader
    );
    if (FAILED(hr)) {
        Error("CreateVertexShader %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    std::vector<uint8_t> pshader(
        FRAME_RENDER_PS_CSO_PTR, FRAME_RENDER_PS_CSO_PTR + FRAME_RENDER_PS_CSO_LEN
    );
    hr = m_pD3DRender->GetDevice()->CreatePixelShader(
        (const DWORD*)&pshader[0], pshader.size(), NULL, &m_pPixelShader
    );
    if (FAILED(hr)) {
        Error("CreatePixelShader %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    //
    // Create input layout
    //

    // Define the input layout
    D3D11_INPUT_ELEMENT_DESC layout[] = {
        { "POSITION", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 0, D3D11_INPUT_PER_VERTEX_DATA, 0 },
        { "TEXCOORD", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 16, D3D11_INPUT_PER_VERTEX_DATA, 0 },
        { "VIEW", 0, DXGI_FORMAT_R32_UINT, 0, 24, D3D11_INPUT_PER_VERTEX_DATA, 0 },
    };
    UINT numElements = ARRAYSIZE(layout);

    // Create the input layout
    hr = m_pD3DRender->GetDevice()->CreateInputLayout(
        layout, numElements, &vshader[0], vshader.size(), &m_pVertexLayout
    );
    if (FAILED(hr)) {
        Error("CreateInputLayout %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    // Set the input layout
    m_pD3DRender->GetContext()->IASetInputLayout(m_pVertexLayout.Get());

    //
    // Create frame render CBuffer
    //
    struct FrameRenderBuffer {
        float encodingGamma;
        float _align0;
        float _align1;
        float _align2;
    };
    FrameRenderBuffer frameRenderStruct
        = { (float)(1.0 / Settings_Instance()->m_encodingGamma), 0.0f, 0.0f, 0.0f };
    m_pFrameRenderCBuffer = CreateBuffer(m_pD3DRender->GetDevice(), frameRenderStruct);

    //
    // Create vertex buffer
    //

    // Src texture has various geometry and we should use the part of the textures.
    // That part are defined by uv-coordinates of "bounds" passed to
    // IVRDriverDirectModeComponent::SubmitLayer. So we should update uv-coordinates for every
    // frames and layers.
    D3D11_BUFFER_DESC bd;
    ZeroMemory(&bd, sizeof(bd));
    bd.Usage = D3D11_USAGE_DYNAMIC;
    bd.ByteWidth = sizeof(SimpleVertex) * 8;
    bd.BindFlags = D3D11_BIND_VERTEX_BUFFER;
    bd.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;

    hr = m_pD3DRender->GetDevice()->CreateBuffer(&bd, NULL, &m_pVertexBuffer);
    if (FAILED(hr)) {
        Error("CreateBuffer 1 %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    // Set vertex buffer
    UINT stride = sizeof(SimpleVertex);
    UINT offset = 0;
    m_pD3DRender->GetContext()->IASetVertexBuffers(
        0, 1, m_pVertexBuffer.GetAddressOf(), &stride, &offset
    );

    //
    // Create index buffer
    //

    WORD indices[] = { 0, 1, 2, 0, 3, 1,

                       4, 5, 6, 4, 7, 5 };

    bd.Usage = D3D11_USAGE_DEFAULT;
    bd.ByteWidth = sizeof(indices);
    bd.BindFlags = D3D11_BIND_INDEX_BUFFER;
    bd.CPUAccessFlags = 0;

    D3D11_SUBRESOURCE_DATA InitData;
    ZeroMemory(&InitData, sizeof(InitData));
    InitData.pSysMem = indices;

    hr = m_pD3DRender->GetDevice()->CreateBuffer(&bd, &InitData, &m_pIndexBuffer);
    if (FAILED(hr)) {
        Error("CreateBuffer 2 %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    // Set index buffer
    m_pD3DRender->GetContext()->IASetIndexBuffer(m_pIndexBuffer.Get(), DXGI_FORMAT_R16_UINT, 0);

    // Set primitive topology
    m_pD3DRender->GetContext()->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

    // Create the sample state (bilinear filtering for 2D eye composition)
    D3D11_SAMPLER_DESC sampDesc;
    ZeroMemory(&sampDesc, sizeof(sampDesc));
    sampDesc.Filter = D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
    sampDesc.AddressU = D3D11_TEXTURE_ADDRESS_WRAP;
    sampDesc.AddressV = D3D11_TEXTURE_ADDRESS_WRAP;
    sampDesc.AddressW = D3D11_TEXTURE_ADDRESS_WRAP;
    sampDesc.MaxAnisotropy = 1;
    sampDesc.ComparisonFunc = D3D11_COMPARISON_NEVER;
    sampDesc.MinLOD = 0;
    sampDesc.MaxLOD = D3D11_FLOAT32_MAX;
    hr = m_pD3DRender->GetDevice()->CreateSamplerState(&sampDesc, &m_pSamplerLinear);
    if (FAILED(hr)) {
        Error("CreateSamplerState %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    //
    // Create alpha blend state
    // We need alpha blending to support layer.
    //

    // BlendState for first layer.
    // Some VR apps (like SteamVR Home beta) submit the texture that alpha is zero on all pixels.
    // So we need to ignore alpha of first layer.
    D3D11_BLEND_DESC BlendDesc;
    ZeroMemory(&BlendDesc, sizeof(BlendDesc));
    BlendDesc.AlphaToCoverageEnable = FALSE;
    BlendDesc.IndependentBlendEnable = FALSE;
    for (int i = 0; i < 8; i++) {
        BlendDesc.RenderTarget[i].BlendEnable = TRUE;
        BlendDesc.RenderTarget[i].SrcBlend = D3D11_BLEND_ONE;
        BlendDesc.RenderTarget[i].DestBlend = D3D11_BLEND_ZERO;
        BlendDesc.RenderTarget[i].BlendOp = D3D11_BLEND_OP_ADD;
        BlendDesc.RenderTarget[i].SrcBlendAlpha = D3D11_BLEND_ONE;
        BlendDesc.RenderTarget[i].DestBlendAlpha = D3D11_BLEND_ZERO;
        BlendDesc.RenderTarget[i].BlendOpAlpha = D3D11_BLEND_OP_ADD;
        BlendDesc.RenderTarget[i].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_RED
            | D3D11_COLOR_WRITE_ENABLE_GREEN | D3D11_COLOR_WRITE_ENABLE_BLUE;
    }

    hr = m_pD3DRender->GetDevice()->CreateBlendState(&BlendDesc, &m_pBlendStateFirst);
    if (FAILED(hr)) {
        Error("CreateBlendState %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    // BleandState for other layers than first.
    BlendDesc.AlphaToCoverageEnable = FALSE;
    BlendDesc.IndependentBlendEnable = FALSE;
    for (int i = 0; i < 8; i++) {
        BlendDesc.RenderTarget[i].BlendEnable = TRUE;
        BlendDesc.RenderTarget[i].SrcBlend = D3D11_BLEND_SRC_ALPHA;
        BlendDesc.RenderTarget[i].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
        BlendDesc.RenderTarget[i].BlendOp = D3D11_BLEND_OP_ADD;
        BlendDesc.RenderTarget[i].SrcBlendAlpha = D3D11_BLEND_ONE;
        BlendDesc.RenderTarget[i].DestBlendAlpha = D3D11_BLEND_ZERO;
        BlendDesc.RenderTarget[i].BlendOpAlpha = D3D11_BLEND_OP_ADD;
        BlendDesc.RenderTarget[i].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
    }

    hr = m_pD3DRender->GetDevice()->CreateBlendState(&BlendDesc, &m_pBlendState);
    if (FAILED(hr)) {
        Error("CreateBlendState %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    m_pStagingTexture = m_compositionTextures[0];

    std::vector<uint8_t> quadShaderCSO(
        QUAD_SHADER_CSO_PTR, QUAD_SHADER_CSO_PTR + QUAD_SHADER_CSO_LEN
    );
    m_quadVertexShader.Attach(CreateVertexShader(m_pD3DRender->GetDevice(), quadShaderCSO));

    enableColorCorrection = Settings_Instance()->m_enableColorCorrection;
    if (enableColorCorrection) {
        m_colorCorrectedTexture.Attach(CreateTexture(
            m_pD3DRender->GetDevice(),
            Settings_Instance()->m_renderWidth,
            Settings_Instance()->m_renderHeight,
            Settings_Instance()->m_enableHdr ? DXGI_FORMAT_R16G16B16A16_FLOAT
                                             : DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        ));

        hr = m_pD3DRender->GetDevice()->CreateShaderResourceView(
            m_colorCorrectedTexture.Get(), NULL, &m_colorCorrectedSRV
        );
        if (FAILED(hr)) {
            Error("CreateShaderResourceView(colorCorrected) %p %ls\n", hr, GetErrorStr(hr).c_str());
            return false;
        }

        struct ColorCorrection {
            float renderWidth;
            float renderHeight;
            float brightness;
            float contrast;
            float saturation;
            float gamma;
            float sharpening;
            float _align;
        };
        ColorCorrection colorCorrectionStruct = {
            (float)Settings_Instance()->m_renderWidth, (float)Settings_Instance()->m_renderHeight,
            Settings_Instance()->m_brightness,         Settings_Instance()->m_contrast + 1.f,
            Settings_Instance()->m_saturation + 1.f,   Settings_Instance()->m_gamma,
            Settings_Instance()->m_sharpening,         0.0f
        };
        ComPtr<ID3D11Buffer> colorCorrectionBuffer;
        colorCorrectionBuffer.Attach(CreateBuffer(m_pD3DRender->GetDevice(), colorCorrectionStruct)
        );

        m_colorCorrectionPipeline = std::make_unique<RenderPipeline>(m_pD3DRender->GetDevice());

        ComPtr<ID3D11PixelShader> colorCorrectionPS;
        if (COLOR_CORRECTION_HLSL_PTR && COLOR_CORRECTION_HLSL_LEN > 0
            && CompilePixelShaderFromSource(
                m_pD3DRender->GetDevice(),
                COLOR_CORRECTION_HLSL_PTR,
                COLOR_CORRECTION_HLSL_LEN,
                "ColorCorrectionPixelShader.hlsl",
                "main",
                colorCorrectionPS
            )) {
            m_colorCorrectionPipeline->Initialize(
                { m_pStagingTexture.Get() },
                m_quadVertexShader.Get(),
                colorCorrectionPS.Get(),
                m_colorCorrectedTexture.Get(),
                colorCorrectionBuffer.Get()
            );
        } else {
            std::vector<uint8_t> colorCorrectionShaderCSO(
                COLOR_CORRECTION_CSO_PTR, COLOR_CORRECTION_CSO_PTR + COLOR_CORRECTION_CSO_LEN
            );
            m_colorCorrectionPipeline->Initialize(
                { m_pStagingTexture.Get() },
                m_quadVertexShader.Get(),
                colorCorrectionShaderCSO,
                m_colorCorrectedTexture.Get(),
                colorCorrectionBuffer.Get()
            );
        }

        m_pStagingTexture = m_colorCorrectedTexture;
    }

    enableFFE = Settings_Instance()->m_enableFoveatedEncoding;
    if (enableFFE) {
        m_ffr = std::make_unique<FFR>(m_pD3DRender->GetDevice());
        m_ffr->Initialize(m_pStagingTexture.Get());

        hr = m_pD3DRender->GetDevice()->CreateShaderResourceView(
            m_ffr->GetOutputTexture(), NULL, &m_ffrOutputSRV
        );
        if (FAILED(hr)) {
            Error("CreateShaderResourceView(ffrOutput) %p %ls\n", hr, GetErrorStr(hr).c_str());
            return false;
        }

        m_pStagingTexture = m_ffr->GetOutputTexture();
    }

    m_initialized = true;
    Debug("Staging Texture ring created\n");

    return true;
}

void FrameRender::ClearExternalYuvViewCache() {
    m_externalYuvUavs.clear();
    m_externalYuvRtvs.clear();
}

bool FrameRender::EnableYuvOutput() {
    if (m_yuvOutputEnabled) {
        return true;
    }
    if (!m_initialized || !m_pStagingTexture || !m_quadVertexShader) {
        Error("EnableYuvOutput called before FrameRender::Startup completed.\n");
        return false;
    }

    CD3DRender::ScopedContextLock contextLock(m_pD3DRender.get());

    uint32_t texWidth, texHeight;
    GetEncodingResolution(&texWidth, &texHeight);

    m_yuvFormat = Settings_Instance()->m_use10bitEncoder ? DXGI_FORMAT_P010 : DXGI_FORMAT_NV12;
    const DXGI_FORMAT yPlaneFormat
        = (m_yuvFormat == DXGI_FORMAT_NV12) ? DXGI_FORMAT_R8_UNORM : DXGI_FORMAT_R16_UNORM;
    const DXGI_FORMAT uvPlaneFormat
        = (m_yuvFormat == DXGI_FORMAT_NV12) ? DXGI_FORMAT_R8G8_UNORM : DXGI_FORMAT_R16G16_UNORM;

    // Try allocating the cached intermediate YUV texture with UAV + RTV + SRV bind flags so the
    // fused compute shader can write directly into it (and fall back to RTV-only if unsupported).
    D3D11_TEXTURE2D_DESC yuvDesc = {};
    yuvDesc.Width = texWidth;
    yuvDesc.Height = texHeight;
    yuvDesc.MipLevels = 1;
    yuvDesc.ArraySize = 1;
    yuvDesc.Format = m_yuvFormat;
    yuvDesc.SampleDesc.Count = 1;
    yuvDesc.SampleDesc.Quality = 0;
    yuvDesc.Usage = D3D11_USAGE_DEFAULT;
    yuvDesc.BindFlags
        = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_UNORDERED_ACCESS;

    HRESULT hr = m_pD3DRender->GetDevice()->CreateTexture2D(&yuvDesc, nullptr, &m_yuvTexture);
    if (FAILED(hr)) {
        yuvDesc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        hr = m_pD3DRender->GetDevice()->CreateTexture2D(&yuvDesc, nullptr, &m_yuvTexture);
        if (FAILED(hr)) {
            Error("Failed to create YUV output texture %p %ls\n", hr, GetErrorStr(hr).c_str());
            return false;
        }
        m_yuvTextureHasUav = false;
    } else {
        D3D11_UNORDERED_ACCESS_VIEW_DESC uavDescY = {};
        uavDescY.Format = yPlaneFormat;
        uavDescY.ViewDimension = D3D11_UAV_DIMENSION_TEXTURE2D;
        uavDescY.Texture2D.MipSlice = 0;

        D3D11_UNORDERED_ACCESS_VIEW_DESC uavDescUV = {};
        uavDescUV.Format = uvPlaneFormat;
        uavDescUV.ViewDimension = D3D11_UAV_DIMENSION_TEXTURE2D;
        uavDescUV.Texture2D.MipSlice = 0;

        HRESULT hrY = m_pD3DRender->GetDevice()->CreateUnorderedAccessView(
            m_yuvTexture.Get(), &uavDescY, &m_yuvUavY
        );
        HRESULT hrUV = m_pD3DRender->GetDevice()->CreateUnorderedAccessView(
            m_yuvTexture.Get(), &uavDescUV, &m_yuvUavUV
        );
        m_yuvTextureHasUav = SUCCEEDED(hrY) && SUCCEEDED(hrUV);
        if (!m_yuvTextureHasUav) {
            m_yuvUavY.Reset();
            m_yuvUavUV.Reset();
        }
    }

    D3D11_TEXTURE2D_DESC inputDesc = {};
    m_compositionTextures[0]->GetDesc(&inputDesc);
    float applySrgbOetf = (inputDesc.Format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB) ? 1.0f : 0.0f;

    struct YUVParams {
        float offset[4];
        float yCoeff[4];
        float uCoeff[4];
        float vCoeff[4];

        float renderWidth;
        float renderHeight;
        float applySrgbOetf;
        float _padding1;
    };

    // Bless this page for ending my stint of plugging in random values
    // from other projects:
    // https://kdashg.github.io/misc/colors/from-coeffs.html
    YUVParams paramStruct_bt2020_8bit_full
        = { { 0.0000000f, 0.5019608f, 0.5019608f, 0.0f }, // offset
            { 0.2627000f, 0.6780000f, 0.0593000f, 0.0f }, // yCoeff
            { -0.1390825f, -0.3589567f, 0.4980392f, 0.0f }, // uCoeff
            { 0.4980392f, -0.4579826f, -0.0400566f, 0.0f }, // vCoeff
            (float)texWidth,
            (float)texHeight,
            applySrgbOetf,
            0.0f };

    YUVParams paramStruct_bt2020_10bit_full
        = { { 0.0000000f, 0.5004888f, 0.5004888f, 0.0f }, // offset
            { 0.2627000f, 0.6780000f, 0.0593000f, 0.0f }, // yCoeff
            { -0.1394936f, -0.3600177f, 0.4995112f, 0.0f }, // uCoeff
            { 0.4995112f, -0.4593363f, -0.0401750f, 0.0f }, // vCoeff
            (float)texWidth,
            (float)texHeight,
            applySrgbOetf,
            0.0f };

    // ITU-R BT.709 (Kr = 0.2126, Kg = 0.7152, Kb = 0.0722) for SDR NV12/P010 output
    YUVParams paramStruct_bt709_8bit_full
        = { { 0.0000000f, 0.5019608f, 0.5019608f, 0.0f }, // offset
            { 0.2126000f, 0.7152000f, 0.0722000f, 0.0f }, // yCoeff
            { -0.1141228f, -0.3839164f, 0.4980392f, 0.0f }, // uCoeff
            { 0.4980392f, -0.4523719f, -0.0456673f, 0.0f }, // vCoeff
            (float)texWidth,
            (float)texHeight,
            applySrgbOetf,
            0.0f };

    YUVParams paramStruct_bt709_10bit_full
        = { { 0.0000000f, 0.5004888f, 0.5004888f, 0.0f }, // offset
            { 0.2126000f, 0.7152000f, 0.0722000f, 0.0f }, // yCoeff
            { -0.1144601f, -0.3850511f, 0.4995112f, 0.0f }, // uCoeff
            { 0.4995112f, -0.4537090f, -0.0458023f, 0.0f }, // vCoeff
            (float)texWidth,
            (float)texHeight,
            applySrgbOetf,
            0.0f };

    const bool enableHdr = Settings_Instance()->m_enableHdr;
    const bool use10bit = Settings_Instance()->m_use10bitEncoder;

    YUVParams paramStruct = paramStruct_bt709_8bit_full;
    if (enableHdr) {
        paramStruct = use10bit ? paramStruct_bt2020_10bit_full : paramStruct_bt2020_8bit_full;
    } else {
        paramStruct = use10bit ? paramStruct_bt709_10bit_full : paramStruct_bt709_8bit_full;
    }

    // Populate fused compute shader parameters (exact parity with ColorCorrection, FFR, and YUV)
    m_fusedParams = {};
    std::memcpy(m_fusedParams.offset, paramStruct.offset, sizeof(m_fusedParams.offset));
    std::memcpy(m_fusedParams.yCoeff, paramStruct.yCoeff, sizeof(m_fusedParams.yCoeff));
    std::memcpy(m_fusedParams.uCoeff, paramStruct.uCoeff, sizeof(m_fusedParams.uCoeff));
    std::memcpy(m_fusedParams.vCoeff, paramStruct.vCoeff, sizeof(m_fusedParams.vCoeff));
    m_fusedParams.renderWidth = Settings_Instance()->m_renderWidth;
    m_fusedParams.renderHeight = Settings_Instance()->m_renderHeight;
    m_fusedParams.encodedWidth = texWidth;
    m_fusedParams.encodedHeight = texHeight;
    m_fusedParams.enableColorCorrection = enableColorCorrection ? 1u : 0u;
    m_fusedParams.enableFoveatedEncoding = enableFFE ? 1u : 0u;
    m_fusedParams.applySrgbOetf = applySrgbOetf;
    m_fusedParams.sharpening = Settings_Instance()->m_sharpening;
    m_fusedParams.brightness = Settings_Instance()->m_brightness;
    m_fusedParams.contrast = Settings_Instance()->m_contrast + 1.0f;
    m_fusedParams.saturation = Settings_Instance()->m_saturation + 1.0f;
    m_fusedParams.gamma = Settings_Instance()->m_gamma;

    auto fovVars = FFR::CalculateFoveationVars();
    m_fusedParams.eyeWidthRatio = fovVars.eyeWidthRatio;
    m_fusedParams.eyeHeightRatio = fovVars.eyeHeightRatio;
    m_fusedParams.centerSizeX = fovVars.centerSizeX;
    m_fusedParams.centerSizeY = fovVars.centerSizeY;
    m_fusedParams.centerShiftLeftX = fovVars.centerShiftLeftX;
    m_fusedParams.centerShiftLeftY = fovVars.centerShiftLeftY;
    m_fusedParams.centerShiftRightX = fovVars.centerShiftRightX;
    m_fusedParams.centerShiftRightY = fovVars.centerShiftRightY;
    m_fusedParams.edgeRatioX = fovVars.edgeRatioX;
    m_fusedParams.edgeRatioY = fovVars.edgeRatioY;

    if (FUSED_POSTPROCESS_YUV_HLSL_PTR && FUSED_POSTPROCESS_YUV_HLSL_LEN > 0) {
        if (CompileComputeShaderFromSource(
                m_pD3DRender->GetDevice(),
                FUSED_POSTPROCESS_YUV_HLSL_PTR,
                FUSED_POSTPROCESS_YUV_HLSL_LEN,
                "FusedPostProcessYuv.hlsl",
                "main",
                m_fusedYuvComputeShader
            )) {
            m_fusedParamsBuffer.Attach(
                CreateBuffer(m_pD3DRender->GetDevice(), m_fusedParams, D3D11_USAGE_DEFAULT)
            );

            D3D11_SAMPLER_DESC fusedSampDesc = {};
            fusedSampDesc.Filter = D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
            fusedSampDesc.AddressU = D3D11_TEXTURE_ADDRESS_CLAMP;
            fusedSampDesc.AddressV = D3D11_TEXTURE_ADDRESS_CLAMP;
            fusedSampDesc.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
            fusedSampDesc.MaxAnisotropy = 1;
            fusedSampDesc.ComparisonFunc = D3D11_COMPARISON_NEVER;
            fusedSampDesc.MinLOD = 0;
            fusedSampDesc.MaxLOD = D3D11_FLOAT32_MAX;
            hr = m_pD3DRender->GetDevice()->CreateSamplerState(
                &fusedSampDesc, &m_fusedSamplerLinear
            );
            if (FAILED(hr)) {
                Warn(
                    "Failed to create fused compute sampler %p %ls; falling back to RTV YUV\n",
                    hr,
                    GetErrorStr(hr).c_str()
                );
                m_fusedYuvComputeShader.Reset();
            }
        }
    }

    ComPtr<ID3D11PixelShader> pixelShaderY;
    ComPtr<ID3D11PixelShader> pixelShaderUV;
    if (!CompilePixelShaderFromSource(
            m_pD3DRender->GetDevice(),
            RGBTOYUV420_HLSL_PTR,
            RGBTOYUV420_HLSL_LEN,
            "rgbtoyuv420.hlsl",
            "mainY",
            pixelShaderY
        )
        || !CompilePixelShaderFromSource(
            m_pD3DRender->GetDevice(),
            RGBTOYUV420_HLSL_PTR,
            RGBTOYUV420_HLSL_LEN,
            "rgbtoyuv420.hlsl",
            "mainUV",
            pixelShaderUV
        )) {
        return false;
    }

    ComPtr<ID3D11Buffer> paramBuffer;
    paramBuffer.Attach(CreateBuffer(m_pD3DRender->GetDevice(), paramStruct));

    m_yuvPipeline = std::make_unique<RenderPipelineYUV>(m_pD3DRender->GetDevice());
    m_yuvPipeline->Initialize(
        { m_pStagingTexture.Get() },
        m_quadVertexShader.Get(),
        pixelShaderY.Get(),
        pixelShaderUV.Get(),
        m_yuvTexture.Get(),
        paramBuffer.Get()
    );

    m_pStagingTexture = m_yuvTexture;
    m_yuvOutputEnabled = true;

    Info(
        "YUV output pipeline created (fusedCompute=%s, cachedYuvUav=%s, format=%s)\n",
        m_fusedYuvComputeShader ? "enabled" : "disabled",
        m_yuvTextureHasUav ? "yes" : "no",
        m_yuvFormat == DXGI_FORMAT_P010 ? "P010" : "NV12"
    );

    return true;
}

void FrameRender::SetViewParams(
    vr::HmdRect2_t projLeft,
    vr::HmdMatrix34_t eyeToHeadLeft,
    vr::HmdRect2_t projRight,
    vr::HmdMatrix34_t eyeToHeadRight
) {
    m_viewProj[0] = projLeft;
    m_eyeToHead[0] = eyeToHeadLeft;
    m_viewProj[1] = projRight;
    m_eyeToHead[1] = eyeToHeadRight;
}

bool FrameRender::ComposeFrame(
    uint32_t slotIndex,
    ID3D11Texture2D* pTexture[][2],
    ID3D11ShaderResourceView* pSrvs[][2],
    vr::VRTextureBounds_t bounds[][2],
    vr::HmdMatrix34_t poses[],
    int layerCount,
    bool recentering,
    const std::string& message,
    const std::string& debugText
) {
    if (!m_initialized || slotIndex >= RING_SIZE) {
        return false;
    }

    CD3DRender::ScopedContextLock contextLock(m_pD3DRender.get());
    ID3D11DeviceContext* context = m_pD3DRender->GetContext();

    // Set render target for the active ring slot
    context->OMSetRenderTargets(1, m_compositionRTVs[slotIndex].GetAddressOf(), NULL);
    context->OMSetDepthStencilState(m_depthStencilState.Get(), 0);

    // Overlay recentering texture on top of all layers.
    int recenterLayer = -1;
    if (recentering) {
        recenterLayer = layerCount;
        layerCount++;
    }

    // Set up our projection, HMD, and HMD-to-eye transforms once
    const auto nearZ = 0.001f;
    const auto farZ = 1.0f;
    DirectX::XMMATRIX projectionMatL = DirectX::XMMatrixPerspectiveOffCenterRH(
        m_viewProj[0].vTopLeft.v[0] * nearZ,
        m_viewProj[0].vBottomRight.v[0] * nearZ,
        -m_viewProj[0].vTopLeft.v[1] * nearZ,
        -m_viewProj[0].vBottomRight.v[1] * nearZ,
        nearZ,
        farZ
    );
    DirectX::XMMATRIX projectionMatR = DirectX::XMMatrixPerspectiveOffCenterRH(
        m_viewProj[1].vTopLeft.v[0] * nearZ,
        m_viewProj[1].vBottomRight.v[0] * nearZ,
        -m_viewProj[1].vTopLeft.v[1] * nearZ,
        -m_viewProj[1].vBottomRight.v[1] * nearZ,
        nearZ,
        farZ
    );
    DirectX::XMMATRIX hmdToEyeMatL
        = DirectX::XMMatrixInverse(nullptr, HmdMatrix_AsDxMatPosOnly(m_eyeToHead[0]));
    DirectX::XMMATRIX hmdToEyeMatR
        = DirectX::XMMatrixInverse(nullptr, HmdMatrix_AsDxMatPosOnly(m_eyeToHead[1]));
    DirectX::XMMATRIX identityMat = DirectX::XMLoadFloat4x4(&_identityMat);
    DirectX::XMMATRIX hmdPoseForTargetTs = (layerCount > 0 && recenterLayer != 0)
        ? HmdMatrix_AsDxMatOrientOnly(poses[0])
        : identityMat;

    bool needsClear = true;

    const auto depth = 700.0f;
    const auto m = 1.0f;
    const DirectX::XMVECTORF32 vertsL_VF32[4]
        = { { { { -1.0f * -m_viewProj[0].vTopLeft.v[0] * depth * m,
                  1.0f * -m_viewProj[0].vTopLeft.v[1] * depth * m,
                  -depth,
                  1.0f } } },
            { { { 1.0f * m_viewProj[0].vBottomRight.v[0] * depth * m,
                  -1.0f * m_viewProj[0].vBottomRight.v[1] * depth * m,
                  -depth,
                  1.0f } } },
            { { { 1.0f * m_viewProj[0].vBottomRight.v[0] * depth * m,
                  1.0f * -m_viewProj[0].vTopLeft.v[1] * depth * m,
                  -depth,
                  1.0f } } },
            { { { -1.0f * -m_viewProj[0].vTopLeft.v[0] * depth * m,
                  -1.0f * m_viewProj[0].vBottomRight.v[1] * depth * m,
                  -depth,
                  1.0f } } } };

    const DirectX::XMVECTORF32 vertsR_VF32[4]
        = { { { { -1.0f * -m_viewProj[1].vTopLeft.v[0] * depth * m,
                  1.0f * -m_viewProj[1].vTopLeft.v[1] * depth * m,
                  -depth,
                  1.0f } } },
            { { { 1.0f * m_viewProj[1].vBottomRight.v[0] * depth * m,
                  -1.0f * m_viewProj[1].vBottomRight.v[1] * depth * m,
                  -depth,
                  1.0f } } },
            { { { 1.0f * m_viewProj[1].vBottomRight.v[0] * depth * m,
                  1.0f * -m_viewProj[1].vTopLeft.v[1] * depth * m,
                  -depth,
                  1.0f } } },
            { { { -1.0f * -m_viewProj[1].vTopLeft.v[0] * depth * m,
                  -1.0f * m_viewProj[1].vBottomRight.v[1] * depth * m,
                  -depth,
                  1.0f } } } };

    // Bind static composition pipeline state once per frame instead of per layer
    context->IASetInputLayout(m_pVertexLayout.Get());
    UINT stride = sizeof(SimpleVertex);
    UINT offset = 0;
    context->IASetVertexBuffers(0, 1, m_pVertexBuffer.GetAddressOf(), &stride, &offset);
    context->IASetIndexBuffer(m_pIndexBuffer.Get(), DXGI_FORMAT_R16_UINT, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->PSSetConstantBuffers(0, 1, m_pFrameRenderCBuffer.GetAddressOf());
    context->VSSetShader(m_pVertexShader.Get(), nullptr, 0);
    context->PSSetShader(m_pPixelShader.Get(), nullptr, 0);
    context->PSSetSamplers(0, 1, m_pSamplerLinear.GetAddressOf());

    for (int i = 0; i < layerCount; i++) {
        ID3D11Texture2D* textures[2];
        ID3D11ShaderResourceView* cachedSrvs[2] = { nullptr, nullptr };
        vr::VRTextureBounds_t bound[2];

        if (i == recenterLayer) {
            textures[0] = (ID3D11Texture2D*)m_recenterTexture.Get();
            textures[1] = (ID3D11Texture2D*)m_recenterTexture.Get();
            cachedSrvs[0] = m_recenterResourceView.Get();
            cachedSrvs[1] = m_recenterResourceView.Get();
            bound[0].uMin = bound[0].vMin = bound[1].uMin = bound[1].vMin = 0.0f;
            bound[0].uMax = bound[0].vMax = bound[1].uMax = bound[1].vMax = 1.0f;
        } else {
            textures[0] = pTexture[i][0];
            textures[1] = pTexture[i][1];
            if (pSrvs != nullptr) {
                cachedSrvs[0] = pSrvs[i][0];
                cachedSrvs[1] = pSrvs[i][1];
            }
            bound[0] = bounds[i][0];
            bound[1] = bounds[i][1];
        }
        if (textures[0] == NULL || textures[1] == NULL) {
            Debug(
                "Ignore NULL layer. layer=%d/%d%s%s\n",
                i,
                layerCount,
                recentering ? L" (recentering)" : L"",
                !message.empty() ? L" (message)" : L""
            );
            continue;
        }

        D3D11_TEXTURE2D_DESC srcDesc;
        textures[0]->GetDesc(&srcDesc);

        ComPtr<ID3D11ShaderResourceView> fallbackSrv[2];
        ID3D11ShaderResourceView* shaderResourceView[2] = { cachedSrvs[0], cachedSrvs[1] };

        if (shaderResourceView[0] == nullptr || shaderResourceView[1] == nullptr) {
            D3D11_SHADER_RESOURCE_VIEW_DESC SRVDesc = {};
            SRVDesc.Format = srcDesc.Format;
            SRVDesc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
            SRVDesc.Texture2D.MostDetailedMip = 0;
            SRVDesc.Texture2D.MipLevels = 1;

            if (shaderResourceView[0] == nullptr) {
                HRESULT hr = m_pD3DRender->GetDevice()->CreateShaderResourceView(
                    textures[0], &SRVDesc, fallbackSrv[0].ReleaseAndGetAddressOf()
                );
                if (FAILED(hr)) {
                    Error("CreateShaderResourceView %p %ls\n", hr, GetErrorStr(hr).c_str());
                    ID3D11RenderTargetView* nullRtv = nullptr;
                    context->OMSetRenderTargets(1, &nullRtv, nullptr);
                    return false;
                }
                shaderResourceView[0] = fallbackSrv[0].Get();
            }
            if (shaderResourceView[1] == nullptr) {
                HRESULT hr = m_pD3DRender->GetDevice()->CreateShaderResourceView(
                    textures[1], &SRVDesc, fallbackSrv[1].ReleaseAndGetAddressOf()
                );
                if (FAILED(hr)) {
                    Error("CreateShaderResourceView %p %ls\n", hr, GetErrorStr(hr).c_str());
                    ID3D11RenderTargetView* nullRtv = nullptr;
                    context->OMSetRenderTargets(1, &nullRtv, nullptr);
                    return false;
                }
                shaderResourceView[1] = fallbackSrv[1].Get();
            }
        }

        //
        // Update uv-coordinates in vertex buffer according to bounds.
        //

        DirectX::XMMATRIX framePose
            = (i == recenterLayer) ? identityMat : HmdMatrix_AsDxMatOrientOnly(poses[i]);
        DirectX::XMMATRIX framePoseInv = DirectX::XMMatrixInverse(nullptr, framePose);

        DirectX::XMMATRIX viewMatDiff
            = DirectX::XMMatrixInverse(nullptr, hmdPoseForTargetTs * framePoseInv);

        DirectX::XMMATRIX transformMatL = viewMatDiff * hmdToEyeMatL * projectionMatL;
        DirectX::XMMATRIX transformMatR = viewMatDiff * hmdToEyeMatR * projectionMatR;

        if (i == recenterLayer) {
            transformMatL = identityMat;
            transformMatR = identityMat;
        }

        DirectX::XMFLOAT4 vertsL[4];
        DirectX::XMFLOAT4 vertsR[4];

        for (int v = 0; v < 4; v++) {
            DirectX::XMStoreFloat4(
                &vertsL[v], DirectX::XMVector3Transform(vertsL_VF32[v], transformMatL)
            );
            DirectX::XMStoreFloat4(
                &vertsR[v], DirectX::XMVector3Transform(vertsR_VF32[v], transformMatR)
            );
        }

        // Skip ClearRenderTargetView when opaque layer 0 covers both eye viewports completely.
        if (needsClear) {
            bool layer0FullCoverage = (i == 0)
                && QuadCoversEyeViewport(vertsL, m_viewportL.Width, m_viewportL.Height)
                && QuadCoversEyeViewport(vertsR, m_viewportR.Width, m_viewportR.Height);
            if (!layer0FullCoverage) {
                context->ClearRenderTargetView(
                    m_compositionRTVs[slotIndex].Get(), DirectX::Colors::MidnightBlue
                );
            }
            needsClear = false;
        }

        if (i == 0) {
            context->OMSetBlendState(m_pBlendStateFirst.Get(), NULL, 0xffffffff);
        } else {
            context->OMSetBlendState(m_pBlendState.Get(), NULL, 0xffffffff);
        }

        uint32_t inputColorAdjust = 0;
        if (Settings_Instance()->m_enableHdr) {
            if (srcDesc.Format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
                || srcDesc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
                || srcDesc.Format == DXGI_FORMAT_B8G8R8X8_UNORM_SRGB) {
                inputColorAdjust = 1; // do sRGB manually
            }
            if (Settings_Instance()->m_forceHdrSrgbCorrection) {
                inputColorAdjust = 1;
            }
            if (Settings_Instance()->m_clampHdrExtendedRange) {
                inputColorAdjust |= 0x10; // Clamp values to 0.0 to 1.0
            }
        } else {
            if (srcDesc.Format != DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
                && srcDesc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
                && srcDesc.Format != DXGI_FORMAT_B8G8R8X8_UNORM_SRGB) {
                inputColorAdjust = 2; // undo sRGB?

                if (Settings_Instance()->m_forceHdrSrgbCorrection) {
                    inputColorAdjust = 0;
                }
            }

            if (Settings_Instance()->m_clampHdrExtendedRange) {
                inputColorAdjust |= 0x10; // Clamp values to 0.0 to 1.0
            }
        }

        // We discard the z value because we never want any clipping,
        // but we do want the w value for perspective correction.
        SimpleVertex vertices[] = {
            // Left View
            { DirectX::XMFLOAT4(vertsL[0].x, vertsL[0].y, 0.5, vertsL[0].w),
              DirectX::XMFLOAT2(bound[0].uMin, bound[0].vMax),
              0 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsL[1].x, vertsL[1].y, 0.5, vertsL[1].w),
              DirectX::XMFLOAT2(bound[0].uMax, bound[0].vMin),
              0 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsL[2].x, vertsL[2].y, 0.5, vertsL[2].w),
              DirectX::XMFLOAT2(bound[0].uMax, bound[0].vMax),
              0 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsL[3].x, vertsL[3].y, 0.5, vertsL[3].w),
              DirectX::XMFLOAT2(bound[0].uMin, bound[0].vMin),
              0 + (inputColorAdjust * 2) },
            // Right View
            { DirectX::XMFLOAT4(vertsR[0].x, vertsR[0].y, 0.5, vertsR[0].w),
              DirectX::XMFLOAT2(bound[1].uMin, bound[1].vMax),
              1 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsR[1].x, vertsR[1].y, 0.5, vertsR[1].w),
              DirectX::XMFLOAT2(bound[1].uMax, bound[1].vMin),
              1 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsR[2].x, vertsR[2].y, 0.5, vertsR[2].w),
              DirectX::XMFLOAT2(bound[1].uMax, bound[1].vMax),
              1 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsR[3].x, vertsR[3].y, 0.5, vertsR[3].w),
              DirectX::XMFLOAT2(bound[1].uMin, bound[1].vMin),
              1 + (inputColorAdjust * 2) },
        };

        D3D11_MAPPED_SUBRESOURCE mapped = { 0 };
        HRESULT hr = context->Map(m_pVertexBuffer.Get(), 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped);
        if (FAILED(hr)) {
            Error("Map %p %ls\n", hr, GetErrorStr(hr).c_str());
            ID3D11RenderTargetView* nullRtv = nullptr;
            context->OMSetRenderTargets(1, &nullRtv, nullptr);
            return false;
        }
        memcpy(mapped.pData, vertices, sizeof(vertices));
        context->Unmap(m_pVertexBuffer.Get(), 0);

        context->PSSetShaderResources(0, 2, shaderResourceView);

        // Left eye
        context->RSSetViewports(1, &m_viewportL);
        context->RSSetScissorRects(1, &m_scissorL);
        context->DrawIndexed(VERTEX_INDEX_COUNT / 2, 0, 0);

        // Right eye
        context->RSSetViewports(1, &m_viewportR);
        context->RSSetScissorRects(1, &m_scissorR);
        context->DrawIndexed(VERTEX_INDEX_COUNT / 2, (VERTEX_INDEX_COUNT / 2), 0);
    }

    if (needsClear) {
        context->ClearRenderTargetView(
            m_compositionRTVs[slotIndex].Get(), DirectX::Colors::MidnightBlue
        );
    }

    // Restore full viewport/scissor rect and unbind SRVs + RTV to prevent hazards on post-process
    context->RSSetViewports(1, &m_viewport);
    context->RSSetScissorRects(1, &m_scissor);
    ID3D11ShaderResourceView* nullSrvs[2] = { nullptr, nullptr };
    context->PSSetShaderResources(0, 2, nullSrvs);
    ID3D11RenderTargetView* nullRtv = nullptr;
    context->OMSetRenderTargets(1, &nullRtv, nullptr);

    return true;
}

ID3D11ShaderResourceView*
FrameRender::RenderRgbaPostProcess(uint32_t slotIndex, uint64_t targetTimestampNs) {
    ID3D11ShaderResourceView* currentSrv = m_compositionSRVs[slotIndex].Get();

    if (enableColorCorrection && m_colorCorrectionPipeline) {
        m_colorCorrectionPipeline->Render(nullptr, currentSrv);
        currentSrv = m_colorCorrectedSRV.Get();
    }

    if (enableFFE && m_ffr) {
        m_ffr->Render(targetTimestampNs, currentSrv);
        currentSrv = m_ffrOutputSRV.Get();
    }

    return currentSrv;
}

bool FrameRender::DispatchFusedYuvCompute(
    ID3D11ShaderResourceView* inputSrv,
    ID3D11UnorderedAccessView* uavY,
    ID3D11UnorderedAccessView* uavUV,
    uint64_t targetTimestampNs
) {
    if (!m_fusedYuvComputeShader || !m_fusedParamsBuffer || !m_fusedSamplerLinear || !inputSrv
        || !uavY || !uavUV) {
        return false;
    }

    ID3D11DeviceContext* context = m_pD3DRender->GetContext();

    if (enableFFE) {
        auto fovVars = FFR::ResolveAndReportFoveationVars(targetTimestampNs);
        m_fusedParams.centerShiftLeftX = fovVars.centerShiftLeftX;
        m_fusedParams.centerShiftLeftY = fovVars.centerShiftLeftY;
        m_fusedParams.centerShiftRightX = fovVars.centerShiftRightX;
        m_fusedParams.centerShiftRightY = fovVars.centerShiftRightY;
        context->UpdateSubresource(m_fusedParamsBuffer.Get(), 0, nullptr, &m_fusedParams, 0, 0);
    }

    ID3D11UnorderedAccessView* uavs[2] = { uavY, uavUV };
    context->CSSetShader(m_fusedYuvComputeShader.Get(), nullptr, 0);
    context->CSSetConstantBuffers(0, 1, m_fusedParamsBuffer.GetAddressOf());
    context->CSSetSamplers(0, 1, m_fusedSamplerLinear.GetAddressOf());
    context->CSSetShaderResources(0, 1, &inputSrv);
    context->CSSetUnorderedAccessViews(0, 2, uavs, nullptr);

    const UINT groupsX = (m_fusedParams.encodedWidth + 15) / 16;
    const UINT groupsY = (m_fusedParams.encodedHeight + 15) / 16;
    context->Dispatch(groupsX, groupsY, 1);

    // Unbind compute resources so subsequent encoder/composition passes see no hazards
    ID3D11UnorderedAccessView* nullUavs[2] = { nullptr, nullptr };
    ID3D11ShaderResourceView* nullSrv = nullptr;
    context->CSSetUnorderedAccessViews(0, 2, nullUavs, nullptr);
    context->CSSetShaderResources(0, 1, &nullSrv);
    context->CSSetShader(nullptr, nullptr, 0);

    return true;
}

bool FrameRender::GetOrCreateExternalYuvUavs(
    ID3D11Texture2D* targetTex,
    DXGI_FORMAT format,
    ID3D11UnorderedAccessView** outUavY,
    ID3D11UnorderedAccessView** outUavUV
) {
    auto it = m_externalYuvUavs.find(targetTex);
    if (it != m_externalYuvUavs.end()) {
        *outUavY = it->second.uavY.Get();
        *outUavUV = it->second.uavUV.Get();
        return (*outUavY != nullptr && *outUavUV != nullptr);
    }

    // Cap cache size in case an encoder pool cycles unexpected addresses
    if (m_externalYuvUavs.size() >= 32) {
        m_externalYuvUavs.clear();
    }

    const DXGI_FORMAT yFormat
        = (format == DXGI_FORMAT_NV12) ? DXGI_FORMAT_R8_UNORM : DXGI_FORMAT_R16_UNORM;
    const DXGI_FORMAT uvFormat
        = (format == DXGI_FORMAT_NV12) ? DXGI_FORMAT_R8G8_UNORM : DXGI_FORMAT_R16G16_UNORM;

    D3D11_UNORDERED_ACCESS_VIEW_DESC uavDescY = {};
    uavDescY.Format = yFormat;
    uavDescY.ViewDimension = D3D11_UAV_DIMENSION_TEXTURE2D;
    uavDescY.Texture2D.MipSlice = 0;

    D3D11_UNORDERED_ACCESS_VIEW_DESC uavDescUV = {};
    uavDescUV.Format = uvFormat;
    uavDescUV.ViewDimension = D3D11_UAV_DIMENSION_TEXTURE2D;
    uavDescUV.Texture2D.MipSlice = 0;

    ExternalYuvUavPair pair;
    HRESULT hrY
        = m_pD3DRender->GetDevice()->CreateUnorderedAccessView(targetTex, &uavDescY, &pair.uavY);
    HRESULT hrUV
        = m_pD3DRender->GetDevice()->CreateUnorderedAccessView(targetTex, &uavDescUV, &pair.uavUV);
    if (FAILED(hrY) || FAILED(hrUV)) {
        return false;
    }

    *outUavY = pair.uavY.Get();
    *outUavUV = pair.uavUV.Get();
    m_externalYuvUavs.emplace(targetTex, std::move(pair));
    return true;
}

bool FrameRender::GetOrCreateExternalYuvRtvs(
    ID3D11Texture2D* targetTex,
    DXGI_FORMAT format,
    ID3D11RenderTargetView** outRtvY,
    ID3D11RenderTargetView** outRtvUV
) {
    auto it = m_externalYuvRtvs.find(targetTex);
    if (it != m_externalYuvRtvs.end()) {
        *outRtvY = it->second.rtvY.Get();
        *outRtvUV = it->second.rtvUV.Get();
        return (*outRtvY != nullptr && *outRtvUV != nullptr);
    }

    if (m_externalYuvRtvs.size() >= 32) {
        m_externalYuvRtvs.clear();
    }

    const DXGI_FORMAT yFormat
        = (format == DXGI_FORMAT_NV12) ? DXGI_FORMAT_R8_UNORM : DXGI_FORMAT_R16_UNORM;
    const DXGI_FORMAT uvFormat
        = (format == DXGI_FORMAT_NV12) ? DXGI_FORMAT_R8G8_UNORM : DXGI_FORMAT_R16G16_UNORM;

    D3D11_RENDER_TARGET_VIEW_DESC rtvDescY = {};
    rtvDescY.Format = yFormat;
    rtvDescY.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
    rtvDescY.Texture2D.MipSlice = 0;

    D3D11_RENDER_TARGET_VIEW_DESC rtvDescUV = {};
    rtvDescUV.Format = uvFormat;
    rtvDescUV.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
    rtvDescUV.Texture2D.MipSlice = 0;

    ExternalYuvRtvPair pair;
    HRESULT hrY
        = m_pD3DRender->GetDevice()->CreateRenderTargetView(targetTex, &rtvDescY, &pair.rtvY);
    HRESULT hrUV
        = m_pD3DRender->GetDevice()->CreateRenderTargetView(targetTex, &rtvDescUV, &pair.rtvUV);
    if (FAILED(hrY) || FAILED(hrUV)) {
        return false;
    }

    *outRtvY = pair.rtvY.Get();
    *outRtvUV = pair.rtvUV.Get();
    m_externalYuvRtvs.emplace(targetTex, std::move(pair));
    return true;
}

ID3D11Texture2D* FrameRender::PostProcessFrame(
    uint32_t slotIndex,
    uint64_t targetTimestampNs,
    ID3D11Texture2D* preferredYuvTarget,
    bool clearExternalViewCache
) {
    if (!m_initialized || slotIndex >= RING_SIZE) {
        return nullptr;
    }

    CD3DRender::ScopedContextLock contextLock(m_pD3DRender.get());
    ID3D11DeviceContext* context = m_pD3DRender->GetContext();

    if (clearExternalViewCache) {
        ClearExternalYuvViewCache();
    }

    if (m_yuvOutputEnabled) {
        uint32_t encWidth = 0;
        uint32_t encHeight = 0;
        GetEncodingResolution(&encWidth, &encHeight);

        if (preferredYuvTarget != nullptr) {
            D3D11_TEXTURE2D_DESC dstDesc = {};
            preferredYuvTarget->GetDesc(&dstDesc);
            const bool compatibleTarget = (dstDesc.ArraySize == 1)
                && (dstDesc.Format == m_yuvFormat) && (dstDesc.Width >= encWidth)
                && (dstDesc.Height >= encHeight);

            if (compatibleTarget) {
                // Path 1: Direct UAV fused compute write into native encoder surface (zero copy)
                if ((dstDesc.BindFlags & D3D11_BIND_UNORDERED_ACCESS) != 0
                    && m_fusedYuvComputeShader) {
                    ID3D11UnorderedAccessView* uavY = nullptr;
                    ID3D11UnorderedAccessView* uavUV = nullptr;
                    if (GetOrCreateExternalYuvUavs(preferredYuvTarget, m_yuvFormat, &uavY, &uavUV)
                        && DispatchFusedYuvCompute(
                            m_compositionSRVs[slotIndex].Get(), uavY, uavUV, targetTimestampNs
                        )) {
                        context->Flush();
                        return preferredYuvTarget;
                    }
                }

                // Path 2: Direct RTV write into native encoder surface (zero copy)
                if ((dstDesc.BindFlags & D3D11_BIND_RENDER_TARGET) != 0 && m_yuvPipeline) {
                    ID3D11RenderTargetView* rtvY = nullptr;
                    ID3D11RenderTargetView* rtvUV = nullptr;
                    if (GetOrCreateExternalYuvRtvs(
                            preferredYuvTarget, m_yuvFormat, &rtvY, &rtvUV
                        )) {
                        ID3D11ShaderResourceView* yuvInputSrv
                            = RenderRgbaPostProcess(slotIndex, targetTimestampNs);
                        m_yuvPipeline->Render(context, yuvInputSrv, rtvY, rtvUV);
                        context->Flush();
                        return preferredYuvTarget;
                    }
                }
            }
        }

        // Path 3: Render into cached intermediate YUV texture (fused compute if UAV-capable, else
        // RTV)
        if (m_fusedYuvComputeShader && m_yuvTextureHasUav) {
            DispatchFusedYuvCompute(
                m_compositionSRVs[slotIndex].Get(),
                m_yuvUavY.Get(),
                m_yuvUavUV.Get(),
                targetTimestampNs
            );
        } else if (m_yuvPipeline) {
            ID3D11ShaderResourceView* yuvInputSrv
                = RenderRgbaPostProcess(slotIndex, targetTimestampNs);
            m_yuvPipeline->Render(context, yuvInputSrv);
        }

        // If the caller will copy m_yuvTexture -> preferredYuvTarget, let the caller issue the
        // single Flush() after the copy; otherwise flush once here.
        if (preferredYuvTarget == nullptr) {
            context->Flush();
        }
        return m_yuvTexture.Get();
    }

    // Non-YUV path (NVENC / AMF / SW SDR RGBA)
    if (!enableColorCorrection && !enableFFE) {
        context->Flush();
        return m_compositionTextures[slotIndex].Get();
    }

    RenderRgbaPostProcess(slotIndex, targetTimestampNs);
    context->Flush();
    if (enableFFE && m_ffr) {
        return m_ffr->GetOutputTexture();
    }
    return m_colorCorrectedTexture.Get();
}

bool FrameRender::RenderFrame(
    ID3D11Texture2D* pTexture[][2],
    vr::VRTextureBounds_t bounds[][2],
    vr::HmdMatrix34_t poses[],
    int layerCount,
    bool recentering,
    uint64_t targetTimestampNs,
    const std::string& message,
    const std::string& debugText
) {
    if (!ComposeFrame(
            0, pTexture, nullptr, bounds, poses, layerCount, recentering, message, debugText
        )) {
        return false;
    }
    ID3D11Texture2D* outTex = PostProcessFrame(0, targetTimestampNs, nullptr, false);
    if (outTex) {
        m_pStagingTexture = outTex;
    }
    return outTex != nullptr;
}

ComPtr<ID3D11Texture2D> FrameRender::GetTexture() { return m_pStagingTexture; }

void FrameRender::GetEncodingResolution(uint32_t* width, uint32_t* height) {
    if (enableFFE) {
        m_ffr->GetOptimizedResolution(width, height);
    } else {
        *width = Settings_Instance()->m_renderWidth;
        *height = Settings_Instance()->m_renderHeight;
    }
}

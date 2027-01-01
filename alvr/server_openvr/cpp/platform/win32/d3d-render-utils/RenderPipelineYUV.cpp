#include "RenderPipelineYUV.h"

using namespace std::string_literals;

namespace d3d_render_utils {

RenderPipelineYUV::RenderPipelineYUV(ID3D11Device* device) {
    mDevice = device;
    mDevice->GetImmediateContext(&mImmediateContext);
}

void RenderPipelineYUV::Initialize(
    std::vector<ID3D11Texture2D*> inputTextures,
    ID3D11VertexShader* quadVertexShader,
    ID3D11PixelShader* pixelShaderY,
    ID3D11PixelShader* pixelShaderUV,
    ID3D11Texture2D* renderTarget,
    ID3D11Buffer* shaderBuffer
) {
    mInputTextureViews.clear();
    for (auto tex : inputTextures) {
        Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> resourceView;
        OK_OR_THROW(
            mDevice->CreateShaderResourceView(tex, nullptr, &resourceView),
            "Failed to create input texture resource view."
        );
        mInputTextureViews.push_back(std::move(resourceView));
    }

    D3D11_SAMPLER_DESC samplerDesc = {};
    samplerDesc.Filter = D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
    samplerDesc.AddressU = D3D11_TEXTURE_ADDRESS_CLAMP;
    samplerDesc.AddressV = D3D11_TEXTURE_ADDRESS_CLAMP;
    samplerDesc.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
    samplerDesc.ComparisonFunc = D3D11_COMPARISON_NEVER;
    samplerDesc.MinLOD = 0;
    samplerDesc.MaxLOD = D3D11_FLOAT32_MAX;
    OK_OR_THROW(
        mDevice->CreateSamplerState(&samplerDesc, &mSamplerLinear),
        "Failed to create sampler state."
    );

    D3D11_TEXTURE2D_DESC renderTargetDesc;
    renderTarget->GetDesc(&renderTargetDesc);

    DXGI_FORMAT uvFormat = renderTargetDesc.Format == DXGI_FORMAT_NV12 ? DXGI_FORMAT_R8G8_UNORM
                                                                       : DXGI_FORMAT_R16G16_UNORM;
    DXGI_FORMAT yFormat = renderTargetDesc.Format == DXGI_FORMAT_NV12 ? DXGI_FORMAT_R8_UNORM
                                                                      : DXGI_FORMAT_R16_UNORM;

    // Create SRV for luminance (Y) plane
    D3D11_SHADER_RESOURCE_VIEW_DESC srvDescY = {};
    srvDescY.Format = yFormat;
    srvDescY.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
    srvDescY.Texture2D.MostDetailedMip = 0;
    srvDescY.Texture2D.MipLevels = 1;
    OK_OR_THROW(
        mDevice->CreateShaderResourceView(renderTarget, &srvDescY, &mRenderTargetResourceViewY),
        "Failed to create render target resource view."
    );

    // Create SRV for chrominance (UV) planes
    D3D11_SHADER_RESOURCE_VIEW_DESC srvDescUV = {};
    srvDescUV.Format = uvFormat;
    srvDescUV.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
    srvDescUV.Texture2D.MostDetailedMip = 0;
    srvDescUV.Texture2D.MipLevels = 1;
    OK_OR_THROW(
        mDevice->CreateShaderResourceView(renderTarget, &srvDescUV, &mRenderTargetResourceViewUV),
        "Failed to create render target resource view."
    );

    // Create luminance (Y) render target view
    D3D11_RENDER_TARGET_VIEW_DESC rtvDescLuminance = {};
    rtvDescLuminance.Format = yFormat;
    rtvDescLuminance.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
    rtvDescLuminance.Texture2D.MipSlice = 0;
    OK_OR_THROW(
        mDevice->CreateRenderTargetView(renderTarget, &rtvDescLuminance, &mRenderTargetViewY),
        "Failed to create ID3D11RenderTargetView."
    );

    // Create chrominance (UV) render target view
    D3D11_RENDER_TARGET_VIEW_DESC rtvDescChrominance = {};
    rtvDescChrominance.Format = uvFormat;
    rtvDescChrominance.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
    rtvDescChrominance.Texture2D.MipSlice = 0;
    OK_OR_THROW(
        mDevice->CreateRenderTargetView(renderTarget, &rtvDescChrominance, &mRenderTargetViewUV),
        "Failed to create ID3D11RenderTargetView."
    );

    mViewportY.Width = (FLOAT)renderTargetDesc.Width;
    mViewportY.Height = (FLOAT)renderTargetDesc.Height;
    mViewportY.MinDepth = 0.0f;
    mViewportY.MaxDepth = 1.0f;
    mViewportY.TopLeftX = 0.0f;
    mViewportY.TopLeftY = 0.0f;

    mViewportUV.Width = (FLOAT)(renderTargetDesc.Width / 2);
    mViewportUV.Height = (FLOAT)(renderTargetDesc.Height / 2);
    mViewportUV.MinDepth = 0.0f;
    mViewportUV.MaxDepth = 1.0f;
    mViewportUV.TopLeftX = 0.0f;
    mViewportUV.TopLeftY = 0.0f;

    mGenerateMipmaps = renderTargetDesc.MipLevels != 1;

    mShaderBuffer = shaderBuffer;
    mVertexShader = quadVertexShader;
    mPixelShaderY = pixelShaderY;
    mPixelShaderUV = pixelShaderUV;
}

void RenderPipelineYUV::Initialize(
    std::vector<ID3D11Texture2D*> inputTextures,
    ID3D11VertexShader* quadVertexShader,
    std::vector<uint8_t>& pixelShaderYCSO,
    std::vector<uint8_t>& pixelShaderUVCSO,
    ID3D11Texture2D* renderTarget,
    ID3D11Buffer* shaderBuffer
) {
    Microsoft::WRL::ComPtr<ID3D11PixelShader> pixelShaderY;
    pixelShaderY.Attach(CreatePixelShader(mDevice.Get(), pixelShaderYCSO));
    Microsoft::WRL::ComPtr<ID3D11PixelShader> pixelShaderUV;
    pixelShaderUV.Attach(CreatePixelShader(mDevice.Get(), pixelShaderUVCSO));
    Initialize(
        inputTextures,
        quadVertexShader,
        pixelShaderY.Get(),
        pixelShaderUV.Get(),
        renderTarget,
        shaderBuffer
    );
}

void RenderPipelineYUV::Render(
    ID3D11DeviceContext* otherContext,
    ID3D11ShaderResourceView* inputSrvOverride,
    ID3D11RenderTargetView* overrideRtvY,
    ID3D11RenderTargetView* overrideRtvUV
) {
    ID3D11DeviceContext* context = otherContext != nullptr ? otherContext : mImmediateContext.Get();

    // Bind Pass 1 RTV BEFORE binding input SRVs so D3D11 unbinds the previous pass's RTV
    // (composition / color-correction / FFR output). Calling PSSetShaderResources while the
    // input texture is still bound as an active RTV triggers D3D11 hazard prevention, which
    // silently forces PS SRV slot 0 to NULL and produces an all-black YUV frame.
    ID3D11RenderTargetView* rtvY
        = overrideRtvY != nullptr ? overrideRtvY : mRenderTargetViewY.Get();
    context->OMSetRenderTargets(1, &rtvY, nullptr);
    context->OMSetBlendState(nullptr, nullptr, 0xffffffff);

    if (mShaderBuffer != nullptr) {
        context->PSSetConstantBuffers(0, 1, mShaderBuffer.GetAddressOf());
    }

    UINT numInputViews = 0;
    if (inputSrvOverride != nullptr) {
        numInputViews = 1;
        context->PSSetShaderResources(0, 1, &inputSrvOverride);
    } else if (!mInputTextureViews.empty()) {
        std::vector<ID3D11ShaderResourceView*> inputTextureViewPtrs;
        inputTextureViewPtrs.reserve(mInputTextureViews.size());
        for (const auto& texView : mInputTextureViews) {
            inputTextureViewPtrs.push_back(texView.Get());
        }
        numInputViews = (UINT)inputTextureViewPtrs.size();
        context->PSSetShaderResources(0, numInputViews, inputTextureViewPtrs.data());
    }
    context->PSSetSamplers(0, 1, mSamplerLinear.GetAddressOf());

    context->VSSetShader(mVertexShader.Get(), nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);

    // Pass 1: Full-resolution luminance (Y) plane (rtvY already bound above)
    context->RSSetViewports(1, &mViewportY);
    context->PSSetShader(mPixelShaderY.Get(), nullptr, 0);
    context->Draw(4, 0);

    // Pass 2: Half-resolution chrominance (UV) plane
    ID3D11RenderTargetView* rtvUV
        = overrideRtvUV != nullptr ? overrideRtvUV : mRenderTargetViewUV.Get();
    context->OMSetRenderTargets(1, &rtvUV, nullptr);
    context->RSSetViewports(1, &mViewportUV);
    context->PSSetShader(mPixelShaderUV.Get(), nullptr, 0);
    context->Draw(4, 0);

    // Unbind YUV RTV and input SRVs so encoder copies and the next frame's composition pass
    // start with clean D3D11 resource state.
    ID3D11RenderTargetView* nullRtv = nullptr;
    context->OMSetRenderTargets(1, &nullRtv, nullptr);
    if (numInputViews > 0) {
        std::vector<ID3D11ShaderResourceView*> nullSrvs(numInputViews, nullptr);
        context->PSSetShaderResources(0, numInputViews, nullSrvs.data());
    }

    if (mGenerateMipmaps && overrideRtvY == nullptr && overrideRtvUV == nullptr) {
        context->GenerateMips(mRenderTargetResourceViewY.Get());
        context->GenerateMips(mRenderTargetResourceViewUV.Get());
    }
}

}

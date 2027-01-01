#pragma once

#include "d3d-render-utils/RenderPipeline.h"

class FFR {
public:
    struct FoveationVars {
        uint32_t targetEyeWidth;
        uint32_t targetEyeHeight;
        uint32_t optimizedEyeWidth;
        uint32_t optimizedEyeHeight;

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
        float padding[2];
    };

    static FoveationVars CalculateFoveationVars();
    static FoveationVars ResolveAndReportFoveationVars(uint64_t targetTimestampNs);

    FFR(ID3D11Device* device);
    void Initialize(ID3D11Texture2D* compositionTexture);
    void Render(uint64_t targetTimestampNs, ID3D11ShaderResourceView* inputSrvOverride = nullptr);
    void GetOptimizedResolution(uint32_t* width, uint32_t* height);
    ID3D11Texture2D* GetOutputTexture();

private:
    Microsoft::WRL::ComPtr<ID3D11Device> mDevice;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> mImmediateContext;
    Microsoft::WRL::ComPtr<ID3D11Buffer> mFoveatedRenderingBuffer;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> mOptimizedTexture;
    Microsoft::WRL::ComPtr<ID3D11VertexShader> mQuadVertexShader;

    std::vector<d3d_render_utils::RenderPipeline> mPipelines;
};

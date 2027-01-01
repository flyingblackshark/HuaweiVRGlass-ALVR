cbuffer YUVParams : register(b0) {
	float4 offset;
	float4 yCoeff;
	float4 uCoeff;
	float4 vCoeff;

	float renderWidth;
	float renderHeight;
	float applySrgbOetf;
	float _padding1;
};

Texture2D<float4> sourceTexture : register(t0);
SamplerState bilinearSampler : register(s0);

float3 LinearToSrgb(float3 c) {
	c = saturate(c);
	float3 low = c * 12.92;
	float3 high = 1.055 * pow(max(c, 0.0031308), 1.0 / 2.4) - 0.055;
	return (c <= 0.0031308) ? low : high;
}

float3 EncodeTransfer(float3 rgb) {
	return (applySrgbOetf > 0.5) ? LinearToSrgb(rgb) : rgb;
}

float4 mainY(float2 uv : TEXCOORD0) : SV_Target0 {
	int2 maxCoord = int2(int(renderWidth) - 1, int(renderHeight) - 1);
	int2 texel = clamp(int2(uv * float2(renderWidth, renderHeight)), int2(0, 0), maxCoord);
	float3 rgb = EncodeTransfer(sourceTexture.Load(int3(texel, 0)).rgb);
	float y = saturate(dot(rgb, yCoeff.rgb) + offset.x);
	return float4(y, 0.0, 0.0, 1.0);
}

float4 mainUV(float2 uv : TEXCOORD0) : SV_Target0 {
	// Left-cosited 4:2:0 chroma siting (ITU-R BT.709 / BT.2020 Type 0):
	// Chroma sample (cx, cy) is horizontally cosited with luma column 2*cx and
	// vertically centered between luma rows 2*cy and 2*cy + 1.
	// Averaging the two 2x2 bilinear taps at (2*cx, 2*cy + 1) and (2*cx + 1, 2*cy + 1)
	// with CLAMP addressing yields a symmetric [1, 2, 1]/4 horizontal x [1, 1]/2 vertical
	// filter aligned to left-cosited chroma siting without wraparound artifacts.
	float2 invSize = float2(1.0 / renderWidth, 1.0 / renderHeight);
	float2 chromaPos = floor(uv * float2(renderWidth * 0.5, renderHeight * 0.5));
	float2 lumaBase = chromaPos * 2.0;

	float2 uvLeft = (lumaBase + float2(0.0, 1.0)) * invSize;
	float2 uvRight = (lumaBase + float2(1.0, 1.0)) * invSize;

	float3 rgbLeft = sourceTexture.SampleLevel(bilinearSampler, uvLeft, 0).rgb;
	float3 rgbRight = sourceTexture.SampleLevel(bilinearSampler, uvRight, 0).rgb;
	float3 rgb = EncodeTransfer(0.5 * (rgbLeft + rgbRight));

	float u = saturate(dot(rgb, uCoeff.rgb) + offset.y);
	float v = saturate(dot(rgb, vCoeff.rgb) + offset.z);
	return float4(u, v, 0.0, 1.0);
}

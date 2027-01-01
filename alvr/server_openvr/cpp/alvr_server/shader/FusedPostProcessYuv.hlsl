cbuffer FusedPostProcessParams : register(b0) {
	float4 offset;
	float4 yCoeff;
	float4 uCoeff;
	float4 vCoeff;

	uint renderWidth;
	uint renderHeight;
	uint encodedWidth;
	uint encodedHeight;

	uint enableColorCorrection;
	uint enableFoveatedEncoding;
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

Texture2D<float4> sourceTexture : register(t0);
SamplerState bilinearSampler : register(s0);

RWTexture2D<unorm float> outY : register(u0);
RWTexture2D<unorm float2> outUV : register(u1);

groupshared float3 s_rightColAvg[8][8];

float2 TextureToEyeUV(float2 textureUV, bool isRightEye) {
	return float2((textureUV.x + float(isRightEye) * (1.0 - 2.0 * textureUV.x)) * 2.0, textureUV.y);
}

float2 EyeToTextureUV(float2 eyeUV, bool isRightEye) {
	return float2(eyeUV.x * 0.5 + float(isRightEye) * (1.0 - eyeUV.x), eyeUV.y);
}

float CompressAxis(float eyeUV, float centerSizeAxis, float centerShiftAxis, float edgeRatioAxis) {
	float c0 = (1.0 - centerSizeAxis) * 0.5;
	float c1 = (edgeRatioAxis - 1.0) * c0 * (centerShiftAxis + 1.0) / edgeRatioAxis;
	float c2 = (edgeRatioAxis - 1.0) * centerSizeAxis + 1.0;

	float loBound = c0 * (centerShiftAxis + 1.0) / c2;
	float hiBound = c0 * (centerShiftAxis - 1.0) / c2 + 1.0;
	float center = eyeUV * c2 / edgeRatioAxis + c1;

	if (eyeUV < loBound) {
		float d2 = eyeUV * c2;
		float g1 = eyeUV / max(loBound, 1e-6);
		return g1 * center + (1.0 - g1) * d2;
	}

	if (eyeUV > hiBound) {
		float d3 = (eyeUV - 1.0) * c2 + 1.0;
		float g2 = (1.0 - eyeUV) / max(1.0 - hiBound, 1e-6);
		return g2 * center + (1.0 - g2) * d3;
	}

	return center;
}

float2 MapToSourceUV(float2 uv) {
	if (enableFoveatedEncoding == 0) {
		return uv;
	}

	bool isRightEye = uv.x > 0.5;
	float2 eyeUV = TextureToEyeUV(uv, isRightEye) / float2(eyeWidthRatio, eyeHeightRatio);
	float2 centerShift = isRightEye ? float2(centerShiftRightX, centerShiftRightY)
	                                : float2(centerShiftLeftX, centerShiftLeftY);

	float2 compressedUV = float2(
		CompressAxis(eyeUV.x, centerSizeX, centerShift.x, edgeRatioX),
		CompressAxis(eyeUV.y, centerSizeY, centerShift.y, edgeRatioY)
	);

	return EyeToTextureUV(compressedUV, isRightEye);
}

float3 SampleAndColorCorrect(float2 outputUv) {
	float2 srcUv = MapToSourceUV(outputUv);
	float3 pixel = sourceTexture.SampleLevel(bilinearSampler, srcUv, 0).rgb;

	if (enableColorCorrection != 0) {
		if (sharpening != 0.0) {
			float dx = 1.0 / float(renderWidth);
			float dy = 1.0 / float(renderHeight);
			float neighborWeight = -sharpening / 8.0;

			pixel *= (sharpening + 1.0);
			pixel += sourceTexture.SampleLevel(bilinearSampler, srcUv + float2(-dx, -dy), 0).rgb * neighborWeight;
			pixel += sourceTexture.SampleLevel(bilinearSampler, srcUv + float2(0.0, -dy), 0).rgb * neighborWeight;
			pixel += sourceTexture.SampleLevel(bilinearSampler, srcUv + float2(+dx, -dy), 0).rgb * neighborWeight;
			pixel += sourceTexture.SampleLevel(bilinearSampler, srcUv + float2(+dx, 0.0), 0).rgb * neighborWeight;
			pixel += sourceTexture.SampleLevel(bilinearSampler, srcUv + float2(+dx, +dy), 0).rgb * neighborWeight;
			pixel += sourceTexture.SampleLevel(bilinearSampler, srcUv + float2(0.0, +dy), 0).rgb * neighborWeight;
			pixel += sourceTexture.SampleLevel(bilinearSampler, srcUv + float2(-dx, +dy), 0).rgb * neighborWeight;
			pixel += sourceTexture.SampleLevel(bilinearSampler, srcUv + float2(-dx, 0.0), 0).rgb * neighborWeight;
		}

		pixel += brightness;
		pixel = (pixel - 0.5) * contrast + 0.5;
		float3 luma = dot(pixel, float3(0.299, 0.587, 0.114));
		pixel = max(lerp(luma, pixel, saturation), pixel);
		pixel = clamp(pixel, 0.0, 1.0);
		float invGamma = 1.0 / gamma;
		pixel = (pixel > 0.0) ? pow(pixel, invGamma) : float3(0.0, 0.0, 0.0);
	}

	return pixel;
}

float3 LinearToSrgb(float3 c) {
	c = saturate(c);
	float3 low = c * 12.92;
	float3 high = 1.055 * pow(max(c, 0.0031308), 1.0 / 2.4) - 0.055;
	return (c <= 0.0031308) ? low : high;
}

float3 EncodeTransfer(float3 rgb) {
	return (applySrgbOetf > 0.5) ? LinearToSrgb(rgb) : rgb;
}

float3 SampleOutputPixel(uint px, uint py, float2 invEncodedSize) {
	float2 uv = (float2(px, py) + 0.5) * invEncodedSize;
	return SampleAndColorCorrect(uv);
}

[numthreads(8, 8, 1)]
void main(uint3 dispatchThreadId : SV_DispatchThreadID, uint3 groupThreadId : SV_GroupThreadID) {
	uint cx = dispatchThreadId.x;
	uint cy = dispatchThreadId.y;
	uint tx = groupThreadId.x;
	uint ty = groupThreadId.y;

	uint chromaWidth = encodedWidth >> 1;
	uint chromaHeight = encodedHeight >> 1;
	bool inBounds = (cx < chromaWidth) && (cy < chromaHeight);

	float2 invEncodedSize = float2(1.0 / float(encodedWidth), 1.0 / float(encodedHeight));
	uint x0 = cx * 2;
	uint y0 = cy * 2;

	float3 rgb00 = float3(0.0, 0.0, 0.0);
	float3 rgb10 = float3(0.0, 0.0, 0.0);
	float3 rgb01 = float3(0.0, 0.0, 0.0);
	float3 rgb11 = float3(0.0, 0.0, 0.0);

	if (inBounds) {
		rgb00 = SampleOutputPixel(x0, y0, invEncodedSize);
		rgb10 = SampleOutputPixel(x0 + 1, y0, invEncodedSize);
		rgb01 = SampleOutputPixel(x0, y0 + 1, invEncodedSize);
		rgb11 = SampleOutputPixel(x0 + 1, y0 + 1, invEncodedSize);
	}

	float3 colCenter = 0.5 * (rgb00 + rgb01);
	float3 colRight = 0.5 * (rgb10 + rgb11);

	// Share right-column vertical average with the next thread horizontally so every thread
	// can compute the exact left-cosited [1, 2, 1]/4 x [1, 1]/2 chroma filter without
	// redundant texture fetches across the 2x2 block interior.
	s_rightColAvg[ty][tx] = colRight;
	GroupMemoryBarrierWithGroupSync();

	if (!inBounds) {
		return;
	}

	outY[uint2(x0, y0)] = saturate(dot(EncodeTransfer(rgb00), yCoeff.rgb) + offset.x);
	outY[uint2(x0 + 1, y0)] = saturate(dot(EncodeTransfer(rgb10), yCoeff.rgb) + offset.x);
	outY[uint2(x0, y0 + 1)] = saturate(dot(EncodeTransfer(rgb01), yCoeff.rgb) + offset.x);
	outY[uint2(x0 + 1, y0 + 1)] = saturate(dot(EncodeTransfer(rgb11), yCoeff.rgb) + offset.x);

	float3 colLeft;
	if (tx > 0) {
		colLeft = s_rightColAvg[ty][tx - 1];
	} else if (cx == 0) {
		colLeft = colCenter;
	} else {
		float3 rgbL0 = SampleOutputPixel(x0 - 1, y0, invEncodedSize);
		float3 rgbL1 = SampleOutputPixel(x0 - 1, y0 + 1, invEncodedSize);
		colLeft = 0.5 * (rgbL0 + rgbL1);
	}

	float3 chromaRgb = EncodeTransfer(0.25 * colLeft + 0.5 * colCenter + 0.25 * colRight);
	float u = saturate(dot(chromaRgb, uCoeff.rgb) + offset.y);
	float v = saturate(dot(chromaRgb, vCoeff.rgb) + offset.z);
	outUV[uint2(cx, cy)] = float2(u, v);
}

//===================== Copyright (c) Valve Corporation. All Rights Reserved. ======================
//
// Helper class for working with D3D.
//
//==================================================================================================
#pragma once

#include <d3d11.h>
#include <dxgi1_6.h>
#include <stdint.h>
#include <wrl/client.h>
#include <list>
#include <mutex>
#include <vector>
#include <string>

#include "GpuVendor.h"

void EventWriteString( const wchar_t* pwchEvent ); // gpuview event

#define SAFE_RELEASE( x ) if ( x ) { ( x )->Release(); ( x ) = NULL; }

class CD3DRender
{
public:
	static constexpr int32_t AUTO_ADAPTER_INDEX = -1;
	static constexpr size_t MAX_SHARED_TEXTURE_CACHE_SIZE = 16;

	struct AdapterInfo
	{
		int32_t adapterIndex = -1;
		uint32_t vendorId = 0;
		uint32_t deviceId = 0;
		LUID adapterLuid = { 0, 0 };
		size_t dedicatedVideoMemory = 0;
		std::wstring description;
	};

	CD3DRender();
	~CD3DRender();

	bool Initialize( uint32_t nDisplayWidth, uint32_t nDisplayHeight );
	bool Initialize( int32_t nAdapterIndex = AUTO_ADAPTER_INDEX );
	void Shutdown();

	void GetDisplayPos( int32_t *pDisplayX, int32_t *pDisplayY );
	void GetDisplaySize( uint32_t *pDisplayWidth, uint32_t *pDisplayHeight );
	bool GetAdapterInfo( int32_t *pAdapterIndex, std::wstring &adapterName );
	bool GetAdapterInfo( AdapterInfo &info );
	bool GetAdapterDesc( DXGI_ADAPTER_DESC *pAdapterDesc );
	GpuVendor GetAdapterVendor();
	Microsoft::WRL::ComPtr<ID3D11Texture2D> GetSharedTexture( HANDLE hSharedTexture );
	void EvictSharedTexture( HANDLE hSharedTexture );
	void ClearSharedTextureCache();

	bool CreateSwapChain( HWND hWnd, const DXGI_RATIONAL &refreshRate );
	void SetFullscreen( BOOL bFullscreen );
	void UpdateBuffers();

	ID3D11Device *GetDevice() { return m_pD3D11Device; }
	ID3D11DeviceContext *GetContext() { return m_pD3D11Context; }
	IDXGISwapChain *GetSwapChain() { return m_pDXGISwapChain; }

	bool GetAdapterLuid( uint64_t *pAdapterLuid );
	static uint64_t PackAdapterLuid( const LUID &luid );

	static void CopyTextureData( BYTE *pDst, uint32_t nDstRowPitch,
		const BYTE *pSrc, uint32_t nSrcRowPitch,
		uint32_t nWidth, uint32_t nHeight, uint32_t nPitch );

private:
	IDXGIFactory *m_pDXGIFactory;
	IDXGIFactory6 *m_pDXGIFactory6;
	IDXGIOutput *m_pDXGIOutput;
	IDXGISwapChain *m_pDXGISwapChain;
	ID3D11Device *m_pD3D11Device;
	ID3D11DeviceContext *m_pD3D11Context;
	uint32_t m_nDisplayWidth, m_nDisplayHeight;
	int32_t m_nDisplayX, m_nDisplayY;

	struct SharedTextureEntry_t
	{
		HANDLE m_hSharedTexture;
		Microsoft::WRL::ComPtr<ID3D11Texture2D> m_pTexture;
	};
	typedef std::list< SharedTextureEntry_t > SharedTextures_t;
	std::mutex m_sharedTextureCacheMutex;
	SharedTextures_t m_SharedTextureCache;
};


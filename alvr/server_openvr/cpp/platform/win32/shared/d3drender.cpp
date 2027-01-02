//===================== Copyright (c) Valve Corporation. All Rights Reserved. ======================
#include "d3drender.h"
#include "alvr_server/Logger.h"
#include <cstring>
#include <d3d11_4.h>
#include <evntprov.h>

#pragma comment( lib, "dxgi.lib" )
#pragma comment( lib, "d3d11.lib" )
#pragma comment( lib, "rpcrt4.lib" )

namespace
{
	inline bool operator==( const LUID &A, const LUID &B )
	{
		return A.HighPart == B.HighPart && A.LowPart == B.LowPart;
	}

	bool FindDXGIOutput( IDXGIFactory *pFactory, int32_t nWidth, int32_t nHeight, IDXGIAdapter **pOutAdapter, IDXGIOutput **pOutOutput, int32_t *pOutX, int32_t *pOutY )
	{
		IDXGIAdapter *pDXGIAdapter;
		for ( UINT nAdapterIndex = 0; pFactory->EnumAdapters( nAdapterIndex, &pDXGIAdapter ) != DXGI_ERROR_NOT_FOUND; nAdapterIndex++ )
		{
			IDXGIOutput *pDXGIOutput;
			for ( UINT nOutputIndex = 0; pDXGIAdapter->EnumOutputs( nOutputIndex, &pDXGIOutput ) != DXGI_ERROR_NOT_FOUND; nOutputIndex++ )
			{
				DXGI_OUTPUT_DESC desc;
				pDXGIOutput->GetDesc( &desc );

				//if ( desc.DesktopCoordinates.right - desc.DesktopCoordinates.left == nWidth &&
				//	desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top == nHeight )
				//{
					*pOutAdapter = pDXGIAdapter;
					*pOutOutput = pDXGIOutput;
					*pOutX = desc.DesktopCoordinates.left;
					*pOutY = desc.DesktopCoordinates.top;
					return true;
				//}
				pDXGIOutput->Release();
			}
			pDXGIAdapter->Release();
		}
		return false;
	}

	bool CreateDevice( IDXGIAdapter *pDXGIAdapter, ID3D11Device **pD3D11Device, ID3D11DeviceContext **pD3D11Context )
	{
		UINT creationFlags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
#if _DEBUG
		creationFlags |= D3D11_CREATE_DEVICE_DEBUG;
#endif
		D3D_FEATURE_LEVEL eFeatureLevel;

		HRESULT hRes = D3D11CreateDevice( pDXGIAdapter, D3D_DRIVER_TYPE_UNKNOWN, NULL, creationFlags, NULL, 0, D3D11_SDK_VERSION, pD3D11Device, &eFeatureLevel, pD3D11Context );
#if _DEBUG
		// CreateDevice fails on Win10 in debug if the Win10 SDK isn't installed.
		if ( FAILED( hRes ) )
		{
			Warn( "D3D11CreateDevice with D3D11_CREATE_DEVICE_DEBUG failed (hr=0x%08X), retrying without debug layer", (unsigned int)hRes );
			creationFlags &= ~D3D11_CREATE_DEVICE_DEBUG;
			hRes = D3D11CreateDevice( pDXGIAdapter, D3D_DRIVER_TYPE_UNKNOWN, NULL, creationFlags, NULL, 0, D3D11_SDK_VERSION, pD3D11Device, &eFeatureLevel, pD3D11Context );
		}
#endif
		if ( FAILED( hRes ) && ( creationFlags & D3D11_CREATE_DEVICE_VIDEO_SUPPORT ) )
		{
			Warn( "D3D11CreateDevice with D3D11_CREATE_DEVICE_VIDEO_SUPPORT failed (hr=0x%08X), retrying without video support", (unsigned int)hRes );
			creationFlags &= ~D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
			hRes = D3D11CreateDevice( pDXGIAdapter, D3D_DRIVER_TYPE_UNKNOWN, NULL, creationFlags, NULL, 0, D3D11_SDK_VERSION, pD3D11Device, &eFeatureLevel, pD3D11Context );
		}
		if ( FAILED( hRes ) )
		{
			Error( "Failed to create D3D11 device! (hr=0x%08X)", (unsigned int)hRes );
			return false;
		}

		if ( eFeatureLevel < D3D_FEATURE_LEVEL_11_0 )
		{
			Error( "DX11 level hardware required! (featureLevel=0x%x)", (unsigned int)eFeatureLevel );
			SAFE_RELEASE( *pD3D11Context );
			SAFE_RELEASE( *pD3D11Device );
			return false;
		}

		Info(
			"Created D3D11 device (featureLevel=0x%x, videoSupport=%s)",
			(unsigned int)eFeatureLevel,
			( creationFlags & D3D11_CREATE_DEVICE_VIDEO_SUPPORT ) ? "enabled" : "disabled"
		);

		ID3D11Multithread *D3D11Multithread = NULL;
		HRESULT hr = (*pD3D11Context)->QueryInterface(__uuidof(ID3D11Multithread), (void **)&D3D11Multithread);
		if (SUCCEEDED(hr)) {
			Info("Successfully got ID3D11Multithread interface. Setting SetMultithreadProtected(TRUE)");
			D3D11Multithread->SetMultithreadProtected(TRUE);
			D3D11Multithread->Release();
		}
		else {
			Warn("Failed to get ID3D11Multithread interface (hr=0x%08X). Ignore.", (unsigned int)hr);
		}

		return true;
	}

	class CEventHelper
	{
	public:
		CEventHelper()
		{
			UuidFromStringA( ( RPC_CSTR ) "8c8f13b1-60eb-4b6a-a433-de86104115ac", &guid );
			EventRegister( &guid, nullptr, nullptr, &handle );
		}

		REGHANDLE handle;
		GUID guid;
	};

	CEventHelper s_eventHelper;
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
void EventWriteString( const wchar_t* pwchEvent )
{
	::EventWriteString( s_eventHelper.handle, 0, 0, pwchEvent );
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
CD3DRender::CD3DRender()
	: m_pDXGIFactory( NULL )
	, m_pDXGIFactory6( NULL )
	, m_pDXGIOutput( NULL )
	, m_pDXGISwapChain( NULL )
	, m_pD3D11Device( NULL )
	, m_pD3D11Context( NULL )
	, m_nDisplayWidth( 0 )
	, m_nDisplayHeight( 0 )
	, m_nDisplayX( 0 )
	, m_nDisplayY( 0 )
{
	// Initialize DXGI: prefer DXGI 1.6 (IDXGIFactory6) for GPU preference enumeration,
	// falling back to DXGI 1.1 (IDXGIFactory1) on older Windows environments.
	if ( SUCCEEDED( CreateDXGIFactory1( __uuidof( IDXGIFactory6 ), ( void ** )&m_pDXGIFactory6 ) ) )
	{
		HRESULT hr = m_pDXGIFactory6->QueryInterface( __uuidof( IDXGIFactory ), ( void ** )&m_pDXGIFactory );
		if ( FAILED( hr ) )
		{
			SAFE_RELEASE( m_pDXGIFactory6 );
			Error( "Failed to get DXGIFactory interface from IDXGIFactory6! (hr=0x%08X)", (unsigned int)hr );
			return;
		}
	}
	else
	{
		// Need at least DXGI 1.1 for shared texture support.
		IDXGIFactory1 *pDXGIFactory1 = NULL;
		HRESULT hr = CreateDXGIFactory1( __uuidof( IDXGIFactory1 ), ( void ** )&pDXGIFactory1 );
		if ( FAILED( hr ) )
		{
			Error( "Failed to create DXGIFactory1! (hr=0x%08X)", (unsigned int)hr );
			return;
		}
		hr = pDXGIFactory1->QueryInterface( __uuidof( IDXGIFactory ), ( void ** )&m_pDXGIFactory );
		if ( FAILED( hr ) )
		{
			pDXGIFactory1->Release();
			Error( "Failed to get DXGIFactory interface! (hr=0x%08X)", (unsigned int)hr );
			return;
		}
		pDXGIFactory1->Release();
	}
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
CD3DRender::~CD3DRender()
{
	Shutdown();
	SAFE_RELEASE( m_pDXGIFactory6 );
	SAFE_RELEASE( m_pDXGIFactory );
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
void CD3DRender::GetDisplayPos( int32_t *pDisplayX, int32_t *pDisplayY )
{
	*pDisplayX = m_nDisplayX;
	*pDisplayY = m_nDisplayY;
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
void CD3DRender::GetDisplaySize( uint32_t *pDisplayWidth, uint32_t *pDisplayHeight )
{
	*pDisplayWidth = m_nDisplayWidth;
	*pDisplayHeight = m_nDisplayHeight;
}

//--------------------------------------------------------------------------------------------------
// Purpose: Return DXGI_ADAPTER_DESC for the adapter currently in use.
//--------------------------------------------------------------------------------------------------
bool CD3DRender::GetAdapterDesc( DXGI_ADAPTER_DESC *pAdapterDesc )
{
	if ( m_pD3D11Device == NULL || pAdapterDesc == NULL )
		return false;

	bool bSuccess = false;

	IDXGIDevice *pDXGIDevice = NULL;
	if ( SUCCEEDED( m_pD3D11Device->QueryInterface( __uuidof( IDXGIDevice ), ( void ** )&pDXGIDevice ) ) )
	{
		IDXGIAdapter *pDXGIAdapter = NULL;
		if ( SUCCEEDED( pDXGIDevice->GetParent( __uuidof( IDXGIAdapter ), ( void ** )&pDXGIAdapter ) ) )
		{
			if ( SUCCEEDED( pDXGIAdapter->GetDesc( pAdapterDesc ) ) )
			{
				bSuccess = true;
			}
			pDXGIAdapter->Release();
		}
		pDXGIDevice->Release();
	}

	return bSuccess;
}

//--------------------------------------------------------------------------------------------------
// Purpose: Return the classified PCI vendor of the active D3D11 adapter.
//--------------------------------------------------------------------------------------------------
GpuVendor CD3DRender::GetAdapterVendor()
{
	DXGI_ADAPTER_DESC adapterDesc;
	if ( !GetAdapterDesc( &adapterDesc ) )
		return GpuVendor::Unknown;

	return ClassifyGpuVendor( adapterDesc.VendorId );
}

//--------------------------------------------------------------------------------------------------
// Purpose: Return full DXGI metadata and index of the adapter currently in use.
//--------------------------------------------------------------------------------------------------
bool CD3DRender::GetAdapterInfo( AdapterInfo &info )
{
	if ( m_pD3D11Device == NULL )
		return false;

	bool bSuccess = false;

	IDXGIDevice *pDXGIDevice = NULL;
	if ( SUCCEEDED( m_pD3D11Device->QueryInterface( __uuidof( IDXGIDevice ), ( void ** )&pDXGIDevice ) ) )
	{
		IDXGIAdapter *pDXGIAdapter = NULL;
		if ( SUCCEEDED( pDXGIDevice->GetParent( __uuidof( IDXGIAdapter ), ( void ** )&pDXGIAdapter ) ) )
		{
			DXGI_ADAPTER_DESC adapterDesc;
			if ( SUCCEEDED( pDXGIAdapter->GetDesc( &adapterDesc ) ) )
			{
				IDXGIFactory *pDXGIFactory = NULL;
				if ( SUCCEEDED( pDXGIAdapter->GetParent( __uuidof( IDXGIFactory ), ( void ** )&pDXGIFactory ) ) )
				{
					IDXGIAdapter *pEnumeratedAdapter = NULL;
					for ( UINT nAdapterIndex = 0; pDXGIFactory->EnumAdapters( nAdapterIndex, &pEnumeratedAdapter ) != DXGI_ERROR_NOT_FOUND; nAdapterIndex++ )
					{
						DXGI_ADAPTER_DESC enumeratedDesc;
						HRESULT descHr = pEnumeratedAdapter->GetDesc( &enumeratedDesc );
						pEnumeratedAdapter->Release();

						if ( SUCCEEDED( descHr ) && enumeratedDesc.AdapterLuid == adapterDesc.AdapterLuid )
						{
							info.adapterIndex = static_cast<int32_t>( nAdapterIndex );
							info.vendorId = adapterDesc.VendorId;
							info.deviceId = adapterDesc.DeviceId;
							info.adapterLuid = adapterDesc.AdapterLuid;
							info.dedicatedVideoMemory = adapterDesc.DedicatedVideoMemory;
							info.description = adapterDesc.Description;

							bSuccess = true;
							break;
						}
					}
					pDXGIFactory->Release();
				}
			}
			pDXGIAdapter->Release();
		}
		pDXGIDevice->Release();
	}

	return bSuccess;
}

//--------------------------------------------------------------------------------------------------
// Purpose: Return the DXGI index and name of the adapter currently in use.
//--------------------------------------------------------------------------------------------------
bool CD3DRender::GetAdapterInfo( int32_t *pAdapterIndex, std::wstring &adapterName )
{
	AdapterInfo info;
	if ( !GetAdapterInfo( info ) )
		return false;

	if ( pAdapterIndex )
		*pAdapterIndex = info.adapterIndex;

	adapterName = info.description;
	return true;
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
Microsoft::WRL::ComPtr<ID3D11Texture2D> CD3DRender::GetSharedTexture( HANDLE hSharedTexture )
{
	if ( !hSharedTexture || !m_pD3D11Device )
		return nullptr;

	Microsoft::WRL::ComPtr<ID3D11Texture2D> evictedTexture;
	HRESULT hr = E_FAIL;
	{
		std::lock_guard<std::mutex> lock( m_sharedTextureCacheMutex );

		if ( !m_pD3D11Device )
			return nullptr;

		for ( SharedTextures_t::iterator it = m_SharedTextureCache.begin();
			it != m_SharedTextureCache.end(); ++it )
		{
			if ( it->m_hSharedTexture == hSharedTexture )
			{
				if ( it != m_SharedTextureCache.begin() )
				{
					m_SharedTextureCache.splice( m_SharedTextureCache.begin(), m_SharedTextureCache, it );
				}
				return it->m_pTexture;
			}
		}

		Microsoft::WRL::ComPtr<ID3D11Texture2D> pTexture;
		hr = m_pD3D11Device->OpenSharedResource(
			hSharedTexture, __uuidof( ID3D11Texture2D ), reinterpret_cast<void **>( pTexture.ReleaseAndGetAddressOf() ) );
		if ( FAILED( hr ) )
		{
			Microsoft::WRL::ComPtr<ID3D11Device1> pDevice1;
			HRESULT qiHr = m_pD3D11Device->QueryInterface(
				__uuidof( ID3D11Device1 ), reinterpret_cast<void **>( pDevice1.ReleaseAndGetAddressOf() ) );
			if ( SUCCEEDED( qiHr ) && pDevice1 )
			{
				hr = pDevice1->OpenSharedResource1(
					hSharedTexture, __uuidof( ID3D11Texture2D ), reinterpret_cast<void **>( pTexture.ReleaseAndGetAddressOf() ) );
			}
			else
			{
				LogPeriod(
					"GetSharedTexture",
					"Failed to query ID3D11Device1 for OpenSharedResource1 fallback (hr=0x%08X)",
					(unsigned int)qiHr
				);
			}
		}

		if ( SUCCEEDED( hr ) && pTexture )
		{
			if ( m_SharedTextureCache.size() >= MAX_SHARED_TEXTURE_CACHE_SIZE )
			{
				evictedTexture = std::move( m_SharedTextureCache.back().m_pTexture );
				m_SharedTextureCache.pop_back();
			}
			m_SharedTextureCache.push_front( SharedTextureEntry_t { hSharedTexture, pTexture } );
			return pTexture;
		}
	}

	LogPeriod(
		"OpenSharedResourceFailed",
		"CD3DRender::GetSharedTexture: Failed to open shared texture handle %p (hr=0x%08X). "
		"If ALVR and SteamVR vrcompositor are bound to different GPUs, set video.adapter_index "
		"to 0 (or the adapter index matching vrcompositor) in ALVR settings.\n",
		hSharedTexture,
		static_cast<uint32_t>( hr )
	);

	return nullptr;
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
void CD3DRender::EvictSharedTexture( HANDLE hSharedTexture )
{
	if ( !hSharedTexture )
		return;

	Microsoft::WRL::ComPtr<ID3D11Texture2D> evictedTexture;
	{
		std::lock_guard<std::mutex> lock( m_sharedTextureCacheMutex );
		for ( SharedTextures_t::iterator it = m_SharedTextureCache.begin();
			it != m_SharedTextureCache.end(); ++it )
		{
			if ( it->m_hSharedTexture == hSharedTexture )
			{
				evictedTexture = std::move( it->m_pTexture );
				m_SharedTextureCache.erase( it );
				break;
			}
		}
	}
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
void CD3DRender::ClearSharedTextureCache()
{
	SharedTextures_t evictedEntries;
	{
		std::lock_guard<std::mutex> lock( m_sharedTextureCacheMutex );
		evictedEntries.swap( m_SharedTextureCache );
	}
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
bool CD3DRender::Initialize( int32_t nAdapterIndex )
{
	Shutdown();

	if ( m_pDXGIFactory == NULL )
		return false;

	// Automatic mode: select the first hardware adapter returned by DXGI 1.6
	// DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, skipping software WARP adapters.
	if ( nAdapterIndex < 0 )
	{
		if ( m_pDXGIFactory6 != NULL )
		{
			for ( UINT idx = 0; ; idx++ )
			{
				IDXGIAdapter1 *pAdapter1 = NULL;
				HRESULT hr = m_pDXGIFactory6->EnumAdapterByGpuPreference(
					idx,
					DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
					__uuidof( IDXGIAdapter1 ),
					( void ** )&pAdapter1
				);
				if ( hr == DXGI_ERROR_NOT_FOUND || FAILED( hr ) )
					break;

				DXGI_ADAPTER_DESC1 desc1;
				if ( FAILED( pAdapter1->GetDesc1( &desc1 ) ) )
				{
					pAdapter1->Release();
					continue;
				}

				if ( desc1.Flags & DXGI_ADAPTER_FLAG_SOFTWARE )
				{
					pAdapter1->Release();
					continue;
				}

				bool bSuccess = CreateDevice( pAdapter1, &m_pD3D11Device, &m_pD3D11Context );
				pAdapter1->Release();
				if ( bSuccess )
					return true;
			}

			Warn(
				"CD3DRender: DXGI 1.6 high-performance adapter enumeration did not yield a usable "
				"hardware adapter; falling back to adapter index 0. If this is unexpected on a "
				"multi-GPU system, configure video.adapter_index explicitly in ALVR settings.\n"
			);
		}
		else
		{
			Warn(
				"CD3DRender: IDXGIFactory6 is unavailable on this Windows environment; falling "
				"back to adapter index 0. On multi-GPU systems, you can set video.adapter_index "
				"explicitly in ALVR settings.\n"
			);
		}

		IDXGIAdapter *pFallbackAdapter = NULL;
		if ( FAILED( m_pDXGIFactory->EnumAdapters( 0, &pFallbackAdapter ) ) )
			return false;

		bool bSuccess = CreateDevice( pFallbackAdapter, &m_pD3D11Device, &m_pD3D11Context );
		pFallbackAdapter->Release();
		return bSuccess;
	}

	// Explicit manual adapter_index override: bypass DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE
	// and bind the exact DXGI adapter index to align with SteamVR vrcompositor.
	IDXGIAdapter *pDXGIAdapter = NULL;
	if ( FAILED( m_pDXGIFactory->EnumAdapters( static_cast<UINT>( nAdapterIndex ), &pDXGIAdapter ) ) )
		return false;

	bool bSuccess = CreateDevice( pDXGIAdapter, &m_pD3D11Device, &m_pD3D11Context );

	pDXGIAdapter->Release();

	return bSuccess;
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
bool CD3DRender::Initialize( uint32_t nDisplayWidth, uint32_t nDisplayHeight )
{
	Shutdown();

	if ( m_pDXGIFactory == NULL )
		return false;

	m_nDisplayWidth = nDisplayWidth;
	m_nDisplayHeight = nDisplayHeight;

	IDXGIAdapter *pDXGIAdapter;
	if ( !FindDXGIOutput( m_pDXGIFactory, m_nDisplayWidth, m_nDisplayHeight, &pDXGIAdapter, &m_pDXGIOutput, &m_nDisplayX, &m_nDisplayY ) )
		return false;

	bool bSuccess = CreateDevice( pDXGIAdapter, &m_pD3D11Device, &m_pD3D11Context );

	pDXGIAdapter->Release();

	return bSuccess;
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
void CD3DRender::Shutdown()
{
	SetFullscreen( FALSE );
	ClearSharedTextureCache();
	SAFE_RELEASE( m_pD3D11Context );
	SAFE_RELEASE( m_pD3D11Device );
	SAFE_RELEASE( m_pDXGISwapChain );
	SAFE_RELEASE( m_pDXGIOutput );
	m_nDisplayWidth = 0;
	m_nDisplayHeight = 0;
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
bool CD3DRender::CreateSwapChain( HWND hWnd, const DXGI_RATIONAL &refreshRate )
{
	if ( !m_pD3D11Device )
		return false;
	if ( !m_pDXGIOutput )
		return false;
	if ( !m_pDXGIFactory )
		return false;

	// Determine which video mode to use

	DXGI_MODE_DESC modeDesc;
	ZeroMemory( &modeDesc, sizeof( modeDesc ) );

	modeDesc.Width = m_nDisplayWidth;
	modeDesc.Height = m_nDisplayHeight;
	modeDesc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	modeDesc.ScanlineOrdering = DXGI_MODE_SCANLINE_ORDER_UNSPECIFIED;
	modeDesc.Scaling = DXGI_MODE_SCALING_UNSPECIFIED;
	modeDesc.RefreshRate = refreshRate;

	DXGI_MODE_DESC modeOut = modeDesc;

	HRESULT hr = m_pDXGIOutput->FindClosestMatchingMode( &modeDesc, &modeOut, m_pD3D11Device );
	if ( FAILED( hr ) )
	{
		Error( "Failed to find closest matching mode! (hr=0x%08X)", (unsigned int)hr );
		return false;
	}

	// Create a fullscreen swap chain for the window

	DXGI_SWAP_CHAIN_DESC swapChainDesc;
	ZeroMemory( &swapChainDesc, sizeof( swapChainDesc ) );
	swapChainDesc.BufferCount = 2;
	swapChainDesc.BufferDesc = modeOut;
	swapChainDesc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
	swapChainDesc.OutputWindow = hWnd;
	swapChainDesc.SampleDesc.Count = 1;
	swapChainDesc.SampleDesc.Quality = 0;
	swapChainDesc.Windowed = TRUE;
	swapChainDesc.SwapEffect = DXGI_SWAP_EFFECT_DISCARD;
	swapChainDesc.Flags = DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH;

	hr = m_pDXGIFactory->CreateSwapChain( m_pD3D11Device, &swapChainDesc, &m_pDXGISwapChain );
	if ( FAILED( hr ) )
	{
		Error( "Failed to create swap chain! (hr=0x%08X)", (unsigned int)hr );
		return false;
	}

	m_pDXGIFactory->MakeWindowAssociation( swapChainDesc.OutputWindow, DXGI_MWA_NO_WINDOW_CHANGES | DXGI_MWA_NO_ALT_ENTER );

	//!! Probably don't need this as long as we Flush after Present.
	IDXGIDevice1 *pDXGIDevice1;
	if ( SUCCEEDED( m_pD3D11Device->QueryInterface( __uuidof( IDXGIDevice1 ), ( void ** )&pDXGIDevice1 ) ) )
	{
		pDXGIDevice1->SetGPUThreadPriority( 7 );
		pDXGIDevice1->SetMaximumFrameLatency( 1 );
		pDXGIDevice1->Release();
	}

	return true;
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
void CD3DRender::SetFullscreen( BOOL bFullscreen )
{
	if ( m_pDXGISwapChain && m_pDXGIOutput )
	{
		// Bail if no change is necessary.
		BOOL bState;
		if ( SUCCEEDED( m_pDXGISwapChain->GetFullscreenState( &bState, NULL ) ) )
		{
			if ( bState == bFullscreen )
				return;
		}

		// Bail if not ready to go fullscreen yet.
		if ( bFullscreen )
		{
			if ( m_pDXGISwapChain->Present( 0, DXGI_PRESENT_TEST ) != S_OK )
				return;
		}

		if ( m_pDXGISwapChain->SetFullscreenState( bFullscreen, bFullscreen ? m_pDXGIOutput : NULL ) == S_OK )
		{
			UpdateBuffers(); // WM_SIZE doesn't get sent since window was created at proper size
		}
	}
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
void CD3DRender::UpdateBuffers()
{
	if ( m_pDXGISwapChain )
	{
		DXGI_SWAP_CHAIN_DESC swapChainDesc;
		if ( SUCCEEDED( m_pDXGISwapChain->GetDesc( &swapChainDesc ) ) )
		{
			m_pD3D11Context->ClearState(); //OMSetRenderTargets(0, NULL, NULL);
			m_pDXGISwapChain->ResizeBuffers( 0, ( UINT )m_nDisplayWidth, ( UINT )m_nDisplayHeight, swapChainDesc.BufferDesc.Format, swapChainDesc.Flags );
		}
	}
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
uint64_t CD3DRender::PackAdapterLuid( const LUID &luid )
{
	static_assert( sizeof( LUID ) == sizeof( uint64_t ), "LUID size must match uint64_t" );
	uint64_t packed = 0;
	std::memcpy( &packed, &luid, sizeof( packed ) );
	return packed;
}

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
bool CD3DRender::GetAdapterLuid( uint64_t *pAdapterLuid )
{
	if ( pAdapterLuid == NULL )
		return false;

	AdapterInfo info;
	if ( !GetAdapterInfo( info ) )
		return false;

	if ( info.adapterLuid.LowPart == 0 && info.adapterLuid.HighPart == 0 )
		return false;

	*pAdapterLuid = PackAdapterLuid( info.adapterLuid );
	return true;
}

#define MIN(a, b) ((a) < (b) ? (a) : (b))

//--------------------------------------------------------------------------------------------------
//--------------------------------------------------------------------------------------------------
void CD3DRender::CopyTextureData( BYTE *pDst, uint32_t nDstRowPitch,
	const BYTE *pSrc, uint32_t nSrcRowPitch,
	uint32_t nWidth, uint32_t nHeight, uint32_t nPitch )
{
	if ( nDstRowPitch == nSrcRowPitch )
	{
		memcpy( pDst, pSrc, nSrcRowPitch * nHeight );
	}
	else
	{
		uint32_t nMinRowPitch = MIN(nDstRowPitch, nSrcRowPitch);
		for ( uint32_t i = 0; i < nHeight; i++ )
		{
			memcpy( pDst, pSrc, nMinRowPitch );
			pDst += nDstRowPitch;
			pSrc += nSrcRowPitch;
		}
	}
}


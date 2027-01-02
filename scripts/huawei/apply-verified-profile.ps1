[CmdletBinding()]
param(
    [string]$DashboardUrl = 'http://127.0.0.1:8082'
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

function New-AlvrPath {
    param([Parameter(Mandatory)][object[]]$Segments)

    @($Segments | ForEach-Object {
        if ($_ -is [int]) {
            @{ Index = $_ }
        }
        else {
            @{ Name = [string]$_ }
        }
    })
}

$values = @(
    @{
        path = New-AlvrPath @('session_settings', 'video', 'transcoding_view_resolution', 'variant')
        value = 'Scale'
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'transcoding_view_resolution', 'Scale')
        value = 1.0
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'emulated_headset_view_resolution', 'variant')
        value = 'Scale'
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'emulated_headset_view_resolution', 'Scale')
        value = 1.0
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'preferred_fps')
        value = 70.0
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'bitrate', 'mode', 'variant')
        value = 'ConstantMbps'
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'bitrate', 'mode', 'ConstantMbps')
        value = 14
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'preferred_codec', 'variant')
        value = 'H264'
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'foveated_encoding', 'enabled')
        value = $true
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'foveated_encoding', 'content', 'center_size', 'content', 0)
        value = 0.5
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'foveated_encoding', 'content', 'center_size', 'content', 1)
        value = 0.5
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'foveated_encoding', 'content', 'center_shift', 'content', 0)
        value = 0.0
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'foveated_encoding', 'content', 'center_shift', 'content', 1)
        value = 0.0
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'foveated_encoding', 'content', 'edge_ratio', 'content', 0)
        value = 4.0
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'foveated_encoding', 'content', 'edge_ratio', 'content', 1)
        value = 4.0
    },
    @{
        path = New-AlvrPath @('session_settings', 'video', 'max_buffering_frames')
        value = 1.0
    },
    @{
        path = New-AlvrPath @('session_settings', 'connection', 'preferred_stream_transports', 'video', 'variant')
        value = 'Tcp'
    },
    @{
        path = New-AlvrPath @('session_settings', 'connection', 'preferred_stream_transports', 'game_audio', 'variant')
        value = 'Tcp'
    },
    @{
        path = New-AlvrPath @('session_settings', 'connection', 'preferred_stream_transports', 'microphone', 'variant')
        value = 'Tcp'
    },
    @{
        path = New-AlvrPath @('session_settings', 'connection', 'preferred_stream_transports', 'tracking', 'variant')
        value = 'Tcp'
    },
    @{
        path = New-AlvrPath @('session_settings', 'connection', 'preferred_stream_transports', 'haptics', 'variant')
        value = 'Tcp'
    },
    @{
        path = New-AlvrPath @('session_settings', 'connection', 'preferred_stream_transports', 'statistics', 'variant')
        value = 'Tcp'
    },
    @{
        path = New-AlvrPath @('session_settings', 'connection', 'max_queued_server_video_frames')
        value = 1
    },
    @{
        path = New-AlvrPath @('session_settings', 'connection', 'avoid_video_glitching')
        value = $true
    }
)

$headers = @{ 'X-ALVR' = 'true' }
$requestBody = ConvertTo-Json -InputObject $values -Depth 15 -Compress
$requestUri = "$($DashboardUrl.TrimEnd('/'))/api/session/values"

try {
    Invoke-WebRequest `
        -Uri $requestUri `
        -Method Post `
        -Headers $headers `
        -ContentType 'application/json' `
        -TimeoutSec 5 `
        -Body $requestBody |
        Out-Null
}
catch {
    throw "无法连接 ALVR 服务端。请先启动 ALVR Dashboard.exe 和 SteamVR，再运行本脚本。原始错误：$($_.Exception.Message)"
}

Write-Host '已应用 Huawei VR Glass Runtime 比例配置：'
Write-Host '  串流：Runtime 推荐分辨率 1.0x（1536x1536/眼，均衡注视点编码后约 960x960/眼），H.264，14 Mbps'
Write-Host '  显示目标：Runtime 推荐分辨率 1.0x，首选 72 Hz，固定注视点编码开启（center_size 0.5/0.5，center_shift 0.0/0.0，edge_ratio 4.0/4.0）'
Write-Host '  延迟：客户端缓冲 1 帧，PC 待发送队列 1 帧，TCP'
Write-Host '请在 Dashboard 中重启 SteamVR，使分辨率和刷新率生效。'

[CmdletBinding()]
param(
    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Release',
    [switch]$ResetConfiguration,
    [string]$VsDevCmd,
    [string]$LibclangPath
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$projectRoot = (Resolve-Path (Join-Path $repoRoot '..')).Path

function Resolve-VsDevCmd {
    param([string]$ExplicitPath)

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (Test-Path -LiteralPath $ExplicitPath -PathType Leaf) {
            return $ExplicitPath
        }
        throw "指定的 VsDevCmd.bat 不存在：$ExplicitPath"
    }

    $vswhereCandidates = @()
    if (-not [string]::IsNullOrWhiteSpace(${env:ProgramFiles(x86)})) {
        $vswhereCandidates += Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    }
    if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {
        $vswhereCandidates += Join-Path $env:ProgramFiles 'Microsoft Visual Studio\Installer\vswhere.exe'
    }
    $vswhereCmd = Get-Command vswhere.exe -ErrorAction SilentlyContinue
    if ($null -ne $vswhereCmd -and -not [string]::IsNullOrWhiteSpace($vswhereCmd.Source)) {
        $vswhereCandidates += $vswhereCmd.Source
    }

    $vswhere = $vswhereCandidates |
        Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
        Select-Object -First 1

    if (-not [string]::IsNullOrWhiteSpace($vswhere)) {
        $installPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null | Select-Object -First 1
        if ([string]::IsNullOrWhiteSpace($installPath)) {
            $installPath = & $vswhere -latest -products * -property installationPath 2>$null | Select-Object -First 1
        }
        if (-not [string]::IsNullOrWhiteSpace($installPath)) {
            $candidate = Join-Path $installPath 'Common7\Tools\VsDevCmd.bat'
            if (Test-Path -LiteralPath $candidate -PathType Leaf) {
                return $candidate
            }
        }
    }

    throw '找不到 Visual Studio 开发环境（VsDevCmd.bat）；请安装带 C++ 生成工具的 Visual Studio（支持 vswhere.exe 自动发现），或通过 -VsDevCmd 参数显式指定路径。'
}

function Resolve-LibclangDirectory {
    param([string]$ExplicitPath)

    $candidates = @()
    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        $candidates += $ExplicitPath
    }
    if (-not [string]::IsNullOrWhiteSpace($env:LIBCLANG_PATH)) {
        $candidates += $env:LIBCLANG_PATH
    }
    if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {
        $candidates += Join-Path $env:ProgramFiles 'LLVM\bin'
    }
    if (-not [string]::IsNullOrWhiteSpace(${env:ProgramFiles(x86)})) {
        $candidates += Join-Path ${env:ProgramFiles(x86)} 'LLVM\bin'
    }
    $clangCmd = Get-Command clang.exe -ErrorAction SilentlyContinue
    if ($null -ne $clangCmd -and -not [string]::IsNullOrWhiteSpace($clangCmd.Source)) {
        $candidates += Split-Path $clangCmd.Source -Parent
    }

    foreach ($candidate in $candidates) {
        if ((Test-Path -LiteralPath $candidate -PathType Leaf) -and ((Split-Path $candidate -Leaf) -ieq 'libclang.dll')) {
            return (Split-Path $candidate -Parent)
        }
        if (Test-Path -LiteralPath (Join-Path $candidate 'libclang.dll') -PathType Leaf) {
            return $candidate
        }
    }

    throw '找不到 libclang.dll；请安装 LLVM、设置 LIBCLANG_PATH 环境变量，或通过 -LibclangPath 参数指定包含 libclang.dll 的目录。'
}

$vsDevCmd = Resolve-VsDevCmd -ExplicitPath $VsDevCmd
$libclangPath = Resolve-LibclangDirectory -ExplicitPath $LibclangPath

$vsEnvironment = & $env:ComSpec /d /s /c "`"$vsDevCmd`" -no_logo -arch=x64 -host_arch=x64 && set"
foreach ($line in $vsEnvironment) {
    if ($line -match '^([^=]+)=(.*)$') {
        [Environment]::SetEnvironmentVariable($Matches[1], $Matches[2], 'Process')
    }
}
$env:LIBCLANG_PATH = $libclangPath

Push-Location $repoRoot
try {
    $libvplRoot = Join-Path $repoRoot 'deps\windows\libvpl\alvr_build'
    $missingLibvplPaths = @()
    if (-not (Test-Path -LiteralPath (Join-Path $libvplRoot 'include') -PathType Container)) {
        $missingLibvplPaths += Join-Path $libvplRoot 'include'
    }
    if (-not (Test-Path -LiteralPath (Join-Path $libvplRoot 'lib') -PathType Container)) {
        $missingLibvplPaths += Join-Path $libvplRoot 'lib'
    }
    if (-not (Test-Path -LiteralPath (Join-Path $libvplRoot 'bin\libvpl.dll') -PathType Leaf)) {
        $missingLibvplPaths += Join-Path $libvplRoot 'bin\libvpl.dll'
    }
    if ($missingLibvplPaths.Count -gt 0) {
        throw "缺少 Windows libvpl 依赖（$($missingLibvplPaths -join '、')）；请先运行 'cargo xtask prepare-deps --platform windows' 准备依赖。"
    }

    $buildArguments = @('xtask', 'build-streamer')
    if ($Configuration -eq 'Release') {
        $buildArguments += '--release'
    }
    if (-not $ResetConfiguration) {
        $buildArguments += '--keep-config'
    }
    cargo @buildArguments

    $streamerDirectory = Join-Path $repoRoot 'build\alvr_streamer_windows'
    if (-not (Test-Path -LiteralPath $streamerDirectory -PathType Container)) {
        throw "构建结束但未找到 Windows 串流端目录：$streamerDirectory"
    }

    $licensesDirectory = Join-Path $streamerDirectory 'licenses'
    New-Item -ItemType Directory -Path $licensesDirectory -Force | Out-Null
    Copy-Item -LiteralPath (Join-Path $repoRoot 'LICENSE') -Destination (Join-Path $licensesDirectory 'ALVR-MIT.txt') -Force
    $notoLicense = Join-Path $repoRoot 'alvr\dashboard\resources\Noto-CJK-LICENSE.txt'
    if (Test-Path -LiteralPath $notoLicense -PathType Leaf) {
        Copy-Item -LiteralPath $notoLicense -Destination (Join-Path $licensesDirectory 'Noto-CJK-OFL.txt') -Force
    }
    $materialLicense = Join-Path $repoRoot 'alvr\dashboard\resources\MaterialSymbols-LICENSE.txt'
    if (Test-Path -LiteralPath $materialLicense -PathType Leaf) {
        Copy-Item -LiteralPath $materialLicense -Destination (Join-Path $licensesDirectory 'Material-Symbols-Apache-2.0.txt') -Force
    }
    $libvplLicense = Join-Path $libvplRoot 'share\vpl\licensing\license.txt'
    if (-not (Test-Path -LiteralPath $libvplLicense -PathType Leaf)) {
        throw "缺少 libvpl 许可证文件：$libvplLicense；请先运行 'cargo xtask prepare-deps --platform windows' 准备依赖。"
    }
    Copy-Item -LiteralPath $libvplLicense -Destination (Join-Path $licensesDirectory 'libvpl.txt') -Force
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'README.md') -Destination (Join-Path $streamerDirectory '华为专版说明.md') -Force
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'apply-verified-profile.ps1') -Destination (Join-Path $streamerDirectory '应用华为已验收配置.ps1') -Force

    $artifacts = Join-Path $projectRoot 'artifacts'
    New-Item -ItemType Directory -Path $artifacts -Force | Out-Null
    $destinationZip = Join-Path $artifacts 'HuaweiVRGlass-ALVR-Windows-v20.14.1.zip'
    if (Test-Path -LiteralPath $destinationZip) {
        Remove-Item -LiteralPath $destinationZip -Force
    }

    $packageRoot = Join-Path $repoRoot 'build\huawei_windows_package'
    $resolvedBuildRoot = [System.IO.Path]::GetFullPath((Join-Path $repoRoot 'build')).TrimEnd('\') + '\'
    $resolvedPackageRoot = [System.IO.Path]::GetFullPath($packageRoot).TrimEnd('\') + '\'
    if (-not $resolvedPackageRoot.StartsWith($resolvedBuildRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "拒绝清理仓库 build 目录以外的路径：$resolvedPackageRoot"
    }
    if (Test-Path -LiteralPath $packageRoot) {
        Remove-Item -LiteralPath $packageRoot -Recurse -Force
    }
    New-Item -ItemType Directory -Path $packageRoot -Force | Out-Null

    $excludedRuntimeFiles = @(
        'session.json',
        'session_old.json',
        'session_log.txt',
        'crash_log.txt'
    )
    Get-ChildItem -LiteralPath $streamerDirectory -Force |
        Where-Object { $_.Name -notin $excludedRuntimeFiles } |
        Copy-Item -Destination $packageRoot -Recurse -Force

    Compress-Archive -Path (Join-Path $packageRoot '*') -DestinationPath $destinationZip -CompressionLevel Optimal
    Remove-Item -LiteralPath $packageRoot -Recurse -Force

    Write-Host "Windows 构建完成：$destinationZip"
    Get-FileHash -Algorithm SHA256 -LiteralPath $destinationZip
}
finally {
    Pop-Location
}

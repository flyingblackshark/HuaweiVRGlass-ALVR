[CmdletBinding()]
param(
    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Release',
    [switch]$SkipToolInstall,
    [string]$AndroidSdk,
    [string]$AndroidNdk,
    [string]$JavaHome,
    [string]$TargetCpu
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$projectRoot = (Resolve-Path (Join-Path $repoRoot '..')).Path

$androidSdk = if (-not [string]::IsNullOrWhiteSpace($AndroidSdk)) {
    $AndroidSdk
} elseif (-not [string]::IsNullOrWhiteSpace($env:ANDROID_HOME)) {
    $env:ANDROID_HOME
} elseif (-not [string]::IsNullOrWhiteSpace($env:ANDROID_SDK_ROOT)) {
    $env:ANDROID_SDK_ROOT
} elseif (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
    $defaultSdk = Join-Path $env:LOCALAPPDATA 'Android\Sdk'
    if (Test-Path -LiteralPath $defaultSdk -PathType Container) { $defaultSdk } else { $null }
} else {
    $null
}

if ([string]::IsNullOrWhiteSpace($androidSdk) -or -not (Test-Path -LiteralPath $androidSdk -PathType Container)) {
    throw '找不到 Android SDK；请传入 -AndroidSdk 参数或设置 ANDROID_HOME / ANDROID_SDK_ROOT 环境变量。'
}

$ndkRoot = if (-not [string]::IsNullOrWhiteSpace($AndroidNdk)) {
    $AndroidNdk
} elseif (-not [string]::IsNullOrWhiteSpace($env:ANDROID_NDK_HOME)) {
    $env:ANDROID_NDK_HOME
} elseif (-not [string]::IsNullOrWhiteSpace($env:ANDROID_NDK_ROOT)) {
    $env:ANDROID_NDK_ROOT
} else {
    $ndkContainer = Join-Path $androidSdk 'ndk'
    if (Test-Path -LiteralPath $ndkContainer -PathType Container) {
        $installedNdks = Get-ChildItem -LiteralPath $ndkContainer -Directory | Sort-Object Name -Descending
        $installedNdks | Select-Object -First 1 -ExpandProperty FullName
    } else {
        $null
    }
}

if ([string]::IsNullOrWhiteSpace($ndkRoot) -or -not (Test-Path -LiteralPath $ndkRoot -PathType Container)) {
    throw "找不到 Android NDK；请传入 -AndroidNdk 参数、设置 ANDROID_NDK_HOME / ANDROID_NDK_ROOT 环境变量，或在 $androidSdk\ndk 下安装 NDK。"
}

$javaHome = if (-not [string]::IsNullOrWhiteSpace($JavaHome)) {
    $JavaHome
} elseif (-not [string]::IsNullOrWhiteSpace($env:JAVA_HOME)) {
    $env:JAVA_HOME
} else {
    $javaCmd = Get-Command java -ErrorAction SilentlyContinue
    if ($null -ne $javaCmd -and -not [string]::IsNullOrWhiteSpace($javaCmd.Source)) {
        Split-Path (Split-Path $javaCmd.Source -Parent) -Parent
    } else {
        $null
    }
}

if ([string]::IsNullOrWhiteSpace($javaHome) -or -not (Test-Path -LiteralPath $javaHome -PathType Container)) {
    throw '找不到 JDK 17；请传入 -JavaHome 参数或设置 JAVA_HOME 环境变量。'
}

$env:ANDROID_HOME = $androidSdk
$env:ANDROID_SDK_ROOT = $androidSdk
$env:ANDROID_NDK_HOME = $ndkRoot
$env:ANDROID_NDK_ROOT = $ndkRoot
$env:JAVA_HOME = $javaHome
$env:Path = "$(Join-Path $javaHome 'bin');$env:Path"

Push-Location $repoRoot
try {
    & (Join-Path $PSScriptRoot 'prepare-huawei-openxr.ps1')

    rustup target add armv7-linux-androideabi

    if (-not (Get-Command cargo-apk -ErrorAction SilentlyContinue)) {
        if ($SkipToolInstall) {
            throw '未安装 cargo-apk；请去掉 -SkipToolInstall 后重试。'
        }
        cargo install --git https://github.com/zarik5/cargo-apk cargo-apk --locked
    }

    $buildArguments = @('xtask', 'build-client', '--huawei')
    if ($Configuration -eq 'Release') {
        $buildArguments += '--distribution'
    }
    if (-not [string]::IsNullOrWhiteSpace($TargetCpu)) {
        $buildArguments += @('--target-cpu', $TargetCpu.Trim())
    }
    cargo @buildArguments

    $sourceApk = Join-Path $repoRoot 'build\alvr_client_android\alvr_client_android.apk'
    if (-not (Test-Path -LiteralPath $sourceApk -PathType Leaf)) {
        throw "构建结束但未找到 APK：$sourceApk"
    }

    $bridgeJar = Join-Path $projectRoot 'sdk\hvrsdk-openxr-3.5.0.79\sdkDemo\HVRSDK_XrDemo\libs\hvrbridge.jar'
    $expectedBridgeHash = '76DED95D6FAC94ADE69DE24B364FCD78849E181377CDD3BE32267781B3A540F1'
    $actualBridgeHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $bridgeJar).Hash
    if ($actualBridgeHash -ne $expectedBridgeHash) {
        throw "华为 hvrbridge.jar 校验失败：期望 $expectedBridgeHash，实际 $actualBridgeHash"
    }

    $promptAar = Join-Path $projectRoot 'sdk\vrsdk-3.5.0.68\unityPlugin_0930NewPackage\Plugins\Android\hvrprompt.aar'
    $expectedPromptHash = 'C1DAA950A17AD27928E491130EBBAE67DEA426CC1C2495A6C5992D1FFA407F8A'
    $actualPromptHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $promptAar).Hash
    if ($actualPromptHash -ne $expectedPromptHash) {
        throw "华为 hvrprompt.aar 校验失败：期望 $expectedPromptHash，实际 $actualPromptHash"
    }

    $keystore = Join-Path $repoRoot 'build\alvr_client_android\debug.keystore'
    $cargoProfileDir = if ($Configuration -eq 'Release') { 'distribution-huawei' } else { 'debug' }
    $nativeLibrary = Join-Path $repoRoot "target\armv7-linux-androideabi\$cargoProfileDir\libalvr_client_openxr.so"
    $loaderLibrary = Join-Path $repoRoot 'deps\android_openxr\armeabi-v7a\libopenxr_loader_huawei.so'
    & (Join-Path $PSScriptRoot 'package-huawei-activity.ps1') `
        -NativeLibrary $nativeLibrary `
        -LoaderLibrary $loaderLibrary `
        -BridgeJar $bridgeJar `
        -PromptAar $promptAar `
        -OutputApk $sourceApk `
        -AndroidSdk $androidSdk `
        -NdkRoot $ndkRoot `
        -JavaHome $javaHome `
        -Keystore $keystore

    $artifacts = Join-Path $projectRoot 'artifacts'
    New-Item -ItemType Directory -Path $artifacts -Force | Out-Null
    $destinationApk = Join-Path $artifacts 'HuaweiVRGlass-ALVR-Android-v20.14.1.apk'
    Copy-Item -LiteralPath $sourceApk -Destination $destinationApk -Force

    Write-Host "Android 构建完成：$destinationApk"
    Get-FileHash -Algorithm SHA256 -LiteralPath $destinationApk
}
finally {
    Pop-Location
}

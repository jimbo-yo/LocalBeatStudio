<#
.SYNOPSIS
    Cross-compiles localbeat-ambient-android (liblocalbeat_ambient.so) for Android.
.EXAMPLE
    .\tools\build-android-ambient.ps1 -Abi arm64-v8a -OutDir ..\LocalBeat\app\src\main\jniLibs
#>
param(
    [ValidateSet("arm64-v8a", "x86_64", "all")]
    [string]$Abi = "arm64-v8a",
    [string]$OutDir = "",
    [int]$ApiLevel = 33,
    [switch]$DebugBuild
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot

function Find-AndroidNdk {
    foreach ($candidate in @($env:ANDROID_NDK_HOME, $env:ANDROID_NDK_ROOT, $env:NDK_HOME)) {
        if ($candidate -and (Test-Path $candidate)) {
            return (Resolve-Path $candidate).Path
        }
    }
    $sdkNdkDir = Join-Path $env:LOCALAPPDATA "Android\Sdk\ndk"
    if (Test-Path $sdkNdkDir) {
        $newest = Get-ChildItem $sdkNdkDir -Directory | Sort-Object Name -Descending | Select-Object -First 1
        if ($newest) {
            return $newest.FullName
        }
    }
    throw "Could not find Android NDK. Set ANDROID_NDK_HOME or install NDK via Android Studio."
}

$NdkRoot = Find-AndroidNdk
$BinDir = Join-Path $NdkRoot "toolchains\llvm\prebuilt\windows-x86_64\bin"
if (-not (Test-Path $BinDir)) {
    throw "NDK LLVM bin directory not found at: $BinDir"
}

$Targets = switch ($Abi) {
    "arm64-v8a" { @(@{ Abi = "arm64-v8a"; Triple = "aarch64-linux-android"; Env = "AARCH64_LINUX_ANDROID" }) }
    "x86_64"    { @(@{ Abi = "x86_64"; Triple = "x86_64-linux-android"; Env = "X86_64_LINUX_ANDROID" }) }
    "all"       {
        @(
            @{ Abi = "arm64-v8a"; Triple = "aarch64-linux-android"; Env = "AARCH64_LINUX_ANDROID" },
            @{ Abi = "x86_64"; Triple = "x86_64-linux-android"; Env = "X86_64_LINUX_ANDROID" }
        )
    }
}

$Profile = if ($DebugBuild) { "debug" } else { "release" }
$TargetRoot = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $RepoRoot "target" }

Push-Location $RepoRoot
try {
    foreach ($t in $Targets) {
        $linker = Join-Path $BinDir ("{0}{1}-clang.cmd" -f $t.Triple, $ApiLevel)
        if (-not (Test-Path $linker)) {
            throw "NDK clang wrapper not found at: $linker"
        }

        [Environment]::SetEnvironmentVariable("CARGO_TARGET_$($t.Env)_LINKER", $linker, "Process")
        [Environment]::SetEnvironmentVariable("CARGO_TARGET_$($t.Env)_RUSTFLAGS", "-C link-arg=-Wl,-z,max-page-size=16384", "Process")

        $cargoArgs = @("build", "-p", "localbeat-ambient-android", "--target", $t.Triple)
        if (-not $DebugBuild) {
            $cargoArgs += "--release"
        }

        Write-Host "Building $($t.Abi) ($($t.Triple), $Profile) with NDK $NdkRoot..."
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed for $($t.Triple) with exit code $LASTEXITCODE"
        }

        $soPath = Join-Path $TargetRoot "$($t.Triple)\$Profile\liblocalbeat_ambient.so"
        if (-not (Test-Path $soPath)) {
            throw "Expected output binary missing: $soPath"
        }
        $sizeKb = [Math]::Round((Get-Item $soPath).Length / 1024.0, 1)
        Write-Host "  Built $soPath ($sizeKb KB)"

        if ($OutDir) {
            $destDir = Join-Path $OutDir $t.Abi
            New-Item -ItemType Directory -Force -Path $destDir | Out-Null
            $destFile = Join-Path $destDir "liblocalbeat_ambient.so"
            Copy-Item -Force $soPath $destFile
            Write-Host "  Copied -> $destFile"
        }
    }
}
finally {
    Pop-Location
}

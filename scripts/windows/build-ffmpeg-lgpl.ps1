param(
    [string]$OutDir = "",
    [string]$WorkDir = "",
    [string]$FfmpegVersion = "8.1.4",
    [switch]$KeepWorkDir
)

$ErrorActionPreference = "Stop"

$KnownSha256 = @{
    "8.1.4" = "8155BDAF6640BFCEC206D543A152832D1737A225EB64EDF7D9E4F912F0F04BAC"
}

$RootDir = (Resolve-Path "$PSScriptRoot\..\..").Path
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $RootDir "third_party\ffmpeg-lgpl-win64"
}
if ([string]::IsNullOrWhiteSpace($WorkDir)) {
    $WorkDir = Join-Path $RootDir "sidecar\ffmpeg-build"
}

$OutDir = [System.IO.Path]::GetFullPath($OutDir)
$WorkDir = [System.IO.Path]::GetFullPath($WorkDir)

$NvCodecHeadersTag = "n11.1.5.3"
$NvCodecHeadersVersion = "11.1.5.3"
$BuildStamp = "$FfmpegVersion-nv$NvCodecHeadersVersion-mf"

$VersionStamp = Join-Path $OutDir ".ffmpeg-version"
$InstalledVersion = if (Test-Path $VersionStamp) { (Get-Content $VersionStamp -Raw).Trim() } else { "" }
if ((Test-Path (Join-Path $OutDir "lib\avcodec.lib")) -and ($InstalledVersion -eq $BuildStamp)) {
    Write-Host "FFmpeg LGPL SDK ($BuildStamp) already present at $OutDir"
    exit 0
}

$VcpkgRoot = if ($env:VCPKG_INSTALLATION_ROOT) { $env:VCPKG_INSTALLATION_ROOT } else { "C:\vcpkg" }
$VcpkgExe = Join-Path $VcpkgRoot "vcpkg.exe"
if (-not (Test-Path $VcpkgExe)) {
    throw "vcpkg not found at $VcpkgExe. Set VCPKG_INSTALLATION_ROOT or install vcpkg."
}

Write-Host "Installing LGPL/BSD codec dependencies via vcpkg (x64-windows)..."
& $VcpkgExe install `
    --vcpkg-root=$VcpkgRoot `
    --triplet=x64-windows `
    openh264:x64-windows `
    libvpx:x64-windows `
    libvpl:x64-windows `
    amd-amf:x64-windows
if ($LASTEXITCODE -ne 0) {
    throw "vcpkg install failed with exit code $LASTEXITCODE"
}

$VcpkgInstalled = Join-Path $VcpkgRoot "installed\x64-windows"
$VcpkgInclude = Join-Path $VcpkgInstalled "include"
$VcpkgLib = Join-Path $VcpkgInstalled "lib"
$VcpkgBin = Join-Path $VcpkgInstalled "bin"

$MsysBash = @(
    "C:\msys64\usr\bin\bash.exe",
    "C:\tools\msys64\usr\bin\bash.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1

if (-not $MsysBash) {
    throw "MSYS2 bash.exe not found (expected C:\msys64\usr\bin\bash.exe) for FFmpeg configure/make."
}

foreach ($Sub in @("bin", "include", "lib", "share")) {
    $SubPath = Join-Path $OutDir $Sub
    if (Test-Path $SubPath) { Remove-Item -Recurse -Force $SubPath }
}
if (Test-Path $VersionStamp) { Remove-Item -Force $VersionStamp }
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$NvCodecArchive = Join-Path $WorkDir "nv-codec-headers-$NvCodecHeadersTag.tar.gz"
$NvCodecSrcDir = Join-Path $WorkDir "nv-codec-headers-$NvCodecHeadersTag"
$NvCodecPrefix = Join-Path $WorkDir "nv-codec-headers-prefix"
if (-not (Test-Path $NvCodecArchive)) {
    $NvUrl = "https://github.com/FFmpeg/nv-codec-headers/archive/refs/tags/$NvCodecHeadersTag.tar.gz"
    Write-Host "Downloading nv-codec-headers $NvCodecHeadersTag from $NvUrl..."
    Invoke-WebRequest -Uri $NvUrl -OutFile $NvCodecArchive
}
if (Test-Path $NvCodecSrcDir) { Remove-Item -Recurse -Force $NvCodecSrcDir }
if (Test-Path $NvCodecPrefix) { Remove-Item -Recurse -Force $NvCodecPrefix }
tar -xf $NvCodecArchive -C $WorkDir
if ($LASTEXITCODE -ne 0 -or -not (Test-Path $NvCodecSrcDir)) {
    throw "Failed to extract $NvCodecArchive"
}
New-Item -ItemType Directory -Force -Path $NvCodecPrefix | Out-Null

$SrcArchive = Join-Path $WorkDir "ffmpeg-$FfmpegVersion.tar.xz"
$SrcDir = Join-Path $WorkDir "ffmpeg-$FfmpegVersion"
if (-not (Test-Path $SrcArchive)) {
    $Url = "https://ffmpeg.org/releases/ffmpeg-$FfmpegVersion.tar.xz"
    Write-Host "Downloading FFmpeg $FfmpegVersion from $Url..."
    Invoke-WebRequest -Uri $Url -OutFile $SrcArchive
}
if ($KnownSha256.ContainsKey($FfmpegVersion)) {
    $ActualSha256 = (Get-FileHash -Path $SrcArchive -Algorithm SHA256).Hash.ToUpperInvariant()
    $ExpectedSha256 = $KnownSha256[$FfmpegVersion]
    if ($ActualSha256 -ne $ExpectedSha256) {
        Remove-Item -Force $SrcArchive -ErrorAction SilentlyContinue
        throw "SHA256 mismatch for ffmpeg-$FfmpegVersion.tar.xz: expected $ExpectedSha256, got $ActualSha256"
    }
}
if (-not (Test-Path $SrcDir)) {
    tar -xf $SrcArchive -C $WorkDir
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to extract $SrcArchive"
    }
}

$BuildDir = Join-Path $WorkDir "build-win64-lgpl"
if (Test-Path $BuildDir) { Remove-Item -Recurse -Force $BuildDir }
New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null

function Convert-ToMsysPath([string]$WinPath) {
    $p = $WinPath -replace '\\', '/'
    if ($p -match '^([A-Za-z]):/(.*)$') {
        return "/$($matches[1].ToLower())/$($matches[2])"
    }
    return $p
}

$MsysSrc = Convert-ToMsysPath $SrcDir
$MsysBuild = Convert-ToMsysPath $BuildDir
$MsysOut = Convert-ToMsysPath $OutDir
$MsysNvSrc = Convert-ToMsysPath $NvCodecSrcDir
$MsysNvPrefix = Convert-ToMsysPath $NvCodecPrefix
$MsysVcpkgInc = Convert-ToMsysPath $VcpkgInclude
$MsysVcpkgLib = Convert-ToMsysPath $VcpkgLib

$BashScript = @"
set -euo pipefail
export PATH="/usr/bin:/mingw64/bin:`$PATH"
export VSLANG=1033
if ! command -v make >/dev/null 2>&1 || { [ ! -x /usr/bin/pkg-config ] && [ ! -x /mingw64/bin/pkg-config ]; } || ! command -v nasm >/dev/null 2>&1; then
  pacman -Sy --noconfirm make pkgconf diffutils nasm
fi
if [ -x /usr/bin/pkg-config ]; then
  PKG_CONFIG="/usr/bin/pkg-config"
elif [ -x /mingw64/bin/pkg-config ]; then
  PKG_CONFIG="/mingw64/bin/pkg-config"
else
  echo "MSYS2 pkg-config not found under /usr/bin or /mingw64/bin" >&2
  exit 1
fi
make -C "$MsysNvSrc" install PREFIX="$MsysNvPrefix"
cd "$MsysBuild"
export PKG_CONFIG_PATH="$MsysNvPrefix/lib/pkgconfig:$MsysVcpkgLib/pkgconfig"
ACTUAL_NV_VER="`$("`$PKG_CONFIG" --modversion ffnvcodec)"
if [ "`$ACTUAL_NV_VER" != "$NvCodecHeadersVersion" ]; then
  echo "Unexpected ffnvcodec version: `$ACTUAL_NV_VER (expected $NvCodecHeadersVersion)" >&2
  exit 1
fi
echo "Using pkg-config: `$PKG_CONFIG (`$("`$PKG_CONFIG" --version))"
"`$PKG_CONFIG" --exists --print-errors "ffnvcodec >= $NvCodecHeadersVersion ffnvcodec < 12.0"
sed -i 's/grep -q \^Microsoft/grep -qi Microsoft/g; s/grep \^Microsoft/grep -i Microsoft/g' "$MsysSrc/configure"
if ! "$MsysSrc/configure" \
  --prefix="$MsysOut" \
  --toolchain=msvc \
  --arch=x86_64 \
  --pkg-config="`$PKG_CONFIG" \
  --enable-shared --disable-static \
  --disable-programs --disable-doc --disable-everything \
  --disable-network --disable-avdevice --disable-avformat --disable-avfilter --disable-swresample --disable-swscale \
  --enable-d3d11va --enable-nvenc --enable-amf --enable-libvpl --enable-mediafoundation \
  --enable-libopenh264 --enable-libvpx \
  --enable-encoder=h264_nvenc,hevc_nvenc,h264_amf,hevc_amf,h264_qsv,hevc_qsv,h264_mf,hevc_mf,libopenh264,libvpx_vp9 \
  --enable-decoder=h264,hevc,vp9,libvpx_vp9 \
  --enable-hwaccel=h264_d3d11va,h264_d3d11va2,hevc_d3d11va,hevc_d3d11va2 \
  --enable-parser=h264,hevc,vp9 \
  --enable-bsf=h264_mp4toannexb,hevc_mp4toannexb,dump_extra \
  --extra-cflags="-MD -I$MsysNvPrefix/include -I$MsysVcpkgInc" \
  --extra-ldflags="-LIBPATH:$MsysVcpkgLib"; then
  if [ -f ffbuild/config.log ]; then
    echo "=== ffbuild/config.log (ffnvcodec) ===" >&2
    grep -n -C 15 "ffnvcodec" ffbuild/config.log | tail -n 80 >&2 || true
    echo "=== ffbuild/config.log (tail) ===" >&2
    tail -n 60 ffbuild/config.log >&2 || true
  fi
  exit 1
fi
sed -i 's/^#define CC_IDENT .*/#define CC_IDENT "msvc"/' config.h
make -j`$(nproc)
make install
"@

$BashCmdFile = Join-Path $WorkDir "run_build.sh"
[System.IO.File]::WriteAllText($BashCmdFile, ($BashScript -replace "`r`n", "`n"), [System.Text.UTF8Encoding]::new($false))
$MsysBashCmd = Convert-ToMsysPath $BashCmdFile

$env:MSYS2_PATH_TYPE = "inherit"
& $MsysBash -lc "bash '$MsysBashCmd'"
if ($LASTEXITCODE -ne 0) {
    throw "FFmpeg LGPL build failed with exit code $LASTEXITCODE"
}

$OutBin = Join-Path $OutDir "bin"
$OutLib = Join-Path $OutDir "lib"
Get-ChildItem -Path $OutBin -Filter "*.lib" -ErrorAction SilentlyContinue | ForEach-Object {
    Copy-Item $_.FullName $OutLib -Force
}
foreach ($ExtraDllPattern in @("openh264*.dll", "vpx*.dll", "libvpl*.dll", "vpl*.dll")) {
    Get-ChildItem -Path $VcpkgBin -Filter $ExtraDllPattern -ErrorAction SilentlyContinue | ForEach-Object {
        Copy-Item $_.FullName $OutBin -Force
    }
}

[System.IO.File]::WriteAllText($VersionStamp, "$BuildStamp`n", [System.Text.UTF8Encoding]::new($false))
if (-not $KeepWorkDir -and (Test-Path $WorkDir)) {
    Remove-Item -Recurse -Force $WorkDir -ErrorAction SilentlyContinue
}
Write-Host "FFmpeg LGPL Windows x64 SDK ($BuildStamp) built at $OutDir"

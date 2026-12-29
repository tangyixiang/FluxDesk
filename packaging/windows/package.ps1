$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$RootDir = (Resolve-Path "$PSScriptRoot\..\..").Path
$DistDir = Join-Path $RootDir "dist\windows\FluxDesk"
$ZipPath = Join-Path $RootDir "dist\windows\FluxDesk-Windows-x64.zip"
$InstallerPath = Join-Path $RootDir "dist\windows\FluxDesk-Setup-x64.exe"
$NsiScript = Join-Path $PSScriptRoot "installer.nsi"

Write-Host "Building FluxDesk release binaries for Windows..."
cargo build --release -p fluxdesk-gpui -p fluxdesk-cli

if (Test-Path $DistDir) { Remove-Item -Recurse -Force $DistDir }
New-Item -ItemType Directory -Force -Path (Join-Path $DistDir "runtime\easytier") | Out-Null

Copy-Item (Join-Path $RootDir "target\release\fluxdesk-gpui.exe") $DistDir
Copy-Item (Join-Path $RootDir "target\release\fluxdesk-cli.exe") $DistDir

$FfmpegDir = if ($env:FFMPEG_DIR) { $env:FFMPEG_DIR } else { Join-Path $RootDir "third_party\ffmpeg-lgpl-win64" }
$FfmpegBinDir = Join-Path $FfmpegDir "bin"
if (-not (Test-Path $FfmpegBinDir)) {
    throw "FFmpeg LGPL bin directory missing: $FfmpegBinDir. Set FFMPEG_DIR or run scripts/windows/build-ffmpeg-lgpl.ps1."
}
$FfmpegDlls = Get-ChildItem -Path $FfmpegBinDir -Filter "*.dll" -File
$HasAvcodec = $FfmpegDlls | Where-Object { $_.Name -like "avcodec-*.dll" }
$HasAvutil = $FfmpegDlls | Where-Object { $_.Name -like "avutil-*.dll" }
if (-not $HasAvcodec -or -not $HasAvutil) {
    throw "Required FFmpeg LGPL DLLs (avcodec-*.dll / avutil-*.dll) missing in $FfmpegBinDir"
}
foreach ($Dll in $FfmpegDlls) {
    Copy-Item $Dll.FullName $DistDir -Force
}

$EasyTierVersion = "v2.6.4"
$EasyTierUrl = "https://github.com/EasyTier/EasyTier/releases/download/$EasyTierVersion/easytier-windows-x86_64-$EasyTierVersion.zip"
$EasyTierOut = Join-Path $DistDir "runtime\easytier"

function Resolve-EasyTierDir {
    if ($env:EASYTIER_DIR -and (Test-Path (Join-Path $env:EASYTIER_DIR "easytier-core.exe"))) {
        return $env:EASYTIER_DIR
    }

    $SearchRoots = @(
        (Join-Path $RootDir "sidecar\easytier"),
        (Join-Path $RootDir "runtime\easytier"),
        (Join-Path $env:LOCALAPPDATA "fluxdesk\FluxDesk\data\runtime\easytier")
    )
    foreach ($Base in $SearchRoots) {
        if (Test-Path $Base) {
            $CoreHit = Get-ChildItem -Path $Base -Filter "easytier-core.exe" -Recurse -File -ErrorAction SilentlyContinue |
                Sort-Object LastWriteTime -Descending |
                Select-Object -First 1
            if ($CoreHit) {
                $CliHit = Join-Path $CoreHit.DirectoryName "easytier-cli.exe"
                if (Test-Path $CliHit) {
                    return $CoreHit.DirectoryName
                }
            }
        }
    }

    $SidecarCache = Join-Path $RootDir "sidecar\easytier"
    $ZipCache = Join-Path $SidecarCache "easytier-windows-x86_64-$EasyTierVersion.zip"
    New-Item -ItemType Directory -Force -Path $SidecarCache | Out-Null
    Write-Host "Downloading EasyTier $EasyTierVersion runtime from $EasyTierUrl..."
    Invoke-WebRequest -Uri $EasyTierUrl -OutFile $ZipCache
    Expand-Archive -Path $ZipCache -DestinationPath $SidecarCache -Force

    $ExtractedCore = Get-ChildItem -Path $SidecarCache -Filter "easytier-core.exe" -Recurse -File |
        Select-Object -First 1
    if (-not $ExtractedCore) {
        throw "Failed to locate easytier-core.exe after extracting $ZipCache"
    }
    return $ExtractedCore.DirectoryName
}

$ResolvedEasyTierDir = Resolve-EasyTierDir
Write-Host "Bundling EasyTier runtime from $ResolvedEasyTierDir -> $EasyTierOut"

foreach ($RequiredFile in @("easytier-core.exe", "easytier-cli.exe", "Packet.dll")) {
    $Src = Join-Path $ResolvedEasyTierDir $RequiredFile
    if (-not (Test-Path $Src)) {
        throw "Missing required EasyTier runtime file: $Src"
    }
    Copy-Item $Src $EasyTierOut -Force
}

foreach ($OptionalFile in @("wintun.dll", "WinDivert64.sys")) {
    $Src = Join-Path $ResolvedEasyTierDir $OptionalFile
    if (Test-Path $Src) {
        Copy-Item $Src $EasyTierOut -Force
    }
}

if (-not (Test-Path (Join-Path $EasyTierOut "easytier-core.exe")) -or -not (Test-Path (Join-Path $EasyTierOut "easytier-cli.exe"))) {
    throw "EasyTier runtime binaries missing in $EasyTierOut"
}

if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
Compress-Archive -Path "$DistDir\*" -DestinationPath $ZipPath
Write-Host "Created portable archive $ZipPath"

$Makensis = Get-Command makensis -ErrorAction SilentlyContinue
$MakensisPath = if ($Makensis) {
    $Makensis.Source
} elseif (Test-Path "C:\Program Files (x86)\NSIS\makensis.exe") {
    "C:\Program Files (x86)\NSIS\makensis.exe"
} else {
    $null
}
if ($MakensisPath) {
    if (Test-Path $InstallerPath) { Remove-Item -Force $InstallerPath }
    & $MakensisPath "/INPUTCHARSET" "UTF8" "/DDIST_DIR=$DistDir" "/DOUT_FILE=$InstallerPath" $NsiScript
    Write-Host "Created NSIS installer $InstallerPath"
} else {
    Write-Host "makensis not found; skipped NSIS installer generation"
}

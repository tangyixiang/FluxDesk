$ErrorActionPreference = "Stop"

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

if ($env:EASYTIER_DIR -and (Test-Path $env:EASYTIER_DIR)) {
    $EasyTierOut = Join-Path $DistDir "runtime\easytier"
    Copy-Item (Join-Path $env:EASYTIER_DIR "easytier-core.exe") $EasyTierOut
    Copy-Item (Join-Path $env:EASYTIER_DIR "easytier-cli.exe") $EasyTierOut
    Copy-Item (Join-Path $env:EASYTIER_DIR "Packet.dll") $EasyTierOut
    $WintunPath = Join-Path $env:EASYTIER_DIR "wintun.dll"
    if (Test-Path $WintunPath) {
        Copy-Item $WintunPath $EasyTierOut
    }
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
    & $MakensisPath "/DDIST_DIR=$DistDir" "/DOUT_FILE=$InstallerPath" $NsiScript
    Write-Host "Created NSIS installer $InstallerPath"
} else {
    Write-Host "makensis not found; skipped NSIS installer generation"
}

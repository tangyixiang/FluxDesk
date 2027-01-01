param(
    [Parameter(Mandatory = $true)]
    [string]$OutPath
)

$ErrorActionPreference = "Stop"

$StubDir = $PSScriptRoot
$SourceFile = Join-Path $StubDir "packet_stub.c"
$DefFile = Join-Path $StubDir "packet_stub.def"
$OutPath = [System.IO.Path]::GetFullPath($OutPath)
$OutDir = Split-Path -Parent $OutPath
if (-not (Test-Path $OutDir)) {
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
}

$BuildTemp = Join-Path ([System.IO.Path]::GetTempPath()) ("fluxdesk-packet-stub-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $BuildTemp | Out-Null

function Invoke-MsvcCompile([string]$TempDir) {
    $ObjPath = Join-Path $TempDir "packet_stub.obj"
    $ClCmd = Get-Command cl.exe -ErrorAction SilentlyContinue
    if ($ClCmd) {
        & $ClCmd.Source /nologo /O2 /W4 /WX /GS- /std:c11 /LD $SourceFile "/Fo:$ObjPath" "/Fe:$OutPath" /link /NOLOGO /NODEFAULTLIB /ENTRY:DllMain "/DEF:$DefFile" /NOIMPLIB /NOEXP /OPT:REF /OPT:ICF
        if ($LASTEXITCODE -ne 0) {
            throw "MSVC cl.exe failed to build Packet.dll stub (exit code $LASTEXITCODE)"
        }
        return
    }

    $VsWhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    if (-not (Test-Path $VsWhere)) {
        throw "Neither cl.exe in PATH nor vswhere.exe found; cannot compile Packet.dll stub."
    }
    $VsPath = (& $VsWhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Select-Object -First 1)
    if (-not $VsPath) {
        throw "Visual Studio C++ x64 build tools not found; cannot compile Packet.dll stub."
    }
    $VcVars = Join-Path $VsPath "VC\Auxiliary\Build\vcvars64.bat"
    if (-not (Test-Path $VcVars)) {
        throw "vcvars64.bat not found under $VsPath"
    }

    $BatPath = Join-Path $TempDir "compile_stub.bat"
    $BatContent = @"
@echo off
call "$VcVars" >nul
if errorlevel 1 exit /b %errorlevel%
cl.exe /nologo /O2 /W4 /WX /GS- /std:c11 /LD "$SourceFile" "/Fo:$ObjPath" "/Fe:$OutPath" /link /NOLOGO /NODEFAULTLIB /ENTRY:DllMain "/DEF:$DefFile" /NOIMPLIB /NOEXP /OPT:REF /OPT:ICF
exit /b %errorlevel%
"@
    [System.IO.File]::WriteAllText($BatPath, $BatContent, [System.Text.Encoding]::ASCII)
    & cmd.exe /c "`"$BatPath`""
    if ($LASTEXITCODE -ne 0) {
        throw "vcvars64 + cl.exe failed to build Packet.dll stub (exit code $LASTEXITCODE)"
    }
}

try {
    Invoke-MsvcCompile -TempDir $BuildTemp
    if (-not (Test-Path $OutPath) -or (Get-Item $OutPath).Length -eq 0) {
        throw "Packet.dll stub output missing or empty: $OutPath"
    }
    Write-Host "Built zero-dependency Packet.dll stub at $OutPath ($((Get-Item $OutPath).Length) bytes)"
} finally {
    if (Test-Path $BuildTemp) {
        Remove-Item -Recurse -Force $BuildTemp -ErrorAction SilentlyContinue
    }
}

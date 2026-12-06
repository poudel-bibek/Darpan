<#
.SYNOPSIS
Builds Darpan for Windows: darpan-net.exe (Go sidecar), Darpan.exe (Rust Win32/D3D11/MF viewer),
runs self-tests, checks binaries for local user-path leaks, and packages a portable .zip and
Inno Setup installer (Darpan-Setup.exe) when iscc is available.

.EXAMPLE
pwsh windows/build.ps1
pwsh windows/build.ps1 -Arch arm64 -Version 1.5.0
#>
[CmdletBinding()]
param(
    [ValidateSet('x64', 'arm64')]
    [string]$Arch = $(if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }),
    [string]$Version = '',
    [switch]$SkipSelfTest,
    [switch]$SkipInstaller
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$WinDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$Root = Split-Path -Parent $WinDir
$Dist = Join-Path $Root 'dist'
$Stage = Join-Path $Dist "Darpan-$Arch"

$GoArch = if ($Arch -eq 'arm64') { 'arm64' } else { 'amd64' }
$RustTarget = if ($Arch -eq 'arm64') { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }

# Determine GitHub repository ("owner/name") for self-update checks.
$Repo = $env:DARPAN_REPO
if (-not $Repo) {
    $OriginUrl = (& git -C $Root remote get-url origin 2>$null)
    if ($OriginUrl) {
        $Repo = ($OriginUrl.Trim() -replace '^(git@github\.com:|https://github\.com/)', '' -replace '\.git$', '')
    }
}
if ($Repo -and $Repo -notmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') {
    throw "Can't parse GitHub repository '$Repo' (set DARPAN_REPO=owner/name)"
}

# Resolve app version from windows/Cargo.toml (or mac/Sources/DarpanCore/Auth.swift fallback).
if (-not $Version) {
    $CargoToml = Join-Path $WinDir 'Cargo.toml'
    if (Test-Path $CargoToml) {
        $m = [regex]::Match((Get-Content -Raw $CargoToml), '(?m)^\s*version\s*=\s*"([^"]+)"')
        if ($m.Success) { $Version = $m.Groups[1].Value }
    }
}
if (-not $Version) {
    $AuthSwift = Join-Path $Root 'mac\Sources\DarpanCore\Auth.swift'
    if (Test-Path $AuthSwift) {
        $m = [regex]::Match((Get-Content -Raw $AuthSwift), 'static let string = "([^"]+)"')
        if ($m.Success) { $Version = $m.Groups[1].Value }
    }
}
if (-not $Version) { $Version = '1.5.0' }

Write-Host "==> Darpan for Windows v$Version ($Arch / $RustTarget)"

# 1) Ensure multi-size Darpan.ico exists
$IcoPath = Join-Path $WinDir 'packaging\Darpan.ico'
if (-not (Test-Path $IcoPath)) {
    Write-Host "==> icon"
    $Py = Get-Command python, python3 -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $Py) { throw "Darpan.ico missing and python not found to run windows/packaging/make-ico.py" }
    & $Py.Source (Join-Path $WinDir 'packaging\make-ico.py') --out $IcoPath
    if ($LASTEXITCODE -ne 0) { throw "make-ico.py failed" }
}

New-Item -ItemType Directory -Force -Path $Dist | Out-Null
if (Test-Path $Stage) { Remove-Item -Recurse -Force $Stage }
New-Item -ItemType Directory -Force -Path $Stage | Out-Null

# 2) Build pure-Go darpan-net.exe sidecar (path-stripped, no console window)
Write-Host "==> darpan-net.exe ($GoArch)"
$TailnetDir = Join-Path $WinDir 'tailnet'
$NetExe = Join-Path $Stage 'darpan-net.exe'
Push-Location $TailnetDir
try {
    $env:CGO_ENABLED = '0'
    $env:GOOS = 'windows'
    $env:GOARCH = $GoArch
    & go build -trimpath -ldflags='-s -w -H=windowsgui' -o $NetExe .
    if ($LASTEXITCODE -ne 0) { throw "go build darpan-net.exe failed" }
} finally {
    Pop-Location
}

# 3) Build Rust Darpan.exe with local path stripping
$AppManifest = Join-Path $WinDir 'crates\darpan-win\Cargo.toml'
if (-not (Test-Path $AppManifest)) {
    throw "darpan-win crate not found at $AppManifest (build.ps1 requires the darpan-win executable crate)"
}
Write-Host "==> Darpan.exe ($RustTarget)"
$CargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$RemapFlags = @(
    "--remap-path-prefix=$Root="
    "--remap-path-prefix=$CargoHome=/cargo"
)
if ($env:USERPROFILE) {
    $RemapFlags += "--remap-path-prefix=$($env:USERPROFILE)="
}
$OldEncodedRustFlags = $env:CARGO_ENCODED_RUSTFLAGS
$OldRepo = $env:DARPAN_REPO
$Sep = [string][char]0x1f
$ExistingFlags = @()
if ($OldEncodedRustFlags) {
    $ExistingFlags = $OldEncodedRustFlags -split [regex]::Escape($Sep)
} elseif ($env:RUSTFLAGS) {
    $ExistingFlags = ($env:RUSTFLAGS -split '\s+') | Where-Object { $_ }
}
Push-Location $WinDir
try {
    $env:CARGO_ENCODED_RUSTFLAGS = (@($ExistingFlags) + $RemapFlags) -join $Sep
    if ($Repo) { $env:DARPAN_REPO = $Repo }
    & cargo build --release --target $RustTarget -p darpan-win
    if ($LASTEXITCODE -ne 0) { throw "cargo build darpan-win failed" }
} finally {
    if ($null -eq $OldEncodedRustFlags) {
        Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
    } else {
        $env:CARGO_ENCODED_RUSTFLAGS = $OldEncodedRustFlags
    }
    if ($null -eq $OldRepo) {
        Remove-Item Env:DARPAN_REPO -ErrorAction SilentlyContinue
    } else {
        $env:DARPAN_REPO = $OldRepo
    }
    Pop-Location
}

$BuiltExe = Join-Path $WinDir "target\$RustTarget\release\darpan-win.exe"
if (-not (Test-Path $BuiltExe)) {
    $BuiltExe = Join-Path $WinDir "target\$RustTarget\release\Darpan.exe"
}
if (-not (Test-Path $BuiltExe)) {
    throw "Expected compiled executable not found under windows/target/$RustTarget/release/"
}
$DarpanExe = Join-Path $Stage 'Darpan.exe'
Copy-Item -Force $BuiltExe $DarpanExe

$LicenseSrc = Join-Path $Root 'LICENSE'
if (Test-Path $LicenseSrc) { Copy-Item -Force $LicenseSrc (Join-Path $Stage 'LICENSE') }

# 4) Run self-tests on matching host architecture
if (-not $SkipSelfTest) {
    $HostArch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }
    if ($Arch -eq $HostArch) {
        Write-Host "==> Darpan.exe --self-test"
        & $DarpanExe --self-test
        if ($LASTEXITCODE -ne 0) { throw "Darpan.exe --self-test failed with exit code $LASTEXITCODE" }
    } else {
        Write-Host "==> skipping --self-test (cross-building $Arch on $HostArch host)"
    }
}

# 5) Scan binaries for leaked local home/workspace paths
Write-Host "==> checking binaries for local path leaks"
$Needles = @()
if ($env:USERPROFILE) {
    $Needles += $env:USERPROFILE
    $Needles += ($env:USERPROFILE -replace '\\', '/')
}
if ($env:USERNAME -and $env:USERNAME.Length -ge 3) {
    $Needles += "Users\$($env:USERNAME)"
    $Needles += "Users/$($env:USERNAME)"
}
$Needles = $Needles | Where-Object { $_ } | Select-Object -Unique

foreach ($Bin in @($DarpanExe, $NetExe)) {
    $RawText = [System.Text.Encoding]::ASCII.GetString([System.IO.File]::ReadAllBytes($Bin))
    foreach ($Needle in $Needles) {
        if ($RawText.IndexOf($Needle, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw "Binary $(Split-Path -Leaf $Bin) contains local path string '$Needle'"
        }
    }
}

# 6) Portable zip
$ZipPath = Join-Path $Dist "Darpan-win-$Arch.zip"
if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
Write-Host "==> $ZipPath"
Compress-Archive -Path (Join-Path $Stage '*') -DestinationPath $ZipPath -Force
$ZipHash = (Get-FileHash -Algorithm SHA256 $ZipPath).Hash.ToLowerInvariant()
Write-Host "$ZipHash  $(Split-Path -Leaf $ZipPath)"

# 7) Inno Setup installer (if iscc is installed)
if (-not $SkipInstaller) {
    $Iscc = Get-Command iscc -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty Source
    if (-not $Iscc) {
        foreach ($Candidate in @(
            "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
            "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
            "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
        )) {
            if (Test-Path $Candidate) { $Iscc = $Candidate; break }
        }
    }
    if ($Iscc) {
        $SetupBase = if ($Arch -eq 'arm64') { 'Darpan-Setup-arm64' } else { 'Darpan-Setup' }
        Write-Host "==> $Dist\$SetupBase.exe"
        & $Iscc "/DMyAppVersion=$Version" "/DMyArch=$Arch" "/DStageDir=$Stage" "/DOutDir=$Dist" "/DOutBaseName=$SetupBase" (Join-Path $WinDir 'packaging\darpan.iss')
        if ($LASTEXITCODE -ne 0) { throw "ISCC failed" }
        $SetupPath = Join-Path $Dist "$SetupBase.exe"
        $SetupHash = (Get-FileHash -Algorithm SHA256 $SetupPath).Hash.ToLowerInvariant()
        Write-Host "$SetupHash  $(Split-Path -Leaf $SetupPath)"
    } else {
        Write-Host "==> iscc not found; skipping Inno Setup installer (portable zip built)"
    }
}

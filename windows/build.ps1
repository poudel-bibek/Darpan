<#
.SYNOPSIS
Builds Darpan for Windows: darpan-net.exe (Go sidecar), Darpan.exe (Full App viewer), and
darpan-host.exe (Host daemon), runs self-tests, checks every binary for local path leaks, and
packages cleanly separated Full App and Host Only release artifacts (.zip, Inno Setup .exe,
and SHA256SUMS.txt).

.EXAMPLE
pwsh windows/build.ps1
pwsh windows/build.ps1 -Arch arm64 -Edition all -Version 2.1.0
pwsh windows/build.ps1 -Arch x64 -Edition host -Version 2.1.0
#>
[CmdletBinding()]
param(
    [ValidateSet('x64', 'arm64')]
    [string]$Arch = $(if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }),
    [ValidateSet('all', 'full', 'host')]
    [string]$Edition = 'all',
    [string]$Version = '2.2.4',
    [switch]$SkipSelfTest,
    [switch]$SkipInstaller
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$WinDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$Root = Split-Path -Parent $WinDir
$Dist = Join-Path $Root 'dist'
$BinDir = Join-Path $Dist "_bin-$Arch"

$GoArch = if ($Arch -eq 'arm64') { 'arm64' } else { 'amd64' }
$RustTarget = if ($Arch -eq 'arm64') { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }

$BuildFull = ($Edition -eq 'all' -or $Edition -eq 'full')
$BuildHost = ($Edition -eq 'all' -or $Edition -eq 'host')
$NeedViewer = $BuildFull
$NeedHost = ($BuildFull -or $BuildHost)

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

# Resolve app version (defaults to 2.1.0; pass -Version '' to auto-read windows/Cargo.toml).
if (-not $Version) {
    $CargoToml = Join-Path $WinDir 'Cargo.toml'
    if (Test-Path $CargoToml) {
        $m = [regex]::Match((Get-Content -Raw $CargoToml), '(?m)^\s*version\s*=\s*"([^"]+)"')
        if ($m.Success) { $Version = $m.Groups[1].Value }
    }
}
if (-not $Version) { $Version = '2.2.4' }
if ($Version -notmatch '^\d+\.\d+\.\d+$') {
    throw "Version must look like 2.1.0 (got '$Version')"
}

Write-Host "==> Darpan for Windows v$Version ($Arch / edition=$Edition / $RustTarget)"

# Upfront crate availability checks
if ($NeedViewer) {
    $WinManifest = Join-Path $WinDir 'crates\darpan-win\Cargo.toml'
    if (-not (Test-Path $WinManifest)) {
        throw "darpan-win crate not found at $WinManifest (required for -Edition $Edition)"
    }
}
if ($NeedHost) {
    $HostManifest = Join-Path $WinDir 'crates\darpan-host\Cargo.toml'
    if (-not (Test-Path $HostManifest)) {
        throw "darpan-host crate not found at $HostManifest (required for -Edition $Edition)"
    }
}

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
if (Test-Path $BinDir) { Remove-Item -Recurse -Force $BinDir }
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

$BuiltBins = @()

# 2) Build pure-Go darpan-net.exe sidecar (path-stripped, no console window)
Write-Host "==> darpan-net.exe ($GoArch)"
$TailnetDir = Join-Path $WinDir 'tailnet'
$NetExe = Join-Path $BinDir 'darpan-net.exe'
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
$BuiltBins += $NetExe
$NetSha256 = (Get-FileHash -Algorithm SHA256 $NetExe).Hash.ToLowerInvariant()
Write-Host "    darpan-net.exe sha256: $NetSha256"

# 3) Build Rust executables with local path stripping (CARGO_ENCODED_RUSTFLAGS handles spaces)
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
$OldNetSha256 = $env:DARPAN_NET_SHA256
$Sep = [string][char]0x1f
$ExistingFlags = @()
if ($OldEncodedRustFlags) {
    $ExistingFlags = $OldEncodedRustFlags -split [regex]::Escape($Sep)
} elseif ($env:RUSTFLAGS) {
    $ExistingFlags = ($env:RUSTFLAGS -split '\s+') | Where-Object { $_ }
}

$DarpanExe = $null
$HostExe = $null

Push-Location $WinDir
try {
    $env:CARGO_ENCODED_RUSTFLAGS = (@($ExistingFlags) + $RemapFlags) -join $Sep
    if ($Repo) { $env:DARPAN_REPO = $Repo }
    $env:DARPAN_NET_SHA256 = $NetSha256

    if ($NeedViewer) {
        Write-Host "==> Darpan.exe ($RustTarget)"
        & cargo build --release --target $RustTarget -p darpan-win
        if ($LASTEXITCODE -ne 0) { throw "cargo build darpan-win failed" }
    }
    if ($NeedHost) {
        Write-Host "==> darpan-host.exe ($RustTarget)"
        & cargo build --release --target $RustTarget -p darpan-host
        if ($LASTEXITCODE -ne 0) { throw "cargo build darpan-host failed" }
    }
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
    if ($null -eq $OldNetSha256) {
        Remove-Item Env:DARPAN_NET_SHA256 -ErrorAction SilentlyContinue
    } else {
        $env:DARPAN_NET_SHA256 = $OldNetSha256
    }
    Pop-Location
}

if ($NeedViewer) {
    $BuiltViewer = Join-Path $WinDir "target\$RustTarget\release\darpan-win.exe"
    if (-not (Test-Path $BuiltViewer)) {
        $BuiltViewer = Join-Path $WinDir "target\$RustTarget\release\Darpan.exe"
    }
    if (-not (Test-Path $BuiltViewer)) {
        throw "Expected Darpan.exe not found under windows/target/$RustTarget/release/"
    }
    $DarpanExe = Join-Path $BinDir 'Darpan.exe'
    Copy-Item -Force $BuiltViewer $DarpanExe
    $BuiltBins += $DarpanExe
}

if ($NeedHost) {
    $BuiltHost = Join-Path $WinDir "target\$RustTarget\release\darpan-host.exe"
    if (-not (Test-Path $BuiltHost)) {
        throw "Expected darpan-host.exe not found under windows/target/$RustTarget/release/"
    }
    $HostExe = Join-Path $BinDir 'darpan-host.exe'
    Copy-Item -Force $BuiltHost $HostExe
    $BuiltBins += $HostExe
}

# 4) Run self-tests synchronously on matching host architecture.
# Release Darpan.exe / darpan-host.exe use windows_subsystem = "windows", so invoking them
# directly with `&` in PowerShell returns asynchronously without waiting or setting $LASTEXITCODE.
# System.Diagnostics.Process with redirected stdio sets STARTF_USESTDHANDLES and waits for exit.
function Invoke-SelfTest {
    param(
        [Parameter(Mandatory)][string]$ExePath,
        [Parameter(Mandatory)][string]$Label
    )
    Write-Host "==> $Label --self-test"
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $ExePath
    $psi.Arguments = '--self-test'
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $proc = [System.Diagnostics.Process]::Start($psi)
    if ($null -eq $proc) {
        throw "Failed to launch $Label --self-test ($ExePath)"
    }
    try {
        $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
        $stderrTask = $proc.StandardError.ReadToEndAsync()
        $proc.WaitForExit()
        $outText = $stdoutTask.GetAwaiter().GetResult()
        $errText = $stderrTask.GetAwaiter().GetResult()
        if ($outText) { Write-Host $outText.TrimEnd([char[]]"`r`n") }
        if ($errText) { [Console]::Error.WriteLine($errText.TrimEnd([char[]]"`r`n")) }
        if ($proc.ExitCode -ne 0) {
            throw "$Label --self-test failed with exit code $($proc.ExitCode)"
        }
    } finally {
        $proc.Dispose()
    }
}

if (-not $SkipSelfTest) {
    $HostArch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }
    if ($Arch -eq $HostArch) {
        if ($DarpanExe) {
            Invoke-SelfTest -ExePath $DarpanExe -Label 'Darpan.exe'
        }
        if ($HostExe) {
            Invoke-SelfTest -ExePath $HostExe -Label 'darpan-host.exe'
        }
    } else {
        Write-Host "==> skipping --self-test (cross-building $Arch on $HostArch host)"
    }
}

# 5) Scan every built binary for leaked local home/workspace paths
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

foreach ($Bin in $BuiltBins) {
    $RawText = [System.Text.Encoding]::ASCII.GetString([System.IO.File]::ReadAllBytes($Bin))
    foreach ($Needle in $Needles) {
        if ($RawText.IndexOf($Needle, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw "Binary $(Split-Path -Leaf $Bin) contains local path string '$Needle'"
        }
    }
}

# Locate Inno Setup compiler once (if needed)
$Iscc = $null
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
    if (-not $Iscc) {
        Write-Host "==> iscc not found; skipping Inno Setup installers (portable zips will be built)"
    }
}

$LicenseSrc = Join-Path $Root 'LICENSE'
$IssPath = Join-Path $WinDir 'packaging\darpan.iss'

function Package-Edition {
    param(
        [string]$Ed,
        [string]$StageName,
        [string]$ZipName,
        [string]$SetupBase,
        [string[]]$Files
    )
    $StagePath = Join-Path $Dist $StageName
    if (Test-Path $StagePath) { Remove-Item -Recurse -Force $StagePath }
    New-Item -ItemType Directory -Force -Path $StagePath | Out-Null

    foreach ($F in $Files) {
        Copy-Item -Force $F $StagePath
    }
    if (Test-Path $LicenseSrc) {
        Copy-Item -Force $LicenseSrc (Join-Path $StagePath 'LICENSE')
    }

    $ZipPath = Join-Path $Dist $ZipName
    if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
    Write-Host "==> $ZipPath"
    Compress-Archive -Path (Join-Path $StagePath '*') -DestinationPath $ZipPath -Force
    $ZipHash = (Get-FileHash -Algorithm SHA256 $ZipPath).Hash.ToLowerInvariant()
    Write-Host "$ZipHash  $ZipName"

    if ($Iscc) {
        Write-Host "==> $Dist\$SetupBase.exe"
        & $Iscc "/DMyEdition=$Ed" "/DMyAppVersion=$Version" "/DMyArch=$Arch" "/DStageDir=$StagePath" "/DOutDir=$Dist" "/DOutBaseName=$SetupBase" $IssPath
        if ($LASTEXITCODE -ne 0) { throw "ISCC failed for edition=$Ed ($SetupBase)" }
        $SetupPath = Join-Path $Dist "$SetupBase.exe"
        $SetupHash = (Get-FileHash -Algorithm SHA256 $SetupPath).Hash.ToLowerInvariant()
        Write-Host "$SetupHash  $SetupBase.exe"
    }
}

# 6) Package cleanly separated release artifacts
if ($BuildFull) {
    Package-Edition -Ed 'full' -StageName "Darpan-$Arch" -ZipName "Darpan-Windows-Full-$Arch.zip" -SetupBase "Darpan-Windows-Full-$Arch" -Files @($DarpanExe, $HostExe, $NetExe)
}
if ($BuildHost) {
    Package-Edition -Ed 'host' -StageName "Darpan-Host-$Arch" -ZipName "Darpan-Windows-Host-$Arch.zip" -SetupBase "Darpan-Windows-Host-$Arch" -Files @($HostExe, $NetExe)
}

Remove-Item -Recurse -Force $BinDir -ErrorAction SilentlyContinue

# 7) Emit SHA256SUMS.txt over packaged Windows release artifacts in dist/
$SumFiles = @(Get-ChildItem -Path $Dist -File | Where-Object {
    $_.Name -match '^Darpan-Windows-(?:Full|Host)-(?:x64|arm64)\.(?:exe|zip)$'
} | Sort-Object Name)

if ($SumFiles.Count -gt 0) {
    $SumsPath = Join-Path $Dist 'SHA256SUMS.txt'
    $Lines = @(foreach ($Item in $SumFiles) {
        $Hash = (Get-FileHash -Algorithm SHA256 $Item.FullName).Hash.ToLowerInvariant()
        "$Hash  $($Item.Name)"
    })
    [System.IO.File]::WriteAllText($SumsPath, ($Lines -join "`n") + "`n", [System.Text.UTF8Encoding]::new($false))
    Write-Host "==> $SumsPath ($($SumFiles.Count) artifacts)"
}

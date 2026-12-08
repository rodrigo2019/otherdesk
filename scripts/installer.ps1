[CmdletBinding()]
param(
    # Use the executables already in target\release instead of building them.
    [switch]$SkipBuild,
    # Leave WinFsp out (no download; its box isn't offered).
    [switch]$NoWinFsp
)

# Build Otherdesk's setup into dist\installer:
#
#     Otherdesk-<version>-x64-setup.exe
#
#     .\scripts\installer.ps1
#
# Needs Inno Setup 6.6 or later (https://jrsoftware.org/isdl.php). The
# first run downloads WinFsp's installer from its GitHub release into
# installer\deps and checks it against the SHA-256 pinned below.

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

# WinFsp, for other computers' files in Explorer. To update it, take the
# .msi and its sha256 from https://github.com/winfsp/winfsp/releases/latest.
$winFspUrl = "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi"
$winFspSha256 = "36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19"

function Invoke-Native([string]$Description, [scriptblock]$Command) {
    # Windows PowerShell turns a program's stderr (cargo's progress) into
    # errors that "Stop" would end the script on: the exit code decides.
    $ErrorActionPreference = "Continue"
    & $Command 2>&1 | ForEach-Object { Write-Host $_ }
    if ($LASTEXITCODE -ne 0) {
        throw "$Description failed with exit code $LASTEXITCODE."
    }
}

function Get-WorkspaceVersion {
    $inPackage = $false
    foreach ($line in Get-Content -LiteralPath (Join-Path $root "Cargo.toml")) {
        if ($line -match '^\[(.+)\]') { $inPackage = $Matches[1] -eq "workspace.package" }
        elseif ($inPackage -and $line -match '^version\s*=\s*"([^"]+)"') { return $Matches[1] }
    }
    throw "No [workspace.package] version in Cargo.toml."
}

function Get-InnoSetupCompiler {
    $command = Get-Command "ISCC.exe" -ErrorAction SilentlyContinue
    if ($null -ne $command) { return $command.Source }
    foreach ($candidate in @(
        "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        "C:\Program Files\Inno Setup 6\ISCC.exe",
        (Join-Path $env:LOCALAPPDATA "Programs\Inno Setup 6\ISCC.exe")
    )) {
        if (Test-Path -LiteralPath $candidate) { return $candidate }
    }
    throw "Inno Setup 6 (ISCC.exe) was not found. Install Inno Setup 6.6 or later from https://jrsoftware.org/isdl.php."
}

function Get-WinFsp {
    $deps = Join-Path $root "installer\deps"
    $msi = Join-Path $deps ([IO.Path]::GetFileName($winFspUrl))
    if (-not (Test-Path -LiteralPath $msi)) {
        New-Item -ItemType Directory -Force -Path $deps | Out-Null
        Write-Host "Downloading $winFspUrl..."
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -UseBasicParsing -Uri $winFspUrl -OutFile "$msi.part"
        Move-Item -LiteralPath "$msi.part" -Destination $msi -Force
    }
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $msi).Hash.ToLowerInvariant()
    if ($hash -ne $winFspSha256) {
        Remove-Item -LiteralPath $msi -Force
        throw "$msi has SHA-256 $hash, not $winFspSha256; deleted it."
    }
    return $msi
}

$version = Get-WorkspaceVersion

if (-not $SkipBuild) {
    Push-Location $root
    try {
        Invoke-Native "cargo build" { cargo build --release --locked -p otherdesk-app -p otherdesk }
    } finally {
        Pop-Location
    }
}
foreach ($exe in @("otherdesk-app.exe", "otherdesk.exe")) {
    $path = Join-Path $root "target\release\$exe"
    if (-not (Test-Path -LiteralPath $path)) {
        throw "There is no $path. Run without -SkipBuild."
    }
}

$defines = @("/DMyAppVersion=$version")
if (-not $NoWinFsp) {
    $defines += "/DWinFspMsi=$(Get-WinFsp)"
}

$iscc = Get-InnoSetupCompiler
Invoke-Native "Inno Setup" { & $iscc /Q @defines (Join-Path $root "installer\Otherdesk.iss") }

$setup = Join-Path $root "dist\installer\Otherdesk-$version-x64-setup.exe"
if (-not (Test-Path -LiteralPath $setup)) {
    throw "Inno Setup reported success but there is no $setup."
}
Write-Host "Wrote $setup."

[CmdletBinding()]
param(
    # Use the executables already in target\<triple>\release instead of
    # building them.
    [switch]$SkipBuild,
    # Leave WinFsp out (no download; its box isn't offered).
    [switch]$NoWinFsp,
    # Build only these architectures; both by default.
    [ValidateSet("x64", "arm64")]
    [string[]]$Architecture = @("x64", "arm64")
)

# Build Otherdesk's setups into dist\installer, one per processor:
#
#     Otherdesk-<version>-x64-setup.exe    Intel and AMD
#     Otherdesk-<version>-arm64-setup.exe  ARM (Snapdragon)
#
#     .\scripts\installer.ps1
#
# Each is built for its own target, whatever this computer's processor, and
# its programs are checked to be for that processor before packaging. Needs
# Inno Setup 6.6 or later (https://jrsoftware.org/isdl.php), and the Rust
# targets and MSVC build tools of both (`rustup target add
# x86_64-pc-windows-msvc aarch64-pc-windows-msvc`; Visual Studio's "MSVC
# x64/x86" and "MSVC ARM64" build tools, and "C++ Clang tools for Windows"
# for ARM64). The first run downloads WinFsp's
# installer from its GitHub release into installer\deps and checks it
# against the SHA-256 pinned below; the same one serves both.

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

# ring (under iroh's TLS) compiles C for ARM64 with clang. Visual Studio's
# "C++ Clang tools" component has one; put it on PATH when none is there.
function Add-Clang {
    if ($null -ne (Get-Command "clang.exe" -ErrorAction SilentlyContinue)) { return }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    $installs = @()
    if (Test-Path -LiteralPath $vswhere) {
        $installs = @(& $vswhere -products * -all -property installationPath)
    }
    $hostDir = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "ARM64\bin" } else { "x64\bin" }
    foreach ($install in $installs) {
        foreach ($dir in @($hostDir, "bin")) {
            $bin = Join-Path $install "VC\Tools\Llvm\$dir"
            if (Test-Path -LiteralPath (Join-Path $bin "clang.exe")) {
                $env:PATH = "$bin;$env:PATH"
                return
            }
        }
    }
    throw "clang was not found; the ARM64 build needs it. Add Visual Studio's ""C++ Clang tools for Windows"" component."
}

# Each setup's Rust target, and the machine its programs' PE header must
# name (IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64).
$targets = @{
    "x64"   = @{ Triple = "x86_64-pc-windows-msvc"; Machine = 0x8664 }
    "arm64" = @{ Triple = "aarch64-pc-windows-msvc"; Machine = 0xAA64 }
}

# The processor an .exe is built for, from its PE header.
function Get-ExeMachine([string]$Path) {
    $bytes = [IO.File]::ReadAllBytes($Path)
    $pe = [BitConverter]::ToInt32($bytes, 0x3C)
    return [BitConverter]::ToUInt16($bytes, $pe + 4)
}

$version = Get-WorkspaceVersion
$wizard = Join-Path $root "installer\Otherdesk.iss"
$iscc = Get-InnoSetupCompiler
$winFsp = if ($NoWinFsp) { $null } else { Get-WinFsp }

foreach ($arch in $Architecture) {
    $triple = $targets[$arch].Triple
    if (-not $SkipBuild) {
        if ($arch -eq "arm64") { Add-Clang }
        Push-Location $root
        try {
            Invoke-Native "cargo build ($arch)" {
                cargo build --release --locked --target $triple -p otherdesk-app -p otherdesk
            }
        } finally {
            Pop-Location
        }
    }
    foreach ($exe in @("otherdesk-app.exe", "otherdesk.exe")) {
        $path = Join-Path $root "target\$triple\release\$exe"
        if (-not (Test-Path -LiteralPath $path)) {
            throw "There is no $path. Run without -SkipBuild."
        }
        $machine = Get-ExeMachine $path
        if ($machine -ne $targets[$arch].Machine) {
            throw ("{0} is built for machine 0x{1:X4}, not {2}." -f $path, $machine, $arch)
        }
    }

    $defines = @("/DMyAppVersion=$version", "/DMyArch=$arch")
    if ($null -ne $winFsp) {
        $defines += "/DWinFspMsi=$winFsp"
    }
    Invoke-Native "Inno Setup ($arch)" { & $iscc /Q @defines $wizard }

    $setup = Join-Path $root "dist\installer\Otherdesk-$version-$arch-setup.exe"
    if (-not (Test-Path -LiteralPath $setup)) {
        throw "Inno Setup reported success but there is no $setup."
    }
    Write-Host "Wrote $setup."
}

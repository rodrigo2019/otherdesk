[CmdletBinding()]
param(
    # Use the executables already in target\<triple>\release instead of
    # building them.
    [switch]$SkipBuild,
    # Leave WinFsp out (no download; its box isn't offered).
    [switch]$NoWinFsp,
    # Leave the virtual display driver out, the same way.
    [switch]$NoVirtualDisplay,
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
# against the SHA-256 pinned below; the same one serves both. The virtual
# display driver comes the same way, for the x64 setup only.
#
# Next to each setup, <setup>.build.json says which commit it was built
# from: scripts\release.ps1 publishes no other. Nothing is noted when there
# are uncommitted changes, or with -SkipBuild for programs built elsewhere.

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

# WinFsp, for other computers' files in Explorer. To update it, take the
# .msi and its sha256 from https://github.com/winfsp/winfsp/releases/latest.
$winFspUrl = "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi"
$winFspSha256 = "36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19"

# The virtual display driver (MIT, its license in installer\licenses), for
# showing a computer at the size of the screen it is watched on. x64 only:
# on ARM64 Windows has refused to install it, or not shown its monitor. To
# update it, take the "x64.Driver.Only" .zip and its sha256 from
# https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/latest.
$virtualDisplayUrl = "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/26.12.3/VirtualDisplayDriver-x64.Driver.Only.zip"
$virtualDisplayFile = "VirtualDisplayDriver-26.12.3-x64.zip"
$virtualDisplaySha256 = "9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066"

. (Join-Path $PSScriptRoot "clang.ps1")
. (Join-Path $PSScriptRoot "build-record.ps1")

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

# The file from $Url, kept in installer\deps as $Name, once it is known to
# be the one pinned.
function Get-Dependency([string]$Url, [string]$Name, [string]$Sha256) {
    $deps = Join-Path $root "installer\deps"
    $file = Join-Path $deps $Name
    if (-not (Test-Path -LiteralPath $file)) {
        New-Item -ItemType Directory -Force -Path $deps | Out-Null
        Write-Host "Downloading $Url..."
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile "$file.part"
        Move-Item -LiteralPath "$file.part" -Destination $file -Force
    }
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash.ToLowerInvariant()
    if ($hash -ne $Sha256) {
        Remove-Item -LiteralPath $file -Force
        throw "$file has SHA-256 $hash, not $Sha256; deleted it."
    }
    return $file
}

function Get-WinFsp {
    return Get-Dependency $winFspUrl ([IO.Path]::GetFileName($winFspUrl)) $winFspSha256
}

# The folder with the virtual display driver, fresh from its .zip.
function Get-VirtualDisplay {
    $zip = Get-Dependency $virtualDisplayUrl $virtualDisplayFile $virtualDisplaySha256
    $dir = Join-Path $root "installer\deps\virtual-display-x64"
    Expand-Archive -LiteralPath $zip -DestinationPath $dir -Force
    foreach ($name in @("MttVDD.inf", "MttVDD.cat", "MttVDD.dll")) {
        if (-not (Test-Path -LiteralPath (Join-Path $dir $name))) { throw "$zip has no $name." }
    }
    return $dir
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
$virtualDisplay = if ($NoVirtualDisplay -or $Architecture -notcontains "x64") { $null } else { Get-VirtualDisplay }

foreach ($arch in $Architecture) {
    $triple = $targets[$arch].Triple
    $programs = @("otherdesk-app.exe", "otherdesk.exe") | ForEach-Object { Join-Path $root "target\$triple\release\$_" }
    $record = Join-Path $root "target\$triple\release\otherdesk-build.json"
    if (-not $SkipBuild) {
        $commit = Get-CleanCommit $root
        if ($arch -eq "arm64") { Add-Clang }
        Push-Location $root
        try {
            Invoke-Native "cargo build ($arch)" {
                cargo build --release --locked --target $triple -p otherdesk-app -p otherdesk
            }
        } finally {
            Pop-Location
        }
        # Changed while it built: whose it is, nobody knows.
        if ((Get-CleanCommit $root) -ne $commit) { $commit = $null }
        Write-BuildRecord $record $commit $programs
    }
    foreach ($path in $programs) {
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
    if ($null -ne $virtualDisplay -and $arch -eq "x64") {
        $defines += "/DVirtualDisplayDir=$virtualDisplay"
    }
    Invoke-Native "Inno Setup ($arch)" { & $iscc /Q @defines $wizard }

    $setup = Join-Path $root "dist\installer\Otherdesk-$version-$arch-setup.exe"
    if (-not (Test-Path -LiteralPath $setup)) {
        throw "Inno Setup reported success but there is no $setup."
    }
    # The script and the licenses it packs are this checkout's too.
    $commit = Get-RecordedCommit $record $programs
    if ($commit -and $commit -ne (Get-CleanCommit $root)) { $commit = $null }
    Write-BuildRecord "$setup.build.json" $commit @($setup)
    $from = if ($commit) { "from $commit" } else { "from no single commit: it can't be released" }
    Write-Host "Wrote $setup, $from."
}

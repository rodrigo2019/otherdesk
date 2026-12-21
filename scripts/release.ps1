[CmdletBinding()]
param(
    # Use the setups already in dist\installer instead of building them. They
    # must have been built from this same commit.
    [switch]$SkipBuild
)

# Publish the version in Cargo.toml as a GitHub release, from this computer:
#
#     .\scripts\release.ps1
#
# From a clean checkout of origin/main at the version's commit. It checks the
# release notes and the updater, builds both setups (scripts\installer.ps1),
# tags the commit v<version> and pushes the tag if it isn't there yet, and
# publishes the release with Otherdesk-<version>-x64-setup.exe,
# Otherdesk-<version>-arm64-setup.exe, a .sha256 for each and that version's
# What's New (docs\USER_CHANGELOG.md) as its notes. Installed copies find it
# through GitHub's latest release (crates\otherdesk-update). A version with a
# suffix (0.2.0-rc1) makes a pre-release, which the app doesn't offer.
#
# Needs what scripts\installer.ps1 needs, and the GitHub CLI signed in with
# permission to publish (`gh auth status`).

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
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

# The version's entry in docs\USER_CHANGELOG.md, without its heading.
function Get-ReleaseNotes([string]$Version) {
    $notes = @()
    $inside = $false
    foreach ($line in Get-Content -Encoding utf8 -LiteralPath (Join-Path $root "docs\USER_CHANGELOG.md")) {
        if ($line -match '^## Version (\S+)') { $inside = $Matches[1] -eq $Version; continue }
        if ($inside -and $line -eq "---") { break }
        if ($inside) { $notes += $line }
    }
    return ($notes -join "`n").Trim()
}

Push-Location $root
try {
    $version = Get-WorkspaceVersion
    $tag = "v$version"

    # What's published is this commit: nothing else may be in the setups.
    if (git status --porcelain) {
        throw "There are uncommitted changes. Commit or set them aside first."
    }
    $head = (git rev-parse HEAD).Trim()
    Invoke-Native "git fetch" { git fetch --quiet --tags origin }
    $tagged = git rev-parse --verify --quiet "refs/tags/$tag^{commit}"
    if ($tagged -and $tagged.Trim() -ne $head) {
        throw "$tag is already on $($tagged.Trim()), not on this commit ($head)."
    }
    Assert-ReleaseCommit $root $tag
    # "release not found" comes on stderr, which "Stop" would end on.
    $ErrorActionPreference = "Continue"
    gh release view $tag *> $null
    $exists = $LASTEXITCODE -eq 0
    $ErrorActionPreference = "Stop"
    if ($exists) {
        throw "There is already a release $tag. Raise the version in Cargo.toml for a new one."
    }

    $notes = Get-ReleaseNotes $version
    if (-not $notes) {
        throw "docs\USER_CHANGELOG.md has no notes for $version."
    }
    # The tests build for this computer, which on ARM64 needs clang too.
    if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { Add-Clang }
    Invoke-Native "The release notes check" { cargo test --locked -p otherdesk-app whats_new }
    Invoke-Native "The updater's tests" { cargo test --locked -p otherdesk-update }

    if (-not $SkipBuild) {
        & (Join-Path $PSScriptRoot "installer.ps1")
    }
    $files = @()
    foreach ($arch in @("x64", "arm64")) {
        $setup = Get-Item -LiteralPath (Join-Path $root "dist\installer\Otherdesk-$version-$arch-setup.exe")
        Assert-BuiltFrom $setup.FullName $head
        $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $setup.FullName).Hash.ToLowerInvariant()
        $sha = "$($setup.FullName).sha256"
        [IO.File]::WriteAllText($sha, "$hash  $($setup.Name)`n")
        $files += $setup.FullName, $sha
    }

    if (-not $tagged) {
        Invoke-Native "git tag" { git tag -a $tag -m "Otherdesk $version" }
    }
    Invoke-Native "git push $tag" { git push origin "refs/tags/$tag" }

    $notesFile = Join-Path ([IO.Path]::GetTempPath()) "otherdesk-$version-notes.md"
    [IO.File]::WriteAllText($notesFile, "$notes`n")
    $flags = @("--title", "Otherdesk $version", "--notes-file", $notesFile, "--verify-tag")
    if ($version.Contains("-")) { $flags += "--prerelease" }
    Invoke-Native "gh release create" { gh release create $tag @files @flags }
    Remove-Item -LiteralPath $notesFile
} finally {
    Pop-Location
}

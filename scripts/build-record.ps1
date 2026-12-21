# Which commit the setups came from, for scripts\installer.ps1 (which notes
# it as it builds) and scripts\release.ps1 (which publishes only setups
# built from the commit it tags). Tested by scripts\build-record.tests.ps1.
#
# A record is a small JSON file next to what was built: the commit, and the
# SHA-256 of each file, so a file replaced later no longer counts.

# The commit checked out, or nothing when there are uncommitted changes:
# what's built then is no commit's.
function Get-CleanCommit([string]$Root) {
    $changes = git -C $Root status --porcelain
    if ($LASTEXITCODE -ne 0) { throw "git status failed in $Root." }
    if ($changes) { return $null }
    $head = git -C $Root rev-parse --verify HEAD
    if ($LASTEXITCODE -ne 0) { throw "git rev-parse failed in $Root." }
    return $head.Trim()
}

function Get-Sha256([string]$Path) {
    return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
}

# Notes that $Files were built from $Commit (nothing: from no commit).
function Write-BuildRecord([string]$Record, [string]$Commit, [string[]]$Files) {
    $hashes = [ordered]@{}
    foreach ($file in $Files) { $hashes[[IO.Path]::GetFileName($file)] = Get-Sha256 $file }
    $json = [ordered]@{ commit = $Commit; files = $hashes } | ConvertTo-Json
    [IO.File]::WriteAllText($Record, "$json`n")
}

# The commit $Files were built from, or nothing: no record, built with
# uncommitted changes, or changed since.
function Get-RecordedCommit([string]$Record, [string[]]$Files) {
    if (-not (Test-Path -LiteralPath $Record)) { return $null }
    $noted = Get-Content -Raw -Encoding utf8 -LiteralPath $Record | ConvertFrom-Json
    if (-not $noted.commit) { return $null }
    foreach ($file in $Files) {
        $hash = $noted.files.([IO.Path]::GetFileName($file))
        if (-not $hash -or -not (Test-Path -LiteralPath $file) -or $hash -ne (Get-Sha256 $file)) { return $null }
    }
    return $noted.commit
}

# Stops unless the commit checked out in $Root is the one to release:
# origin/main (fetched just before). A release that stopped after its tag
# may also be finished once main has moved on, from the tagged commit.
function Assert-ReleaseCommit([string]$Root, [string]$Tag) {
    $head = git -C $Root rev-parse --verify --quiet "HEAD^{commit}"
    $main = git -C $Root rev-parse --verify --quiet "refs/remotes/origin/main^{commit}"
    if (-not $head -or -not $main) { throw "There is no origin/main to release from." }
    if ($head -eq $main) { return }
    $tagged = git -C $Root rev-parse --verify --quiet "refs/tags/$Tag^{commit}"
    if ($tagged -eq $head) {
        git -C $Root merge-base --is-ancestor $head $main
        if ($LASTEXITCODE -eq 0) { return }
    }
    throw "HEAD ($head) isn't origin/main ($main). Releases are made from main: git switch --detach origin/main"
}

# Stops unless $Setup was built from $Commit and hasn't changed since.
function Assert-BuiltFrom([string]$Setup, [string]$Commit) {
    $built = Get-RecordedCommit "$Setup.build.json" @($Setup)
    if (-not $built) {
        throw "$Setup doesn't say which commit it was built from. Run without -SkipBuild."
    }
    if ($built -ne $Commit) {
        throw "$Setup was built from $built, not from this commit ($Commit). Run without -SkipBuild."
    }
}

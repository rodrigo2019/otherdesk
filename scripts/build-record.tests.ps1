# Tests scripts\build-record.ps1 in a repository of its own, in a temporary
# folder: builds, tags and publishes nothing.
#
#     .\scripts\build-record.tests.ps1

$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "build-record.ps1")

$script:failed = 0
function Check([string]$What, [bool]$Holds) {
    if ($Holds) { Write-Host "ok      $What" } else { Write-Host "FAILED  $What"; $script:failed++ }
}
function Refuses([string]$What, [scriptblock]$Action) {
    $refused = $false
    try { & $Action } catch { $refused = $true }
    Check $What $refused
}
function Invoke-Git {
    # git says what it does on stderr: the exit code decides.
    $ErrorActionPreference = "Continue"
    $out = git -C $repo -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false -c tag.gpgsign=false @args 2>$null
    if ($LASTEXITCODE -ne 0) { throw "git $args failed" }
    return $out
}
function Add-Commit([string]$Text) {
    [IO.File]::WriteAllText((Join-Path $repo "file.txt"), $Text)
    Invoke-Git add file.txt | Out-Null
    Invoke-Git commit -m $Text | Out-Null
    return Invoke-Git rev-parse HEAD
}

$temp = Join-Path ([IO.Path]::GetTempPath()) ("otherdesk-build-record-" + [Guid]::NewGuid().ToString("N"))
$repo = Join-Path $temp "repo"
$out = Join-Path $temp "out"
New-Item -ItemType Directory -Path $repo, $out | Out-Null
try {
    Invoke-Git init | Out-Null
    $first = Add-Commit "one"
    Refuses "no origin/main, no release" { Assert-ReleaseCommit $repo "v1.0.0" }
    Invoke-Git update-ref refs/remotes/origin/main $first | Out-Null

    Assert-ReleaseCommit $repo "v1.0.0"
    Check "origin/main can be released" $true
    $second = Add-Commit "two"
    Refuses "a commit main doesn't have is refused" { Assert-ReleaseCommit $repo "v1.0.0" }
    Invoke-Git tag v1.0.0 | Out-Null
    Refuses "even when it has the tag" { Assert-ReleaseCommit $repo "v1.0.0" }
    Invoke-Git update-ref refs/remotes/origin/main $second | Out-Null
    $third = Add-Commit "three"
    Invoke-Git update-ref refs/remotes/origin/main $third | Out-Null
    Invoke-Git switch --detach $second | Out-Null
    Assert-ReleaseCommit $repo "v1.0.0"
    Check "a tagged release can be finished after main moved on" $true
    Refuses "an older commit without the tag is refused" { Assert-ReleaseCommit $repo "v1.0.1" }

    Check "a clean checkout is its commit" ((Get-CleanCommit $repo) -eq $second)
    [IO.File]::WriteAllText((Join-Path $repo "new.txt"), "x")
    Check "uncommitted changes are no commit" ($null -eq (Get-CleanCommit $repo))

    $setup = Join-Path $out "Otherdesk-1.0.0-x64-setup.exe"
    $record = "$setup.build.json"
    [IO.File]::WriteAllText($setup, "setup")
    Refuses "a setup with no record is refused" { Assert-BuiltFrom $setup $second }
    Write-BuildRecord $record $second @($setup)
    Check "a record names its commit" ((Get-RecordedCommit $record @($setup)) -eq $second)
    Assert-BuiltFrom $setup $second
    Check "a setup built from this commit is accepted" $true
    Refuses "one built from another commit is refused" { Assert-BuiltFrom $setup $first }
    [IO.File]::WriteAllText($setup, "another setup")
    Refuses "one replaced after building is refused" { Assert-BuiltFrom $setup $second }
    Write-BuildRecord $record $null @($setup)
    Refuses "one built with uncommitted changes is refused" { Assert-BuiltFrom $setup $second }
} finally {
    Remove-Item -Recurse -Force -LiteralPath $temp
}
if ($script:failed) { throw "$($script:failed) checks failed." }
Write-Host "All passed."

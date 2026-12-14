# Add-Clang, for scripts\installer.ps1 and scripts\release.ps1 (dot-sourced).

# ring (under iroh's TLS) compiles C for ARM64 with clang: for the ARM64 setup,
# and for any build on an ARM64 computer. Visual Studio's "C++ Clang tools"
# component has one; put it on PATH when none is there.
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
